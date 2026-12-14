//! 凭证自动维护：把「已过期 / 临期」的账号凭证批量刷一遍。
//!
//! ── 这个模块解决什么问题 ─────────────────────────────────────
//! 转发链路本来就有懒刷新（各家适配器的 `ensure_access_token` 在临期时自己续期），
//! 所以**转发不受影响**。缺的是「没人请求的时候」这一面：账号页上的「有效期」
//! 一直显示已过期，用户以为凭证坏了 —— 而它只是没被碰过。
//! 本模块就是那个「定期碰一下」的动作：遍历账号 → 问适配器要不要刷 → 刷。
//!
//! ── 为什么判定逻辑在适配器而不是这里 ─────────────────────────
//! 「过期时间在哪个字段、什么算临期」是**各家的知识**：workbuddy 的过期时间在
//! 会话的 `auth.expiresAt`、小浣熊在 JWT 的 `exp`（公开形态里叫 `tokenExpiresAt`）、
//! AutoClaw 在凭证的 `expiresAt`，三家的临期窗口还各不相同（5 分钟 / 5 分钟 /
//! 5 分钟）。壳侧曾按「顶层 `expiresAt`」这一个字段名做判断，于是小浣熊账号
//! （字段名不同）**永远被判成无需刷新** —— 全部过期也不刷，且界面上看不出原因。
//! 现在这条判断收进 `ProviderAdapter::credentials_expiring`，加一家 provider
//! 不必再改本模块，也不会再出现「字段名对不上」的静默失效。
//!
//! ── 为什么先过滤再刷新（重要）────────────────────────────────
//! 先过 `supports_refresh()` 与 `credentials_expiring()` 两道闸，再动手调
//! `refresh_access_token`。理由：那个方法对「没有续期手段」的家会返回 Err
//! （这是它的契约，见 `api::accounts::refresh_account` 的用法）——
//! 拿全部账号直接调，会把 CatPaw（没有刷新接口）、没有 refreshToken 的账号
//! 全部变成失败记录，每轮刷屏一次日志，真正需要关注的失败反而被淹掉。
//!
//! ── 为什么失败不上抛（HTTP 层永远 2xx）──────────────────────
//! 这是一个**批量**动作，「整体跑完了，其中两个账号没刷上」是最常见的结局。
//! 把单个账号的失败变成整体非 2xx，会让调用方（后台维护、将来的手动入口）
//! 必须去解析错误响应才能知道「到底刷成了几个」，而它真正要的就是那份逐条
//! 结果。因此失败全部落在 `results[i].status = "failed"` 里，由界面决定怎么
//! 展示。真正会抛错的只有「整个请求都发不出去」那一层（由 HTTP 客户端负责）。
//!
//! ── 锁与 panic 的两条硬约束 ─────────────────────────────────
//!   1. **不持锁跨 await**：账号快照取完即释放锁，临期判定与网络刷新
//!      都在锁外逐个 await；
//!   2. **不 unwrap/expect**：本模块在后台任务与 HTTP handler 两条路径上跑，
//!      而 release 是 `panic = "abort"`，任何一处 panic 都会带走整个应用。
//!
//! 与 `auto_checkin.rs` 同构：外层只负责「何时做」，做事的逻辑在这里，
//! 调用点（启动 + 周期循环）在 `ServerState::bootstrap`。

use serde_json::{json, Value};

use crate::server::core::account_store::AccountStore;
use crate::server::core::providers::adapter::ProviderAdapter;
use crate::server::errors::GatewayError;
use crate::server::logging;

/// 每日全量强刷的去重标记（存在任务状态表里，重启后仍然有效）。
///
/// 存的是**北京日期键**（`YYYY-MM-DD`）。判定顺序是「先落标记、再执行」：
/// 中途崩溃/断电时当天不再补扫 —— 补扫会把已经刷过的号再轮换一遍
/// refreshToken（旧值立刻失效），风险比重扫大得多。
const DAILY_SWEEP_KEY: &str = "credentialMaintenance.dailySweep";

/// 「这个账号正在被某个入口刷新」的进程内标记。
///
/// ── 为什么需要它 ────────────────────────────────────────────
/// 后台轮次（本模块）与手动「刷新」按钮（`maintenance::refresh_single`）是两个
/// 入口，都会调 `refresh_access_token`；撞同一个账号时两边各拿一份**刷新前**的
/// refreshToken 去换，先成功的那次让旧值立刻失效 → 后一次必然失败，账号可能就
/// 此需要重新登录。任务级互斥（`task_state::claim`）只挡「同一任务不并发」，
/// 挡不住手动入口，所以这里再补一把账号级的。
///
/// ── 锁的边界 ────────────────────────────────────────────────
/// 互斥体只在插入/删除的微秒里持有；网络请求期间持有的是 HashSet 里的一个
/// 字符串，不持锁（与模块头「不持锁跨 await」同一条约束）。
static REFRESHING: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<String>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashSet::new()));

/// 「正在刷新」标记的 RAII 守卫：离开作用域即释放该账号。
pub struct RefreshingGuard {
    id: String,
}

impl Drop for RefreshingGuard {
    fn drop(&mut self) {
        if let Ok(mut set) = REFRESHING.lock() {
            set.remove(&self.id);
        }
    }
}

/// 抢「正在刷新」标记；已被别的入口占用时返回 `None`（调用方据此跳过或报 409）。
pub fn begin_refresh(id: &str) -> Option<RefreshingGuard> {
    let mut set = REFRESHING.lock().ok()?;
    if !set.insert(id.to_string()) {
        return None;
    }
    Some(RefreshingGuard { id: id.to_string() })
}

/// 每日全量强刷的开关与时刻（配置项 `credentialDailySweep` / `credentialDailySweepAt`）。
///
/// 一次取两个值：开关与时刻必须来自同一份配置快照，否则「刚打开开关、时刻还是旧的」
/// 这种中间态会让判定错一拍。时刻的合法性由 `config::set_credential_daily_sweep`
/// 在写入时把住，这里只做兜底（写坏的文件也不至于让强刷彻底不跑）。
fn daily_sweep_settings() -> (bool, (u32, u32)) {
    let (enabled, at) = crate::server::config::credential_daily_sweep();
    let mut parts = at.split(':');
    let hour = parts
        .next()
        .and_then(|value| value.trim().parse::<u32>().ok())
        .filter(|value| *value < 24)
        .unwrap_or(22);
    let minute = parts
        .next()
        .and_then(|value| value.trim().parse::<u32>().ok())
        .filter(|value| *value < 60)
        .unwrap_or(0);
    (enabled, (hour, minute))
}

/// 今天这一趟要不要全量强刷；要的话返回**全部账号 id**（关闭 / 未到点 / 今天已扫 → None）。
///
/// 返回 `Some` 时**今天的标记已经写下去了**（先落再执行）。判据是「过了没」而不是
/// 「等于」：到点后的第一次 tick 就会命中，不需要卡点。
///
/// ── 为什么返回 id 而不是 bool ────────────────────────────────
/// 调用方（`scheduled_tasks::run_backend`）要把这些 id 同时填进 `account_ids` 与
/// `forced_account_ids` —— 「全量」的语义就落在「forced 里人人都有」这一件事上。
/// 组装请求的活留在调度层，本函数只回答「今天轮到没有、轮到了是哪些号」。
pub fn claim_daily_sweep_ids(store: &AccountStore) -> Option<Vec<String>> {
    let (enabled, (hour, minute)) = daily_sweep_settings();
    if !enabled {
        return None;
    }
    let now = crate::server::core::beijing::now();
    use chrono::Timelike;
    if (now.hour(), now.minute()) < (hour, minute) {
        return None;
    }
    let today = crate::server::core::beijing::date_key(now);
    let marker = crate::server::core::task_state::read(DAILY_SWEEP_KEY)
        .ok()
        .and_then(|state| state.value);
    if marker
        .as_ref()
        .and_then(|value| value.get("date"))
        .and_then(Value::as_str)
        == Some(today.as_str())
    {
        return None;
    }
    let payload = json!({ "date": today, "startedAt": crate::server::logging::now_ms() });
    if crate::server::core::task_state::store_value(DAILY_SWEEP_KEY, payload).is_err() {
        // 标记落不下去就不跑：宁可今天少扫一次，也不要冒重复轮换的风险
        logging::log("[Accounts]", "⚠️ 全量强刷标记未能落盘，本次放弃（下一轮重试）");
        return None;
    }
    let ids: Vec<String> = store
        .list_accounts()
        .get("accounts")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(|row| row.get("id").and_then(Value::as_str))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    logging::log(
        "[Accounts]",
        &format!(
            "每日全量强刷开始：{} 个账号（每日 {hour:02}:{minute:02} 后第一趟）",
            ids.len()
        ),
    );
    Some(ids)
}

/// 手动全量强刷跑完后，把「今天已扫」标记写上。
///
/// ── 它唯一的后果 ────────────────────────────────────────────
/// 今晚那次**自动**强刷会跳过（`claim_daily_sweep_ids()` 只比对 `date` 字段）。
/// **手动按钮自己不受这个标记约束** —— 想再点几次都能点。
///
/// ── 为什么只写日期、不写统计 ────────────────────────────────
/// 统计在「执行记录」里已经有了（这一次是 `source = manual` 的维护记录）；
/// 标记里再抄一份只会让两处数字打架。写 `source` 是为了排障时能看出
/// 「今天这次是手动抢跑的」。
pub fn mark_daily_sweep_done() {
    let today = crate::server::core::beijing::today_key();
    let payload = json!({
        "date": today,
        "source": "manual",
        "finishedAt": crate::server::logging::now_ms(),
    });
    if crate::server::core::task_state::store_value(DAILY_SWEEP_KEY, payload).is_err() {
        logging::log(
            "[Accounts]",
            "⚠️ 手动强刷已完成，但「今天已扫」标记未能落盘（今晚到点的自动强刷可能还会再跑一次）",
        );
    } else {
        logging::log(
            "[Accounts]",
            "✅ 手动全量强刷完成：今晚到点的自动强刷将跳过（该标记不影响手动再次执行）",
        );
    }
}

/// 逐条结果的状态取值（**字符串本身就是给前端与日志看的契约**）
pub const STATUS_REFRESHED: &str = "refreshed";
/// 不需要刷新，或该家不支持主动刷新
pub const STATUS_SKIPPED: &str = "skipped";
/// 尝试刷新但失败（结果里带可读的 `message`）
pub const STATUS_FAILED: &str = "failed";

/// 周期维护的**默认**间隔说明：10 分钟（可在定时任务页配置 1–1440 分钟）。
///
/// ── 临期窗口如何与维护间隔配合 ─────────────────────────────────
/// 多家提供商自带的临期窗口只有 3～5 分钟，若只按自带窗口判定，在默认 10 分钟
/// 间隔下经常上一轮因还剩 6～10 分钟跳过、下一轮到点时已跌到 0 分（已过期）。
/// 因此本模块每次检查都会把「当前维护间隔 + 5 分钟缓冲」作为最小提前量传给
/// 适配器/插件，与各家原有提前量取较大值；正常对话的按需续期仍走各家原窗口，
/// 不受维护间隔影响。
pub const MAINTENANCE_BUFFER_MS: i64 = 5 * 60_000;

/// 本轮凭证维护要求的最小临期提前量（毫秒）：维护间隔 + 5 分钟缓冲。
pub fn maintenance_lead_ms() -> i64 {
    let minutes = crate::server::config::scheduled_settings()
        .credential_maintenance
        .interval
        .max(1);
    minutes
        .saturating_mul(60_000)
        .saturating_add(MAINTENANCE_BUFFER_MS)
}

/// 遍历全部账号，把「该家支持刷新 且 凭证已过期 / 临期」的那些刷新一遍。
///
/// 返回**逐账号**结果：`[{ id, provider, status, message? }, ...]`，顺序与账号
/// 文件一致（快照顺序）。`status` 取本模块顶部的三个常量之一；`message` 只在
/// `skipped`（说明为什么跳过）与 `failed`（上游/本地的失败原因）时出现。
///
/// ── 结果里的账号范围 ─────────────────────────────────────────
/// **每个账号都有一条**（含禁用账号与不支持刷新的家），这样汇总里的
/// 成功 / 跳过 / 失败三个数能对上账号总数，界面不必自己补算。
/// 代价是每轮返回十几到二十条记录 —— 这是 127.0.0.1 上的一次本地调用，
/// 相比「要刷新谁」这个信息本身，传输开销可以忽略。
///
/// ── 失败隔离 ────────────────────────────────────────────────
/// 单个账号刷新失败只记一条失败结果与一行日志，**不影响其余账号**：
/// 一个 refreshToken 被吊销的账号不该让整批维护停摆。
///
/// ── 返回值不泄露凭证 ────────────────────────────────────────
/// 只回 `id` / `provider` / 状态 / 文案，绝不回 token 内容。`GatewayError` 的
/// 文案本来也由我们构造（不含凭证），与 `/api/accounts/refresh` 报给前端的是
/// 同一份口径。
/// 调一次刷新并**核对凭证是否真的推进**（issue #407）。
///
/// 适配器返回 Ok 只代表「这次调用没报错」：它可能什么都没刷到（上游原样回了
/// 旧值、插件自己吞了失败），而账号记录一个字节没动。这里在刷新前后各取一次
/// 指纹（`expiresAt` / `updatedAt`），两者都没推进就转成错误 —— 于是自动维护
/// 记 ❌、手动刷新回非 2xx，静默失效第一次发生就会暴露。
///
/// `expiresAt` 或 `updatedAt` **任一**推进都算成功：有些家刷新后只换 token
/// 不延长有效期（反过来也有），单看一个字段会误判。账号读不到时放行 ——
/// 那是「记录不存在」的问题，由刷新本身报错，不该在这里编一个。
/// 判断一次凭证刷新失败是否明确代表「登录授权 / 刷新令牌已失效，必须重新登录」。
///
/// 只认明确归类的凭证失效业务码，不把网络超时、代理不可达、上游 5xx / 429、
/// 官方账号待验证（403）或偶发抖动（如 WorkBuddy 12153）误判成永久失效。
pub(crate) fn is_relogin_refresh_error(error: &GatewayError) -> bool {
    matches!(
        error.code.as_deref(),
        Some(
            "refresh_token_expired"
                | "antigravity_credentials"
                | "antigravity_scope_relogin"
                | "codex_relogin_required"
                | "raccoon_relogin"
                | "qoder_auth_expired"
                | "qwenwork_auth_expired"
                | "atomcode_refresh_expired"
                | "trae_session_expired"
                | "trae_device_rejected"
                | "cline_desktop_relogin_required"
                | "codearts_refresh_token_missing"
                | "quwork_model_expired"
                | "kiro_auth"
                | "accio_auth"
                | "accio_refresh_unconfirmed"
        )
    )
}

/// 续期明确因登录凭证失效失败时，若期间凭证未被重新登录覆盖，则自动打上
/// 「需要重新登录」标记，让界面同步展示失效态并停止后台每轮重复报错。
/// 返回本次是否新打上了标记。
pub(crate) fn note_refresh_failure(
    store: &AccountStore,
    id: &str,
    before: Option<(f64, f64)>,
    error: &GatewayError,
) -> bool {
    if id.is_empty() || !is_relogin_refresh_error(error) || store.needs_relogin(id) {
        return false;
    }
    // 刷新耗时期间若用户已重新登录写入新凭证，绝不把旧请求的失败写回新凭证。
    if before.is_some() && store.credential_stamp(id) != before {
        return false;
    }
    let reason = crate::server::core::maintenance::types::safe_message(&error.message);
    let reason = if reason.trim().is_empty() {
        "登录凭证已失效或过期，请重新登录"
    } else {
        reason.as_str()
    };
    store.set_needs_relogin(id, Some(reason))
}

/// 续期成功后清理残留的失效计数与「需要重新登录」标记。
pub(crate) fn note_refresh_success(store: &AccountStore, id: &str) {
    if id.is_empty() {
        return;
    }
    store.clear_refresh_token_invalid(id);
    if store.needs_relogin(id) {
        store.set_needs_relogin(id, None);
    }
}

pub async fn refresh_checked(
    store: &AccountStore,
    adapter: &dyn ProviderAdapter,
    id: &str,
) -> Result<String, GatewayError> {
    let before = store.credential_stamp(id);
    let token = match adapter.refresh_access_token(store, id).await {
        Ok(token) => token,
        Err(error) => {
            note_refresh_failure(store, id, before, &error);
            return Err(error);
        }
    };
    let after = store.credential_stamp(id);
    if let (Some((expires_before, updated_before)), Some((expires_after, updated_after))) =
        (before, after)
    {
        if expires_after <= expires_before && updated_after <= updated_before {
            if matches!(adapter.check_credentials_expiring(store, id).await, Ok(false)) {
                note_refresh_success(store, id);
                return Ok(token);
            }
            return Err(GatewayError::with_status(
                502,
                format!(
                    "账号 {id} 的凭证刷新未产生变化（适配器报成功但凭据未更新），请重新登录该账号"
                ),
            ));
        }
    }
    note_refresh_success(store, id);
    Ok(token)
}

pub async fn refresh_expiring_accounts(store: &AccountStore) -> Vec<Value> {
    refresh_selected_accounts(store, None).await
}

pub async fn refresh_selected_accounts(store: &AccountStore, selected: Option<&[String]>) -> Vec<Value> {
    refresh_accounts(store, selected, &[]).await
}

pub async fn refresh_accounts(store: &AccountStore, selected: Option<&[String]>, forced: &[String]) -> Vec<Value> {
    let before = crate::server::core::maintenance::types::accounts(store);
    let snapshot = store.list_accounts();
    let accounts: Vec<Value> = snapshot
        .get("accounts")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|account| selected.is_none_or(|ids| account.get("id").and_then(Value::as_str).is_some_and(|id| ids.iter().any(|allowed| allowed == id))))
        .collect();

    // 第一遍：分拣出「待刷新」的清单，其余当场落 skipped 结果。
    // 插件临期判定通过异步 RPC 取回，下面那一遍只做网络刷新。
    //
    // 结果按**账号下标**占位（`slots[i]`），刷新那一遍写回各自的位置 ——
    // 于是返回顺序与账号列表一致，而不是「先一堆跳过、后面才是刷新的」。
    // 界面上逐条对照时，顺序一致省掉一次按 id 重排。
    let min_lead_ms = maintenance_lead_ms();
    let mut slots: Vec<Option<Value>> = vec![None; accounts.len()];
    // 待刷新项带着适配器本身（而不是 `ProviderKind`）：插件家没有枚举值，
    // 而这里已经查过一次表，再查一次是白费
    let mut pending: Vec<(usize, String, String, std::sync::Arc<dyn crate::server::core::providers::adapter::ProviderAdapter>)> =
        Vec::new();
    for (index, account) in accounts.iter().enumerate() {
        let id = account
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if id.is_empty() {
            continue;
        }
        let provider = account
            .get("provider")
            .and_then(Value::as_str)
            .unwrap_or("");
        if store.needs_relogin(&id) {
            slots[index] = Some(skipped(&id, provider, "登录授权已失效，需要重新登录该账号"));
            continue;
        }
        // 判据只有两条：该家支持刷新 + 这个账号的凭证确实临期。
        // **不按 enabled 过滤**：禁用是「转发别用它」，不是「别维护它」——
        // 账号页对禁用账号同样显示有效期，漏刷会让它一直挂着「已过期」，
        // 正是本次要修的那类问题；而刷新本身不改启用状态，没有副作用。
        // 未注册的 provider id（手改文件塞进来的）没有适配器可问，如实跳过
        // ── 用 `adapter_by_id` 而不是 `kind_from_id` ────────────────
        // 插件家的 id 不在枚举里，但它们**有续期能力**（`supports_refresh`
        // 由握手带回）。只认枚举会让插件家的凭证永远不自动续期 —— 症状是
        // 用户看到账号「已过期」而网关什么都不做。
        let Some(adapter) = crate::server::core::providers::adapter::adapter_by_id(provider) else {
            slots[index] = Some(skipped(&id, provider, "未注册的提供商"));
            continue;
        };
        if !adapter.supports_refresh() {
            slots[index] = Some(skipped(
                &id,
                provider,
                "该提供商不支持主动刷新凭证（没有续期手段）",
            ));
            continue;
        }
        if !forced.iter().any(|account_id| account_id == &id) {
            let check_before = store.credential_stamp(&id);
            match adapter
                .check_credentials_expiring_within(store, &id, min_lead_ms)
                .await
            {
                Ok(true) => {}
                Ok(false) => {
                    slots[index] = Some(skipped(&id, provider, "凭证未过期或临期"));
                    continue;
                }
                Err(error) => {
                    let marked_relogin = note_refresh_failure(store, &id, check_before, &error);
                    let mut row = json!({
                        "id": id,
                        "provider": provider,
                        "status": STATUS_FAILED,
                        "message": crate::server::core::maintenance::types::safe_message(&error.message),
                        "code": error.code,
                    });
                    if marked_relogin {
                        row["needsRelogin"] = json!(true);
                    }
                    slots[index] = Some(row);
                    continue;
                }
            }
        }
        pending.push((index, id, provider.to_string(), adapter));
    }

    if pending.is_empty() {
        logging::verbose(
            "[Accounts]",
            &format!("凭证自动维护：本轮没有可续期的账号（共 {} 个）", accounts.len()),
        );
    } else {
        logging::verbose(
            "[Accounts]",
            &format!("检测到 {} 个临期账号，开始自动刷新凭证…", pending.len()),
        );
    }
    for (index, id, provider, adapter) in pending {
        if store.needs_relogin(&id) {
            slots[index] = Some(skipped(&id, &provider, "登录授权已失效，需要重新登录该账号"));
            continue;
        }
        // 走适配器而不是别处：这条已经是四家统一的刷新入口
        // （小浣熊 / AutoClaw 会按来源比较-再写回账号记录，workbuddy 走
        //  `AuthService::refresh_account`），这里不需要知道任何一家的协议。
        //
        // 逐个 await（不并发）：刷新是低频维护动作、单个账号要打一次上游，
        // 串行既避开风控也保证日志顺序稳定；失败被 match 收敛成一条结果，
        // 不会中断循环（见模块头的失败隔离）。
        // 账号级互斥：手动「刷新」按钮（`maintenance::refresh_single`）可能正在刷
        // 这个号，两边同时跑会让先成功的那次把 refreshToken 作废（见 `begin_refresh`）。
        let Some(_refreshing) = begin_refresh(&id) else {
            slots[index] = Some(skipped(&id, &provider, "该账号正在被另一个入口刷新，本轮跳过"));
            continue;
        };
        let started = std::time::Instant::now();
        let credential_stamp = store.credential_stamp(&id);
        let was_relogin = store.needs_relogin(&id);
        let result = refresh_checked(store, adapter.as_ref(), &id).await.map(|_| ());
        let marked_relogin = result.is_err() && !was_relogin && store.needs_relogin(&id);
        let mut row = match &result {
            Ok(_) => json!({
                "id": id,
                "provider": provider,
                "status": STATUS_REFRESHED,
            }),
            Err(error) => json!({
                "id": id,
                "provider": provider,
                "status": STATUS_FAILED,
                "message": crate::server::core::maintenance::types::safe_message(&error.message),
            }),
        };
        if marked_relogin {
            row["needsRelogin"] = json!(true);
        }
        row["durationMs"] = json!(started.elapsed().as_millis().min(i64::MAX as u128) as i64);
        let message = if result.is_ok() {
            format!("✅ 已自动刷新账号 {id} 的凭证")
        } else if marked_relogin {
            format!(
                "❌ 账号 {id} 凭证自动刷新失败: {}（已标记为需要重新登录）",
                row["message"].as_str().unwrap_or_default()
            )
        } else {
            format!("❌ 账号 {id} 凭证自动刷新失败: {}", row["message"].as_str().unwrap_or_default())
        };
        logging::console_line("[Accounts]", &message);
        logging::log_event(
            if result.is_ok() { "info" } else { "error" },
            "account",
            &format!("[Accounts] {message}"),
            Some(json!({
                "action": "credential.refresh",
                "accountId": id,
                "accountName": before.get(&id).filter(|account| account.name != id)
                    .map(|account| crate::server::core::maintenance::types::safe_message(&account.name)),
                "provider": provider,
                "providerLabel": crate::server::core::providers::label_of(&provider),
                "outcome": row["status"],
                "code": result.as_ref().err().and_then(|error| error.code.as_deref()),
                "needsRelogin": marked_relogin,
                "credentialStamp": credential_stamp,
                "durationMs": row["durationMs"],
            })),
        );
        slots[index] = Some(row);
    }

    let mut results: Vec<Value> = slots.into_iter().flatten().collect();
    let after = crate::server::core::maintenance::types::accounts(store);
    for row in &mut results {
        let id = row.get("id").and_then(Value::as_str).unwrap_or_default().to_string();
        row["expiresBefore"] = json!(before.get(&id).and_then(|account| account.expires_at));
        row["expiresAfter"] = json!(after.get(&id).and_then(|account| account.expires_at));
        row["forced"] = json!(forced.iter().any(|account_id| account_id == &id));
        if row["status"] == STATUS_REFRESHED { row["credentialChanged"] = json!(true); }
    }
    results
}

/// 维护任务的**响应体**：`{ results, refreshed, skipped, failed }`。
///
/// 汇总与逐条一起给出，界面既能一句提示（「已自动刷新 N 个账号」）也能展开看
/// 每个账号为什么被跳过 / 失败。形状由本模块定，路由层原样透出 ——
/// handler 薄到只剩一行，`api/accounts.rs` 不必再拼一次 JSON。
pub async fn refresh_expiring_report(store: &AccountStore) -> Value {
    let results = refresh_expiring_accounts(store).await;
    let (refreshed, skipped_count, failed) = summarize(&results);
    json!({
        "results": results,
        "refreshed": refreshed,
        "skipped": skipped_count,
        "failed": failed,
    })
}

/// 统计逐条结果里的三档状态：`(refreshed, skipped, failed)`。
///
/// 供路由层拼汇总用；统计口径只写一份，
/// 免得响应与维护记录的成功数量对不上。
pub fn summarize(results: &[Value]) -> (usize, usize, usize) {
    let count = |status: &str| {
        results
            .iter()
            .filter(|item| item.get("status").and_then(Value::as_str) == Some(status))
            .count()
    };
    (
        count(STATUS_REFRESHED),
        count(STATUS_SKIPPED),
        count(STATUS_FAILED),
    )
}

/// 一条 `skipped` 结果（`reason` 给用户看，说明为什么没刷）
fn skipped(id: &str, provider: &str, reason: &str) -> Value {
    json!({
        "id": id,
        "provider": provider,
        "status": STATUS_SKIPPED,
        "message": reason,
    })
}

/// 手动维护跑完后的排期顺延（`POST /api/accounts/refresh-expiring` 调用）。
///
/// 与余额查询同一口径：手动动作已经真打了一轮上游，把定时那轮往后推一个间隔，
/// 免得「刚点完、到点或重启后又立刻再刷一遍」。顺延失败只影响节奏，不影响结果
/// —— 调用方因此不处理它的错误（`task_state` 内部已把它降级成日志）。
pub fn note_manual_run() {
    let interval = crate::server::config::scheduled_settings()
        .credential_maintenance
        .interval
        * 60_000;
    if let Err(error) = crate::server::core::task_state::note_external_run(
        crate::server::config::KEY_CREDENTIAL_MAINTENANCE,
        interval,
    ) {
        logging::verbose("[Accounts]", &format!("凭证维护排期顺延失败：{error}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::db::Db;
    use tempfile::TempDir;

    fn seed_antigravity_account(db: &Db, id: &str, updated_at: i64) {
        let data = json!({
            "id": id,
            "provider": "antigravity",
            "name": "test@gmail.com",
            "email": "test@gmail.com",
            "userId": "test@gmail.com",
            "refreshToken": "1//old-refresh",
            "expiresAt": 1_700_000_000_000_i64,
            "updatedAt": updated_at,
            "enabled": true,
            "priority": 1
        });
        db.with(|conn| {
            conn.execute(
                "INSERT INTO accounts(id, provider, priority, enabled, added_at, data)
                 VALUES(?1, 'antigravity', 1, 1, 1, ?2)",
                rusqlite::params![id, data.to_string()],
            )
        })
        .expect("db open")
        .expect("insert account");
    }

    #[test]
    fn marks_relogin_only_for_definite_credential_failures_and_guards_concurrent_relogin() {
        let dir = TempDir::new().expect("temp dir");
        let db = Db::open(&dir.path().join("agent2api.db")).expect("temp db");
        let id = "antigravity-test-1";
        seed_antigravity_account(&db, id, 1_700_000_001_000);
        let store = AccountStore::with_db(Some(db));

        let before = store.credential_stamp(id);
        let transient = GatewayError::with_status(504, "官方 Antigravity CLI 超时")
            .with_code("antigravity_transient");
        assert!(!note_refresh_failure(&store, id, before, &transient));
        assert!(!store.needs_relogin(id));

        let verification = GatewayError::with_status(403, "Antigravity 要求完成官方账号验证")
            .with_code("antigravity_verification_required");
        assert!(!note_refresh_failure(&store, id, before, &verification));
        assert!(!store.needs_relogin(id));

        let stale_before = Some((1_700_000_000_000.0, 1_699_999_999_000.0));
        let revoked = GatewayError::with_status(401, "Antigravity 登录凭证已失效或过期，请重新登录授权")
            .with_code("antigravity_credentials");
        assert!(!note_refresh_failure(&store, id, stale_before, &revoked));
        assert!(!store.needs_relogin(id));

        assert!(note_refresh_failure(&store, id, before, &revoked));
        assert!(store.needs_relogin(id));
        let public = store
            .routing_snapshot()
            .public_by_id
            .get(id)
            .cloned()
            .expect("public account in routing snapshot");
        assert_eq!(public["needsRelogin"], json!(true));
        assert_eq!(
            public["needsReloginReason"],
            json!("Antigravity 登录凭证已失效或过期，请重新登录授权")
        );

        let long_lived_feature = json!({ "long_lived": true, "expiry": [""] });
        let (_, soon_relogin, long_lived_relogin) =
            crate::server::core::accounts_list::expiry_flags(&public, &long_lived_feature, 1_700_000_000_000);
        assert!(!soon_relogin);
        assert!(!long_lived_relogin);

        note_refresh_success(&store, id);
        assert!(!store.needs_relogin(id));
        let recovered_public = store
            .routing_snapshot()
            .public_by_id
            .get(id)
            .cloned()
            .expect("recovered public account");
        assert_eq!(recovered_public["needsRelogin"], json!(false));
        let (_, _, long_lived_recovered) =
            crate::server::core::accounts_list::expiry_flags(&recovered_public, &long_lived_feature, 1_700_000_000_000);
        assert!(long_lived_recovered);

        for (code, status, message) in [
            ("accio_auth", 401, "NOT_LOGIN"),
            ("accio_refresh_unconfirmed", 409, "上次续期结果尚未确认"),
        ] {
            let current = store.credential_stamp(id);
            let err = GatewayError::with_status(status, message).with_code(code);
            assert!(note_refresh_failure(&store, id, current, &err));
            assert!(store.needs_relogin(id));
            note_refresh_success(&store, id);
        }
    }
}
