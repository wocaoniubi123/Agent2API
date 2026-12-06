import * as React from 'react'
import { Alert, Button, Dialog, DialogBody, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle, Field, FieldDescription, FieldLabel, Input, Spinner, Switch } from '@ui'
import { t } from '../ui-kit/src/i18n'
import { maintenanceLabel } from './maintenance-format'
import type { MaintenanceApi, MaintenanceTask, MaintenanceTaskId, MaintenanceTaskPatch } from './maintenance-types'

type Draft = {
  enabled: boolean
  interval: string
  checkMode?: 'follow' | 'custom'
  autoUpdate?: boolean
}

function settingSummary(id: MaintenanceTaskId): string {
  switch (id) {
    case 'credentialMaintenance': return t('只刷新过期或即将过期的账号凭证')
    case 'accountWarmup': return t('按周期或满额状态发送极简对话，提前启动每周或 5 小时重置倒计时')
    case 'modelRefresh': return t('定期获取各提供商的最新模型清单')
    case 'updateCheck': return t('定期向官网查询软件新版本（与「更新设置」同步）')
    case 'pluginCatalogCheck': return t('定期刷新社区插件目录并检查已安装插件更新')
    case 'magpiePluginCheck': return t('定期刷新 Magpie 清单并检查已安装脚本插件更新')
  }
}

/**
 * 维护设置。
 *
 * 两个任务收在一张分组表里（行之间只用发丝线），而不是两个带描边的小方块：
 * 开关与说明同一行、间隔输入贴在下面，一屏看完两项设置；底栏只有「取消 / 保存设置」。
 * 校验与保存流程与原实现完全一致：先整体校验间隔，再逐项提交，中途失败要提示「部分可能已保存」。
 */
export function MaintenanceSettings({ tasks, api, dailySweep, onClose, onSaved, onOpenWarmupConfig }: {
  tasks: MaintenanceTask[]
  api: MaintenanceApi
  /** 每日全量强刷的当前值（凭证维护那组下面那一行）；null/undefined = 该网关不支持 */
  dailySweep?: { enabled: boolean; at: string } | null
  onClose(): void
  onSaved(): void
  onOpenWarmupConfig?(): void
}) {
const [drafts, setDrafts] = React.useState<Record<string, Draft>>(() => Object.fromEntries(tasks.map(task => [task.id, {
    enabled: task.enabled,
    interval: String(task.interval),
    checkMode: task.checkMode,
    autoUpdate: task.autoUpdate,
  }])))
  const [sweepEnabled, setSweepEnabled] = React.useState(dailySweep?.enabled ?? true)
  const [sweepAt, setSweepAt] = React.useState(dailySweep?.at ?? '22:00')
  const [sweeping, setSweeping] = React.useState(false)
  const [sweepHint, setSweepHint] = React.useState('')
  const [sweepFailed, setSweepFailed] = React.useState(false)
  // 二次确认：一按就是「全账号轮换凭据 + 几分钟」，误点代价大
  const [confirmOpen, setConfirmOpen] = React.useState(false)
  const [busy, setBusy] = React.useState(false)
  const [error, setError] = React.useState('')
  const saving = React.useRef(false)
  const unsaved = React.useRef(new Set<MaintenanceTaskId>())
  const patch = (id: MaintenanceTaskId, next: Partial<Draft>) => setDrafts(previous => ({ ...previous, [id]: { ...previous[id], ...next } }))
const softwareDraft = drafts.updateCheck
  const saveSweep = async () => {
    // 先取出方法：TS 的可选方法在 await 之后会丢窄化，直接调会报"可能为 undefined"
    const save = api.saveDailySweep
    if (!save) return
    const saved = await save({ enabled: sweepEnabled, at: sweepAt.trim() })
    if (saved) {
      setSweepEnabled(saved.enabled)
      setSweepAt(saved.at)
    }
  }
  const runSweep = async () => {
    // 同上：可选方法先取出来，await 之后窄化会丢
    const run = api.runDailySweep
    if (!run) return
    setSweeping(true)
    setSweepHint('')
    setSweepFailed(false)
    try {
      await run()
      setSweepHint(t('已开始全量强刷：一两百个号要几分钟，结果会出现在「执行记录」里。'))
      onSaved()
    } catch (failure) {
      // 也包括「正在运行 / 距上次不足 1 秒」的 409：服务端同步抢占位，这里能立刻看到
      setSweepFailed(true)
      setSweepHint(t('全量强刷未能开始：{reason}', { reason: failure instanceof Error ? failure.message : String(failure) }))
    } finally {
      setSweeping(false)
    }
  }
  const save = async (event: React.FormEvent) => {
    event.preventDefault()
    if (saving.current) return
    for (const task of tasks) {
      if (task.id === 'accountWarmup') continue
      const draft = drafts[task.id]
      if (task.id === 'pluginCatalogCheck' && draft?.checkMode === 'follow') continue
      const value = draft?.interval.trim() ?? ''
      if (!/^\d+$/.test(value) || Number(value) < task.min || Number(value) > task.max) {
        setError(t('{name}间隔必须是 {min}–{max} 分钟的整数', { name: maintenanceLabel(task.id), min: task.min, max: task.max }))
        return
      }
    }
    if (api.saveDailySweep && !/^\d{1,2}:\d{1,2}$/.test(sweepAt.trim())) {
      setError(t('每日全量强刷的时刻必须是 HH:MM（例如 22:00）'))
      return
    }
    saving.current = true
    setBusy(true)
    setError('')
    try {
      for (const task of tasks) {
        const draft = drafts[task.id]
        if (task.id === 'accountWarmup') {
          if (!unsaved.current.has(task.id) && task.enabled === draft.enabled) continue
          unsaved.current.add(task.id)
          const result = await api.save(task.id, { enabled: draft.enabled })
          if (result.saved === false) throw new Error(t('维护设置未能保存到数据库，请检查磁盘空间和权限'))
          unsaved.current.delete(task.id)
          continue
        }
        const interval = Number(draft.interval)
        if (task.id === 'pluginCatalogCheck') {
          const modeChanged = draft.checkMode !== task.checkMode
          const autoChanged = draft.autoUpdate !== task.autoUpdate
          const customChanged = draft.checkMode !== 'follow' && (draft.enabled !== task.enabled || interval !== task.interval)
          if (!unsaved.current.has(task.id) && !modeChanged && !autoChanged && !customChanged) continue
          unsaved.current.add(task.id)
          const body: MaintenanceTaskPatch = draft.checkMode === 'follow'
            ? { checkMode: 'follow', autoUpdate: draft.autoUpdate }
            : { checkMode: 'custom', enabled: draft.enabled, interval, autoUpdate: draft.autoUpdate }
          const result = await api.save(task.id, body)
          if (result.saved === false) throw new Error(t('维护设置未能保存到数据库，请检查磁盘空间和权限'))
          unsaved.current.delete(task.id)
          continue
        }
        if (!unsaved.current.has(task.id) && task.enabled === draft.enabled && task.interval === interval) continue
        unsaved.current.add(task.id)
        const result = await api.save(task.id, { enabled: draft.enabled, interval })
        if (result.saved === false) throw new Error(t('维护设置未能保存到数据库，请检查磁盘空间和权限'))
        unsaved.current.delete(task.id)
      }
      await saveSweep()
      onSaved()
      onClose()
    } catch (failure) {
      setError(t('部分设置可能已保存，请核对后重试：{reason}', { reason: failure instanceof Error ? failure.message : String(failure) }))
      onSaved()
    } finally {
      saving.current = false
      setBusy(false)
    }
  }
return <>
    <Dialog open onOpenChange={(open, event) => { if (!open) { if (busy) event.cancel(); else onClose() } }}>
    <DialogContent className='flex max-h-[min(86dvh,760px)] w-[min(620px,calc(100vw-32px))] flex-col'>
      <form className='flex min-h-0 flex-1 flex-col' onSubmit={event => void save(event)}>
        <DialogHeader className='shrink-0 flex-col items-start gap-1'>
          <DialogTitle>{t('维护设置')}</DialogTitle>
          <DialogDescription className='text-xs leading-relaxed text-muted-foreground'>{t('自动维护与手动执行共用同一份结果记录')}</DialogDescription>
        </DialogHeader>
        <DialogBody className='flex min-h-0 flex-1 flex-col gap-3 overflow-y-auto'>
          {error ? <Alert variant='destructive'>{error}</Alert> : null}
          <div className='maintenance-setting-group'>
            {tasks.map((task, index) => {
              const draft = drafts[task.id]
              const follow = task.id === 'pluginCatalogCheck' && draft.checkMode === 'follow'
              return <div key={task.id} className={index ? 'maintenance-setting maintenance-divided' : 'maintenance-setting'}>
                <div className='maintenance-setting-heading'>
                  <div>
                    <h3>{maintenanceLabel(task.id)}</h3>
                    <p>{settingSummary(task.id)}</p>
                  </div>
                  {follow ? null : (
                    <Switch checked={draft.enabled} disabled={busy} aria-label={maintenanceLabel(task.id)}
                      onCheckedChange={enabled => patch(task.id, { enabled })} />
                  )}
                </div>
                {task.id === 'pluginCatalogCheck' ? (
                  <div className='mb-3 flex flex-col gap-2.5'>
                    <div className='flex items-center justify-between gap-3 text-[12.5px]'>
                      <span>{t('跟随「软件检查更新」计划')}</span>
                      <Switch checked={follow} disabled={busy} aria-label={t('跟随「软件检查更新」计划')}
                        onCheckedChange={checked => patch(task.id, {
                          checkMode: checked ? 'follow' : 'custom',
                          ...(checked ? {} : { enabled: softwareDraft?.enabled ?? task.enabled, interval: softwareDraft?.interval ?? draft.interval }),
                        })} />
                    </div>
                    {follow ? (
                      <p className='maintenance-muted'>
                        {softwareDraft?.enabled
                          ? t('当前跟随软件计划：已开启，每 {n} 分钟', { n: softwareDraft.interval || task.interval })
                          : t('当前跟随软件计划：已关闭')}
                      </p>
                    ) : null}
                    <div className='flex items-center justify-between gap-3 text-[12.5px]'>
                      <span>{t('自动更新已启用且已签名的插件')}</span>
                      <Switch checked={draft.autoUpdate === true} disabled={busy} aria-label={t('自动更新已启用且已签名的插件')}
                        onCheckedChange={autoUpdate => patch(task.id, { autoUpdate })} />
                    </div>
                  </div>
                ) : null}
                {task.id === 'accountWarmup' ? (
                  <div className='flex items-center justify-between gap-2 text-xs text-muted-foreground'>
                    <span className='truncate'>
                      {task.scheduleSummary || (draft.enabled ? t('自动预热已开启') : t('自动预热已关闭'))}
                      {task.warmupConfig?.prompt ? ` · ${t('提示词「{prompt}」', { prompt: task.warmupConfig.prompt })}` : ''}
                    </span>
                    {onOpenWarmupConfig ? (
                      <Button
                        type='button'
                        variant='outline'
                        size='xs'
                        disabled={busy}
                        onClick={() => {
                          onClose()
                          onOpenWarmupConfig()
                        }}
                      >
                        {t('配置预热规则')}
                      </Button>
                    ) : null}
                  </div>
                ) : follow ? null : (
                  <Field className='w-[220px]'>
                    <FieldLabel>{t('执行间隔（分钟）')}</FieldLabel>
                    <Input type='number' inputMode='numeric' min={task.min} max={task.max} step={1} disabled={busy || !draft.enabled}
                      value={draft.interval} onChange={event => patch(task.id, { interval: event.target.value })} />
                    <FieldDescription>{t('可填 {min}–{max}', { min: task.min, max: task.max })}</FieldDescription>
                  </Field>
                )}
              {/* 每日全量强刷：只挂在凭证维护这一组下面 —— 它刷的是凭证，不是模型目录。
                  用 `maintenance-subsection` 画一条顶部分隔线：它是这个任务内部的第二小节，
                  不是另一条任务（任务之间才用 `maintenance-divided`）。 */}
              {task.id === 'credentialMaintenance' && api.saveDailySweep ? <div className='maintenance-subsection'>
                <div className='maintenance-setting-heading'>
                  <div>
                    <h3>{t('每日全量强刷')}</h3>
                    <p>{t('每天到点后的第一趟把全部账号都刷一遍（不只看临期）；续期会轮换凭据，别让两个网关同时刷同一批号。')}</p>
                  </div>
                  <Switch checked={sweepEnabled} disabled={busy} aria-label={t('每日全量强刷')}
                    onCheckedChange={enabled => { setSweepEnabled(enabled); setSweepAt(previous => previous || '22:00') }} />
                </div>
                <Field className='w-[220px]'>
                  <FieldLabel>{t('强刷时刻（HH:MM）')}</FieldLabel>
                  <div className='flex items-center gap-2'>
                    <Input placeholder='22:00' disabled={busy || !sweepEnabled} value={sweepAt}
                      onChange={event => setSweepAt(event.target.value)} />
                    {/* 手动执行：不用等 22:00，点一下立刻全量刷一轮（服务端异步起，
                        结果去「执行记录」看；一两百个号要几分钟，这里不等） */}
                    {api.runDailySweep ? <Button type='button' variant='outline' size='sm'
                      disabled={busy || sweeping}
                      onClick={() => setConfirmOpen(true)}>
                      {sweeping ? <Spinner /> : null}{sweeping ? t('强刷中…') : t('立即强刷')}
                    </Button> : null}
                  </div>
                  <FieldDescription>{t('到点后的第一趟执行；当天只跑一次（跑过就记下来，重启不补）。')}</FieldDescription>
                </Field>
                {/* 成功 = 灰字；失败/被拒 = 红色 Alert（与弹窗顶部的错误同一视觉语言） */}
                {sweepHint ? (sweepFailed
                  ? <Alert variant='destructive'>{sweepHint}</Alert>
                  : <p className='maintenance-muted'>{sweepHint}</p>) : null}
              </div> : null}
            </div>
            })}
          </div>
          <p className='maintenance-muted'>{t('关闭自动维护不影响手动执行，也不影响对话请求所需的按需续期。')}</p>
        </DialogBody>
        <DialogFooter className='shrink-0 flex-wrap'>
          <Button type='button' variant='ghost' disabled={busy} onClick={onClose}>{t('取消')}</Button>
          <Button type='submit' disabled={busy}>{busy ? <Spinner /> : null}{busy ? t('保存中…') : t('保存设置')}</Button>
        </DialogFooter>
      </form>
    </DialogContent>
  </Dialog>
    {/* 二次确认：一按就是「全账号轮换凭据 + 几分钟」，误点代价大 */}
    {confirmOpen ? <Dialog open onOpenChange={next => { if (!next) setConfirmOpen(false) }}>
      <DialogContent className='w-[min(460px,calc(100vw-32px))]'>
        <DialogHeader className='flex-col items-start gap-1'>
          <DialogTitle>{t('确认执行全量强刷？')}</DialogTitle>
          <DialogDescription className='text-xs leading-relaxed text-muted-foreground'>
            {t('会立刻对全部账号各刷一次凭证（不支持续期、需要重新登录、正在被别处刷的账号会跳过），耗时几分钟，期间凭证会被轮换。')}
          </DialogDescription>
        </DialogHeader>
        <DialogFooter>
          <Button type='button' variant='ghost' onClick={() => setConfirmOpen(false)}>{t('取消')}</Button>
          <Button type='button' onClick={() => { setConfirmOpen(false); void runSweep() }}>{t('确认强刷')}</Button>
        </DialogFooter>
      </DialogContent>
    </Dialog> : null}
  </>
}
