//! 插件目录、发行版与下载统一读取官网，官方包保持可信签名校验。

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub(crate) use super::packages::MAX_PACK_BYTES;

use crate::server::core::update::{compare_versions, is_prerelease_version, website, UpdateError};

pub const INDEX_SOURCE: &str = website::PLUGIN_BASE;
pub const FALLBACK_REPO: &str = "Agent2Builder/agent2api-providers-releases";

/// 自用 fork 的发布仓库覆盖（2026-11-15，beta.2 适配版）。
///
/// 上游 beta.2 起插件版本查询走官网（`{INDEX_SOURCE}/{id}/releases`），`repo`
/// 只做格式校验。这里保留「按插件 id 覆盖发布仓库」的能力：命中本表的插件改查
/// **GitHub Releases**（`api.github.com/repos/{repo}/releases`），其余仍走官网。
///
/// **命中的插件同时豁免签名校验**：自编包没有 ed25519 私钥，不豁免的话在线更新
/// 会在下载完成后卡在验签（2026-11-15 实测：下载 100% 后报「加速下载的插件未通过
/// 可信签名校验」，错误又被后续候选的超时覆盖成「连接 GitHub 源超时」）。
///
/// ⚠️ **这张表是总开关**：命中即同时失去四项保护 —— 验签、官网路径校验、
/// 自动更新的「已签名」门槛、下载阶段的 SHA-256 之外的那道官网守卫。
/// 自建仓库的插件 id → GitHub 仓库映射。
///
/// **本 fork 已全部改回上游官方源**：官方索引走 [`INDEX_SOURCE`]
/// （`https://agent2api.dev/api/plugins`），索引读不到时兜底走
/// [`FALLBACK_REPO`]（上游的 `Agent2Builder/agent2api-providers-releases`）。
///
/// 这张表留空是刻意的：上游 40 个 Wasm 包（含 `agent2api-wasm-*`）都由上游自己
/// 发布，本 fork 不再自建发布仓库。将来若真要自建，往这里加 `(id, "owner/repo")`
/// 即可，`custom_source` / `is_custom_repo` 会重新识别。
pub const CUSTOM_REPOS: &[(&str, &str)] = &[];

/// 命中自建仓库时返回「发布仓库 + tag 模板」，官网插件返回 `None`。
///
/// tag 模板与官网 `PluginDetail::tag_template` 同形（带 `{version}` 占位），
/// 调用方拿它去 `release_version` 里拆 tag。
pub fn custom_source(id: &str) -> Option<(&'static str, String)> {
    CUSTOM_REPOS
        .iter()
        .find(|(custom, _)| *custom == id)
        .map(|(_, repo)| (*repo, "v{version}".to_string()))
}

/// 这个插件 id 是不是走自建仓库（命中即改查 GitHub Releases + 豁免签名校验）。
pub fn is_custom_repo(id: &str) -> bool {
    CUSTOM_REPOS.iter().any(|(custom, _)| *custom == id)
}

/// 自建仓库的 Release 查询仍走 GitHub API。
const GITHUB_API: &str = "https://api.github.com";

const QUERY_TIMEOUT_MS: u64 = 30_000;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PackAsset {
    pub version: String,
    pub name: String,
    pub url: String,
    pub size: u64,
    pub page: String,
    pub require_signed: bool,
    #[serde(default)]
    pub sha256: Option<String>,
}

pub fn asset_name(pack_id: &str, version: &str, target: &str) -> String {
    format!("{pack_id}-{version}-{target}.zip")
}

/// 自建仓库 Releases 查询的缓存时长。
///
/// ── 为什么需要缓存 ──────────────────────────────────────────
/// 一次「检查更新」要对每个 wasm 包各查一次
/// `api.github.com/repos/{repo}/releases`（35 个包就是 35 次），而**匿名**调用
/// 的限额只有 60 次/小时 —— 一次全量检查就用掉 58%，一小时内点第二次必然 403
/// （2026-11-19 实测：remaining 41，一次检查要 35 次）。
///
/// 同一个仓库的 Release 列表在几十秒内不会变，按 URL 缓存 60 秒能把 35 次压成
/// 1 次；60 秒也足够短，不会让「刚发布的版本」被长期遮蔽。
const CUSTOM_RELEASES_TTL: std::time::Duration = std::time::Duration::from_secs(60);

/// 自建仓库 Releases 的进程内缓存：`url -> (取回时刻, 应答)`。
///
/// 只缓存**成功**应答：404 与错误不缓存，让下次重新问 —— 否则「刚建的 Release」
/// 会因为一次早于它存在的 404 被遮蔽一分钟。
fn custom_releases_cache() -> &'static tokio::sync::Mutex<
    std::collections::HashMap<String, (std::time::Instant, website::JsonResponse)>,
> {
    type Cache = std::collections::HashMap<String, (std::time::Instant, website::JsonResponse)>;
    static CACHE: std::sync::OnceLock<tokio::sync::Mutex<Cache>> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| tokio::sync::Mutex::new(Cache::new()))
}

#[derive(Clone, Debug)]
pub struct IndexEntry {
    pub id: String,
    pub name: String,
    pub description: String,
    pub require_signed: bool,
    pub manifest: String,
    pub icon: String,
    pub repo: String,
}

#[derive(Clone, Debug)]
pub struct PluginDetail {
    pub protocol: u32,
    pub repo: String,
    pub tag_template: String,
    pub asset_template: String,
    pub homepage: String,
    pub require_signed: bool,
}

#[derive(Clone, Debug)]
pub struct ReleaseAssets {
    pub version: String,
    pub page: String,
    pub notes: String,
    pub published_at: String,
    pub prerelease: bool,
    pub platforms: Vec<(String, String, u64)>,
    pub digests: std::collections::HashMap<String, String>,
    pub require_signed: bool,
}

impl ReleaseAssets {
    pub fn asset(&self, id: &str, target: &str) -> Option<PackAsset> {
        let (platform, url, size) = self
            .platforms
            .iter()
            .find(|(platform, _, _)| platform == target || platform == super::wasm::manifest::TARGET)?;
        Some(PackAsset {
            version: self.version.clone(),
            name: asset_name(id, &self.version, platform),
            url: url.clone(),
            size: *size,
            page: self.page.clone(),
            require_signed: self.require_signed,
            sha256: self.digests.get(url).cloned(),
        })
    }
}

fn text(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

pub(super) fn waiting_message(state: &crate::server::core::task_state::TaskState) -> String {
    state.waiting_message()
}

pub fn clear_cooldown() {
    super::catalog::clear_cooldown();
}

pub async fn read_index_result() -> Result<Vec<IndexEntry>, UpdateError> {
    let fallback_url = format!("{INDEX_SOURCE}/index.json");
    let response = website::fetch_json_with_fallback(website::CDN_PLUGIN_CATALOG_URL, &fallback_url, QUERY_TIMEOUT_MS).await?;
    if !response.status.is_success() {
        return Err(UpdateError::new(format!(
            "读取插件索引失败：HTTP {}",
            response.status.as_u16()
        )));
    }
    let require_signed = true;
    let document = response.value;
    if document["schema"] != 1 { return Err(UpdateError::new("官网插件目录版本不受支持")); }
    let items = document
        .get("plugins")
        .and_then(Value::as_array)
        .ok_or_else(|| UpdateError::new("插件索引缺少 plugins 数组"))?;
    if items.len() > 200 { return Err(UpdateError::new("官网插件目录过大")); }
    Ok(items
        .iter()
        .filter_map(|item| {
            let id = text(item, "id");
            if id.is_empty()
                || !id
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
            {
                return None;
            }
            let name = text(item, "name");
            let manifest = text(item, "manifest");
            Some(IndexEntry {
                name: if name.is_empty() { id.clone() } else { name },
                manifest: if manifest.is_empty() { format!("{id}/manifest.json") } else { manifest },
                id,
                description: text(item, "description"),
                require_signed,
                icon: text(item, "icon"),
                repo: item
                    .get("detail")
                    .and_then(|detail| detail.get("release"))
                    .map(|release| text(release, "repo"))
                    .filter(|repo| !repo.is_empty())
                    .or_else(|| item.get("source").map(|source| text(source, "repo")))
                    .unwrap_or_default(),
            })
        })
        .collect())
}

pub async fn read_index() -> Vec<IndexEntry> {
    read_index_result().await.unwrap_or_default()
}

fn index_path(path: &str) -> Option<String> {
    if path.is_empty()
        || path.starts_with('/')
        || path.contains('\\')
        || path.contains(':')
        || path.split('/').any(|part| part == "..")
    {
        return None;
    }
    Some(format!("{INDEX_SOURCE}/{path}"))
}

pub async fn read_detail(path: &str) -> Option<PluginDetail> {
    let response = website::fetch_json(&index_path(path)?, QUERY_TIMEOUT_MS)
        .await.ok()?;
    if !response.status.is_success() {
        return None;
    }
    let document = response.value;
    let release = document.get("release");
    Some(PluginDetail {
        protocol: document
            .get("protocol")
            .and_then(Value::as_u64)
            .unwrap_or(0) as u32,
        repo: release.map(|value| text(value, "repo")).unwrap_or_default(),
        tag_template: release
            .map(|value| text(value, "tag"))
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "v{version}".to_string()),
        asset_template: release
            .map(|value| text(value, "asset"))
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "{id}-{version}-{target}.zip".to_string()),
        homepage: text(&document, "homepage"),
        require_signed: true,
    })
}

pub async fn read_store_icon(path: &str) -> Option<String> {
    let is_cdn = path.starts_with("https://cdn.agent2api.dev/advertisements/");
    if !is_cdn && !path.starts_with("/plugin-assets/") && !path.starts_with("/api/media/") { return None; }
    if path.contains("..") || path.contains(['?', '#', '\\']) { return None; }
    let mime = match path.rsplit('.').next()?.to_ascii_lowercase().as_str() {
        "png" => "image/png",
        "webp" => "image/webp",
        "jpg" | "jpeg" => "image/jpeg",
        "svg" if path.starts_with("/plugin-assets/") => "image/svg+xml",
        _ => return None,
    };
    let target = if is_cdn { path.to_string() } else { format!("{}{path}", website::ORIGIN) };
    let bytes = website::fetch_bytes(&target, 2 * 1024 * 1024).await.ok()?;
    if bytes.len() > 2 * 1024 * 1024 {
        return None;
    }
    let (mime, bytes) = super::icon_store::shrink_raster_icon(mime, bytes);
    use base64::Engine;
    Some(format!(
        "data:{mime};base64,{}",
        base64::engine::general_purpose::STANDARD.encode(bytes)
    ))
}

fn valid_repo(repo: &str) -> bool {
    let parts: Vec<_> = repo.split('/').collect();
    parts.len() == 2
        && parts.iter().all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
        })
}

fn release_version(release: &Value, template: &str) -> Option<String> {
    let tag = text(release, "tag_name");
    let (prefix, suffix) = template.split_once("{version}")?;
    let version = tag.strip_prefix(prefix)?.strip_suffix(suffix)?;
    compare_versions(version, version)?;
    Some(version.to_string())
}

pub(super) fn pick_release_assets(
    release: &Value,
    id: &str,
    detail: Option<&PluginDetail>,
    tag_template: Option<&str>,
) -> Option<ReleaseAssets> {
    // 模板优先级：调用方显式给的（自建仓库按 id 推出来的）> 官网索引的 > 默认。
    // 自建仓库拿不到 `PluginDetail`，Wasm 包的 tag 又和官网默认模板不同形，
    // 所以第一条是必需的，不是冗余。
    let tag = tag_template
        .or_else(|| detail.map(|detail| detail.tag_template.as_str()))
        .unwrap_or("v{version}");
    let version = release_version(release, tag)?;
    let template = detail
        .map(|detail| detail.asset_template.as_str())
        .unwrap_or("{id}-{version}-{target}.zip")
        .replace("{id}", id)
        .replace("{version}", &version);
    let (prefix, suffix) = template.split_once("{target}")?;
    let mut platforms: Vec<_> = release
        .get("assets")?
        .as_array()?
        .iter()
        .filter_map(|item| {
            let name = item.get("name")?.as_str()?;
            let target = name.strip_prefix(prefix)?.strip_suffix(suffix)?;
            if target != super::wasm::manifest::TARGET
                && target != crate::server::core::task_plugins::types::TASK_SCRIPT_TARGET
            {
                return None;
            }
            let url = text(item, "browser_download_url");
            if url.is_empty() {
                return None;
            }
            Some((
                target.to_string(),
                url,
                item.get("size").and_then(Value::as_u64).unwrap_or(0),
            ))
        })
        .collect();
    platforms.sort_by(|left, right| left.0.cmp(&right.0));
    if platforms.is_empty() {
        return None;
    }
    let digests = release.get("assets").and_then(Value::as_array).into_iter().flatten().filter_map(|asset| {
        let value = asset.get("digest")?.as_str()?.strip_prefix("sha256:")?;
        (value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .then(|| (text(asset, "browser_download_url"), value.to_ascii_lowercase()))
    }).collect();
    Some(ReleaseAssets {
        prerelease: release.get("prerelease").and_then(Value::as_bool) == Some(true)
            || is_prerelease_version(&version),
        version,
        page: website::release_page(&text(release, "html_url")),
        notes: text(release, "body").chars().take(32_000).collect(),
        published_at: text(release, "published_at"),
        platforms,
        digests,
        require_signed: false,
    })
}

pub(super) fn validate_release_urls(release: &Value, assets: &ReleaseAssets, id: &str) -> Result<(), UpdateError> {
    let tag = text(release, "tag_name");
    for (platform, url, _) in &assets.platforms {
        let name = asset_name(id, &assets.version, platform);
        if !website::plugin_url(url, id, &tag, &name) {
            return Err(UpdateError::new("官网插件下载地址与包或版本不一致"));
        }
    }
    Ok(())
}

pub async fn release_for(
    repo: &str,
    id: &str,
    detail: Option<&PluginDetail>,
    current: Option<&str>,
) -> Result<Option<ReleaseAssets>, UpdateError> {
    release_for_channels(repo, id, detail, current, super::settings::current().channels()).await
}

/// `repo` **只做格式校验**（`valid_repo`）：真正的查询源由 `query_releases` 自己按
/// `CUSTOM_REPOS` 反查（命中走 GitHub、否则走官网）。想换源请改 `CUSTOM_REPOS`，
/// 改这个参数没有用（2026-11-19 独立复核 P3-6）。
pub(super) async fn release_for_channels(
    repo: &str,
    id: &str,
    detail: Option<&PluginDetail>,
    current: Option<&str>,
    channels: crate::server::config::UpdateChannels,
) -> Result<Option<ReleaseAssets>, UpdateError> {
    if !valid_repo(repo) {
        return Err(UpdateError::new("插件发布仓库必须是 owner/repo"));
    }
    // 自用 fork：自建仓库拿不到 `PluginDetail`，tag 模板只能按 id 自己推（见 `custom_source`）。
    // Wasm 包的 tag 是 `wasm-<provider>-v<version>`：`/latest` 只回整个仓库最新的
    // 那一条 Release，几十个包混在一个仓库里必然张冠李戴 —— 所以标签模板不是默认值
    // 时必须翻列表，由下面的 `pick_release_assets` 按各自模板逐条认领。
    let custom = custom_source(id);
    let tag_template: Option<&str> = custom
        .as_ref()
        .map(|(_, tag)| tag.as_str())
        .or_else(|| detail.map(|detail| detail.tag_template.as_str()));
    // 上游：自建仓库之外的包，先查 CDN 分发源的插件目录（含多条 release）。
    // **自建仓库优先**：否则本 fork 的自建包会被官网目录里的同名条目抢走，
    // 而那边强制 `require_signed`，自编包永远装不上。
    if custom.is_none() {
        if let Ok(feed) = website::fetch_json(website::CDN_PLUGIN_CATALOG_URL, QUERY_TIMEOUT_MS).await {
            if feed.status.is_success() && feed.value["schema"] == 1 {
                if let Some(entries) = feed.value["plugins"].as_array() {
                    let mut best: Option<ReleaseAssets> = None;
                    let mut matched_plugin = false;
                    for entry in entries.iter().filter(|item| item["id"].as_str() == Some(id)) {
                        matched_plugin = true;
                        let items: Vec<&Value> = entry["releases"]
                            .as_array()
                            .map(|list| list.iter().collect())
                            .unwrap_or_else(|| vec![&entry["release"]]);
                        for release in items {
                            if release.is_null() || release.get("draft").and_then(Value::as_bool) == Some(true) {
                                continue;
                            }
                            let Some(mut assets) = pick_release_assets(release, id, detail, None) else { continue; };
                            validate_release_urls(release, &assets, id)?;
                            assets.require_signed = true;
                            if !channels.accepts(assets.prerelease) { continue; }
                            if current.is_some()
                                && !assets
                                    .platforms
                                    .iter()
                                    .any(|(target, _, _)| *target == super::host_target() || target == super::wasm::manifest::TARGET)
                            {
                                continue;
                            }
                            if best
                                .as_ref()
                                .map(|item| compare_versions(&assets.version, &item.version) == Some(1))
                                .unwrap_or(true)
                            {
                                best = Some(assets);
                            }
                        }
                    }
                    if matched_plugin {
                        return Ok(best);
                    }
                }
            }
        }
    }
    let listed = channels.beta || tag_template.is_some_and(|tag| tag != "v{version}");
    let response = match query_releases(
        id,
        if listed { "?per_page=100" } else { "/latest" },
        listed,
    )
    .await?
    {
        Some(response) => response,
        None => return Ok(None),
    };
    let document = response.value;
    let list: Vec<&Value> = if listed {
        document
            .as_array()
            .ok_or_else(|| UpdateError::new("插件 Release 列表格式错误"))?
            .iter()
            .collect()
    } else {
        vec![&document]
    };
    let mut best: Option<ReleaseAssets> = None;
    for release in list {
        if release.get("draft").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let Some(mut assets) = pick_release_assets(release, id, detail, tag_template) else {
            continue;
        };
        // 上游：官网包的下载地址必须落在官网受控路径内 —— 自建仓库（GitHub）不适用这条。
        if !is_custom_repo(id) {
            validate_release_urls(release, &assets, id)?;
        }
        // 自建仓库的插件豁免签名校验；官网包恒为 true（与上游一致）。
        assets.require_signed = !is_custom_repo(id);
        if !channels.accepts(assets.prerelease) {
            continue;
        }
        if current.is_some()
            && !assets
                .platforms
                .iter()
                .any(|(target, _, _)| *target == super::host_target() || target == super::wasm::manifest::TARGET)
        {
            continue;
        }
        if best
            .as_ref()
            .map(|item| compare_versions(&assets.version, &item.version) == Some(1))
            .unwrap_or(true)
        {
            best = Some(assets);
        }
    }
    Ok(best)
}

async fn query_releases(
    id: &str,
    suffix: &str,
    listed: bool,
) -> Result<Option<website::JsonResponse>, UpdateError> {
    if id.is_empty() || id.len() > 64 || !id.bytes().all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-') {
        return Err(UpdateError::new("插件标识无效"));
    }
    // 自用 fork：自建仓库改查 GitHub Releases。响应与官网同形
    // （`tag_name` / `assets[].browser_download_url`），下游解析无需改动。
    if let Some((repo, _)) = custom_source(id) {
        let url = format!("{GITHUB_API}/repos/{repo}/releases{suffix}");
        // 60 秒内同一个 URL 直接复用上次的**成功**应答：把「一次检查更新打 35 次
        // GitHub」压成 1 次（理由与 TTL 取值见 `CUSTOM_RELEASES_TTL`）。
        let cached = {
            let guard = custom_releases_cache().lock().await;
            guard
                .get(&url)
                .filter(|(at, _)| at.elapsed() < CUSTOM_RELEASES_TTL)
                .map(|(_, response)| response.clone())
        };
        let response = match cached {
            Some(response) => response,
            None => {
                let fetched = website::fetch_json(&url, QUERY_TIMEOUT_MS).await?;
                if fetched.status.is_success() {
                    custom_releases_cache()
                        .lock()
                        .await
                        .insert(url.clone(), (std::time::Instant::now(), fetched.clone()));
                }
                fetched
            }
        };
        if response.status.as_u16() == 404 {
            return Ok(None);
        }
        if !response.status.is_success() {
            return Err(UpdateError::new(format!(
                "查询插件更新失败：GitHub 返回 HTTP {}",
                response.status.as_u16()
            )));
        }
        if (listed && !response.value.is_array())
            || (!listed && response.value.get("tag_name").and_then(Value::as_str).is_none())
        {
            return Err(UpdateError::new("GitHub 插件版本信息格式无效"));
        }
        return Ok(Some(response));
    }
    let url = format!("{INDEX_SOURCE}/{id}/releases{suffix}");
    let response = website::fetch_json(&url, QUERY_TIMEOUT_MS).await?;
    if response.status.as_u16() == 404 {
        return Ok(None);
    }
    if !response.status.is_success() {
        return Err(UpdateError::new(format!(
            "查询插件更新失败：官网返回 HTTP {}",
            response.status.as_u16()
        )));
    }
    if (listed && !response.value.is_array()) || (!listed && response.value.get("tag_name").and_then(Value::as_str).is_none()) {
        return Err(UpdateError::new("官网插件版本信息格式无效"));
    }
    Ok(Some(response))
}

pub async fn latest(pack_id: &str, target: &str) -> Result<Option<PackAsset>, String> {
    latest_in(FALLBACK_REPO, pack_id, target).await
}

pub async fn latest_in(
    repo: &str,
    pack_id: &str,
    target: &str,
) -> Result<Option<PackAsset>, String> {
    Ok(release_for(repo, pack_id, None, None)
        .await.map_err(|error| error.message)?
        .and_then(|release| release.asset(pack_id, target)))
}

pub async fn release_assets_in(repo: &str, id: &str) -> Result<Option<ReleaseAssets>, UpdateError> {
    release_for(repo, id, None, None).await
}

/// progress 的 total 是已知包大小（未知时为 0），不是硬上限；
/// 元数据、响应声明与逐块累计均受 MAX_PACK_BYTES 限制。
pub async fn download(
    asset: &PackAsset,
    mut progress: impl FnMut(u64, u64),
) -> Result<Vec<u8>, String> {
    let version_marker = format!("-{}-", asset.version);
    let pack_id = asset.name.strip_suffix(".zip").and_then(|name| {
        name.split_once(version_marker.as_str())
            .map(|(id, _)| id.to_string())
    });
    let custom = pack_id.as_deref().is_some_and(is_custom_repo);

    // 官网守卫：**只对官网与上游 CDN 的插件生效**。自建仓库的资产在 GitHub，路径不可能
    // 落在 `/downloads/plugins/` 或 CDN 的 `/agent2api/plugins/` 下，不跳过这道守卫的话
    // 自建仓库永远下不到包（2026-11-19 合并复核时发现）。
    if !custom && !website::plugin_download_url(&asset.url) {
        return Err("官方插件只能从官网下载，请重新刷新插件列表".to_string());
    }
    crate::server::core::update::assert_downloadable(&asset.url).map_err(|error| error.message)?;
    if asset.size > MAX_PACK_BYTES as u64 {
        return Err(format!("插件包超过 {} MiB 上限", MAX_PACK_BYTES / (1024 * 1024)));
    }
    let headers = vec![
        ("User-Agent".to_string(), "agent2api-plugin".to_string()),
        ("Accept".to_string(), "application/octet-stream".to_string()),
    ];
    // 自用 fork：自建仓库走 GitHub Releases 直链（单源）。
    // 上游官网那条「地址必须落在 /downloads/ 内」的校验对 GitHub 不适用，
    // 这里提前返回，不进入下面的官网分支。
    if custom {
        let response = website::request(&asset.url, &headers, None).await.map_err(|error| error.message)?;
        if response.status().as_u16() != 200 {
            return Err(format!("下载插件包失败：GitHub 返回 HTTP {}", response.status().as_u16()));
        }
        let buffer = read_download(response, asset, &mut progress).await?;
        // 自建仓库的包豁免**签名**校验（自编包没有 ed25519 私钥），但 **SHA-256 照校验**：
        // GitHub API 的 `assets[].digest` 同样能填进 `asset.sha256`
        // （2026-11-19 独立复核 P0-2：此前整段跳过，完整性校验对自建仓库形同虚设）。
        if let Some(expected) = asset.sha256.as_ref() {
            if super::install::sha256_hex(&buffer) != *expected {
                return Err("自建仓库下载的插件包 SHA-256 不一致，已拒绝使用".to_string());
            }
        }
        return Ok(buffer);
    }

    let response = website::request(&asset.url, &headers, None).await.map_err(|error| error.message)?;
    if response.status().as_u16() != 200 {
        return Err(format!("下载插件包失败：官网返回 HTTP {}", response.status().as_u16()));
    }
    let buffer = read_download(response, asset, &mut progress).await?;
    if let Some(expected) = asset.sha256.as_ref() {
        if super::install::sha256_hex(&buffer) != *expected {
            return Err("官网下载的插件包 SHA-256 不一致，已拒绝使用".to_string());
        }
    }
    let verify = buffer.clone();
    let version = asset.version.clone();
    tokio::task::spawn_blocking(move || {
        super::packages::prepare_detailed(&verify, pack_id.as_deref(), Some(&version), true)
    })
    .await
    .map_err(|error| error.to_string())?
    .map_err(format_download_prepare_error)?;
    Ok(buffer)
}

fn format_download_prepare_error(error: super::packages::PrepareFailure) -> String {
    match error {
        super::packages::PrepareFailure::Signature(detail) => {
            format!("官网下载的插件未通过可信签名校验：{detail}")
        }
        super::packages::PrepareFailure::Validation(detail) => {
            format!("官网下载的插件未通过安全或兼容性校验：{detail}")
        }
    }
}

async fn read_download(
    response: reqwest::Response,
    asset: &PackAsset,
    progress: &mut impl FnMut(u64, u64),
) -> Result<Vec<u8>, String> {
    let declared = response.content_length().unwrap_or(0);
    let total = if asset.size > 0 { asset.size } else { declared };
    if total > MAX_PACK_BYTES as u64 || declared > MAX_PACK_BYTES as u64 {
        return Err(format!("插件包超过 {} MiB 上限", MAX_PACK_BYTES / (1024 * 1024)));
    }
    use futures::StreamExt;
    let mut stream = response.bytes_stream();
    let mut buffer = Vec::new();
    progress(0, total);
    loop {
        let chunk = tokio::time::timeout(std::time::Duration::from_secs(30), stream.next())
            .await
            .map_err(|_| "插件下载长时间没有数据".to_string())?;
        let Some(chunk) = chunk else { break };
        let chunk = chunk.map_err(|error| format!("下载中断：{error}"))?;
        if buffer.len().saturating_add(chunk.len()) > MAX_PACK_BYTES {
            return Err(format!("插件包超过 {} MiB 上限", MAX_PACK_BYTES / (1024 * 1024)));
        }
        buffer.extend_from_slice(&chunk);
        progress(buffer.len() as u64, total);
    }
    let received = buffer.len() as u64;
    if received == 0
        || (declared > 0 && received != declared)
        || (asset.size > 0 && received != asset.size)
    {
        return Err("下载到的插件包不完整，已拒绝使用".to_string());
    }
    Ok(buffer)
}

pub fn check_result(
    id: &str,
    current: &str,
    release: Option<&ReleaseAssets>,
    error: Option<&str>,
) -> Value {
    let asset = release.and_then(|release| release.asset(id, &super::host_target()));
    let available = asset
        .as_ref()
        .is_some_and(|asset| compare_versions(&asset.version, current) == Some(1));
    json!({
        "id": id, "available": available, "checked": true, "current": current,
        "latest": release.map(|release| &release.version),
        "notes": release.map(|release| &release.notes),
        "publishedAt": release.map(|release| &release.published_at),
        "prerelease": release.map(|release| release.prerelease).unwrap_or(false),
        "page": release.map(|release| &release.page),
        "asset": asset.map(|asset| json!({ "name": asset.name, "url": asset.url, "size": asset.size, "page": asset.page })),
        "error": error.is_some(),
        "reason": error.map(str::to_string).or_else(|| {
            if available { None } else if release.is_some() { Some("已经是最新版本".to_string()) }
            else { Some("当前通道暂无可安装的版本".to_string()) }
        }),
    })
}

#[cfg(test)]
fn pick_asset(release: &Value, id: &str, target: &str) -> Option<PackAsset> {
    pick_release_assets(release, id, None, None)?.asset(id, target)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 资产名必须与打包脚本的产出名逐字一致（两处任一处改了命名，
    /// 更新就会变成「找不到对应平台的包」）。
    #[test]
    fn asset_name_matches_pack_script() {
        assert_eq!(
            asset_name("agent2api-providers", "0.1.0", "x86_64-pc-windows-msvc"),
            "agent2api-providers-0.1.0-x86_64-pc-windows-msvc.zip"
        );
    }

    #[test]
    fn picks_asset_by_exact_name() {
        let release = json!({
            "tag_name": "v0.2.0",
            "html_url": "https://github.com/x/y/releases/tag/v0.2.0",
            "assets": [
                { "name": "agent2api-providers-0.2.0-wasm32-unknown-unknown.zip",
                  "browser_download_url": "https://example.com/a.zip", "size": 100 },
                { "name": "agent2api-providers-0.2.0-aarch64-apple-darwin.zip",
                  "browser_download_url": "https://example.com/b.zip", "size": 200 }
            ]
        });
        let asset = pick_asset(&release, "agent2api-providers", crate::server::core::plugin_host::wasm::manifest::TARGET)
            .expect("应当挑到 Wasm 包");
        assert_eq!(asset.version, "0.2.0");
        assert_eq!(asset.size, 100);
        assert_eq!(asset.url, "https://example.com/a.zip");
    }

    /// 找不到 Wasm 包（例如只有旧平台二进制）时返回 None。
    #[test]
    fn skips_other_platforms() {
        let release = json!({
            "tag_name": "v0.2.0",
            "assets": [
                { "name": "agent2api-providers-0.2.0-aarch64-apple-darwin.zip",
                  "browser_download_url": "https://example.com/b.zip" }
            ]
        });
        assert!(pick_asset(&release, "agent2api-providers", crate::server::core::plugin_host::wasm::manifest::TARGET).is_none());
    }

    /// tag 带 `v` 前缀也要认。
    #[test]
    fn strips_v_prefix_from_tag() {
        let release = json!({
            "tag_name": "v1.2.3",
            "assets": [
                { "name": "agent2api-providers-1.2.3-wasm32-unknown-unknown.zip",
                  "browser_download_url": "https://example.com/a.zip" }
            ]
        });
        let asset = pick_asset(&release, "agent2api-providers", crate::server::core::plugin_host::wasm::manifest::TARGET)
            .expect("应当挑到 Wasm 包");
        assert_eq!(asset.version, "1.2.3");
    }

    // ── wasm 目录的 tag 模板 ──────────────────────────────────────
    //
    // 上游 beta.2 把提供商插件拆成「一家一个 wasm 包」：tag 形如
    // `wasm-<provider>-v<version>`。**本 fork 已改回官方源**（`CUSTOM_REPOS`
    // 留空），模板由官网 `PluginDetail::tag_template` 提供；下面两个测试锁的是
    // 「模板怎么解析 tag」与「`pick_release_assets` 怎么用模板挑资产」，
    // 与源无关，改源不会影响它们。

    /// wasm 目录的 tag 只有配上 per-包模板才解得出版本号。
    #[test]
    fn wasm_tag_needs_its_own_template() {
        let tag = json!({ "tag_name": "wasm-atomcode-v0.1.0-beta.1" });
        // 官网默认模板（`v{version}`）解不出 wasm 目录的 tag
        assert!(release_version(&tag, "v{version}").is_none());
        // 上游给的正确模板能解
        assert_eq!(
            release_version(&tag, "wasm-atomcode-v{version}").as_deref(),
            Some("0.1.0-beta.1")
        );
    }

    /// `pick_release_assets` 接受调用方传进来的 tag 模板（对应官网 `PluginDetail`）。
    #[test]
    fn picks_wasm_asset_with_explicit_tag_template() {
        let release = json!({
            "tag_name": "wasm-raccoon-v0.1.0",
            "html_url": "https://example.com/releases/tag/wasm-raccoon-v0.1.0",
            "prerelease": false,
            "assets": [
                { "name": "agent2api-wasm-raccoon-0.1.0-wasm32-unknown-unknown.zip",
                  "browser_download_url": "https://example.com/raccoon.zip", "size": 168474 },
                { "name": "agent2api-wasm-raccoon-0.1.0-x86_64-pc-windows-msvc.zip",
                  "browser_download_url": "https://example.com/stale.zip", "size": 1 }
            ]
        });
        let id = "agent2api-wasm-raccoon";
        // 模板由调用方传入 —— 官网 `PluginDetail::tag_template` 就是这条路
        let assets = pick_release_assets(&release, id, None, Some("wasm-raccoon-v{version}"))
            .expect("应当挑到 wasm 平台包");
        assert_eq!(assets.version, "0.1.0");
        let (target, url, size) = assets.platforms.first().expect("应当有平台");
        assert_eq!(
            target,
            crate::server::core::plugin_host::wasm::manifest::TARGET
        );
        assert_eq!(size, &168_474);
        assert_eq!(url, "https://example.com/raccoon.zip");
    }

    /// 本 fork 改回官方源后，任何 id 都不再被认成「自建仓库」。
    #[test]
    fn no_custom_repos_after_reverting_to_official_source() {
        for id in [
            "agent2api-providers",
            "agent2api-wasm-raccoon",
            "agent2api-wasm-workbuddy",
            "warp",
        ] {
            assert!(custom_source(id).is_none(), "{id} 不该命中自建源");
            assert!(!is_custom_repo(id), "{id} 不该判成自建仓库");
        }
    }

    fn build_wasm_zip(pack_json: &Value, wasm_json: &Value) -> Vec<u8> {
        use std::io::Write;
        let mut cursor = std::io::Cursor::new(Vec::new());
        let mut writer = zip::ZipWriter::new(&mut cursor);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        writer.start_file("pack.json", options).expect("pack.json");
        writer
            .write_all(pack_json.to_string().as_bytes())
            .expect("write pack.json");
        writer.start_file("wasm.json", options).expect("wasm.json");
        writer
            .write_all(wasm_json.to_string().as_bytes())
            .expect("write wasm.json");
        writer.start_file("plugin.wasm", options).expect("plugin.wasm");
        writer
            .write_all(b"\0asm\x01\0\0\0")
            .expect("write plugin.wasm");
        writer.finish().expect("finish zip");
        cursor.into_inner()
    }

    fn demo_pack_json(provider: &str, signature: Option<Value>) -> Value {
        let mut pack = json!({
            "id": format!("agent2api-wasm-{provider}"),
            "name": provider,
            "version": "0.1.0",
            "protocol": 1,
            "providers": [{ "id": provider, "label": provider, "order": 1, "default_enabled": true }],
            "entry": { "wasm32-unknown-unknown": "plugin.wasm" }
        });
        if let Some(sig) = signature {
            pack["signature"] = sig;
        }
        pack
    }

    #[test]
    fn download_prepare_error_keeps_signature_prefix_for_unsigned_and_invalid_sig() {
        let wasm = json!({ "abi": 1, "requires": ["http.v1"], "origins": ["https://example.com"] });

        let unsigned_zip = build_wasm_zip(&demo_pack_json("demo", None), &wasm);
        let unsigned_err = super::super::packages::prepare_detailed(
            &unsigned_zip,
            Some("agent2api-wasm-demo"),
            Some("0.1.0"),
            true,
        )
        .err()
        .map(format_download_prepare_error)
        .expect("未签名官方包应拒绝");
        assert!(
            unsigned_err.starts_with("官网下载的插件未通过可信签名校验："),
            "unexpected error: {unsigned_err}"
        );

        let invalid_sig = json!({
            "algorithm": "ed25519",
            "keyId": "official-2026",
            "target": "wasm32-unknown-unknown",
            "value": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=="
        });
        let tampered_zip = build_wasm_zip(&demo_pack_json("demo", Some(invalid_sig)), &wasm);
        let tampered_err = super::super::packages::prepare_detailed(
            &tampered_zip,
            Some("agent2api-wasm-demo"),
            Some("0.1.0"),
            true,
        )
        .err()
        .map(format_download_prepare_error)
        .expect("验签失败包应拒绝");
        assert!(
            tampered_err.starts_with("官网下载的插件未通过可信签名校验："),
            "unexpected error: {tampered_err}"
        );
    }

    #[test]
    fn download_prepare_error_uses_validation_prefix_for_non_signature_checks() {
        // Issue #51 场景：托管授权页来源与主程序不匹配，不应误报为签名校验失败
        let old_trae_wasm = json!({
            "abi": 1,
            "requires": [
                "http.v1", "accounts.cas.v1", "accounts.identity.v1", "clock.v1", "random.v1",
                "locks.v1", "state.v1", "login.forms.v1", "login.interaction.v1",
                "login.managed.v1", "login.loopback.v1"
            ],
            "managed_login": {
                "methods": [0],
                "loopback_profiles": ["trae.pkce.v1"],
                "authorization_origins": ["https://api.trae.cn"]
            },
            "origins": ["https://www.trae.cn"]
        });
        let trae_zip = build_wasm_zip(&demo_pack_json("trae", None), &old_trae_wasm);
        let trae_err = super::super::packages::prepare_detailed(
            &trae_zip,
            Some("agent2api-wasm-trae"),
            Some("0.1.0"),
            true,
        )
        .err()
        .map(format_download_prepare_error)
        .expect("旧托管授权来源应拒绝");
        assert!(
            trae_err.starts_with("官网下载的插件未通过安全或兼容性校验："),
            "unexpected error: {trae_err}"
        );
        assert!(
            trae_err.contains("托管授权页必须使用主程序批准的精确 HTTPS 来源"),
            "unexpected error: {trae_err}"
        );
        assert!(
            !trae_err.contains("未通过可信签名校验"),
            "非签名校验失败不应误报签名错误: {trae_err}"
        );

        // 下线能力不兼容同样走非签名校验前缀
        let retired_wasm = json!({
            "abi": 1,
            "requires": ["http.v1", "credential.codearts-refresh.v1"],
            "origins": ["https://example.com"]
        });
        let retired_zip = build_wasm_zip(&demo_pack_json("codearts", None), &retired_wasm);
        let retired_err = super::super::packages::prepare_detailed(
            &retired_zip,
            Some("agent2api-wasm-codearts"),
            Some("0.1.0"),
            true,
        )
        .err()
        .map(format_download_prepare_error)
        .expect("下线能力包应拒绝");
        assert!(
            retired_err.starts_with("官网下载的插件未通过安全或兼容性校验："),
            "unexpected error: {retired_err}"
        );
        assert!(
            !retired_err.contains("未通过可信签名校验"),
            "下线能力不兼容不应误报签名错误: {retired_err}"
        );
    }
}
