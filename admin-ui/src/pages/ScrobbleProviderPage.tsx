import { useCallback, useEffect, useMemo, useRef, useState } from 'react'
import {
  Check,
  CheckCircle2,
  CloudDownload,
  CloudUpload,
  Copy,
  ExternalLink,
  History,
  Link2,
  RefreshCw,
  Save,
  Trash2,
  Unlink,
  XCircle,
} from 'lucide-react'
import {
  api,
  type ScrobbleDeviceCodeStart,
  type ScrobbleLogEntry,
  type ScrobbleOptionsPayload,
  type ScrobbleProviderId,
  type ScrobbleStatus,
} from '../api'
import { copyText } from '../clipboard'
import { useFeedback } from '../components/Feedback'
import { Button } from '../components/ui/button'
import {
  AlertBanner,
  Badge,
  EmptyState,
  LoadingState,
  PageHeader,
  SectionCard,
} from '../components/ui/primitives'
import { SwitchRow } from '../components/ui/switch'
import { formatDateTime } from '../lib/format'
import { cn } from '../lib/utils'

interface Props {
  provider: ScrobbleProviderId
}

const PROVIDER_META: Record<
  ScrobbleProviderId,
  { title: string; subtitle: string; hint: string; buttonLabel: string }
> = {
  trakt: {
    title: 'Trakt',
    subtitle: '连接当前登录用户的 Trakt 账号，实时同步播放进度、已看记录，并支持双向增量同步与片库 Collection 导出。',
    hint: '点击「连接 Trakt」后打开授权页输入 8 位配对码即可完成授权，观影数据仅同步至你自己的 Trakt 账号。',
    buttonLabel: '连接 Trakt',
  },
  ducklog: {
    title: 'DuckLog',
    subtitle: '连接当前登录用户的 DuckLog（feifeiduck）账号，实时同步观影记录与续播进度，并支持云端双向增量同步。',
    hint: '点击「连接 DuckLog」后打开授权页将自动填入配对码，确认授权后自动生效，观影数据仅同步至你自己的 DuckLog 账号。',
    buttonLabel: '连接 DuckLog',
  },
}

const ACTION_LABELS: Record<string, string> = {
  'oauth.connect': '连接账号',
  'oauth.disconnect': '断开连接',
  'scrobble.start': '开始播放',
  'scrobble.pause': '暂停播放',
  'scrobble.stop': '停止 / 完播',
  'history.add': '标记已看',
  'history.remove': '取消已看',
  'favorite.add': '添加收藏',
  'favorite.remove': '取消收藏',
  'sync.import': '云端拉取',
  'sync.export': '推送到云端',
}

function optionsFromStatus(status: ScrobbleStatus): ScrobbleOptionsPayload {
  return {
    Enabled: status.Enabled,
    ScrobbleEnabled: status.ScrobbleEnabled,
    SyncManualPlaystate: status.SyncManualPlaystate,
    SyncFavorites: status.SyncFavorites,
    SyncCollection: status.SupportsCollection ? status.SyncCollection : false,
    ImportWatchedEnabled: status.ImportWatchedEnabled,
    ImportPlaybackProgress: status.ImportPlaybackProgress,
    SkipUnwatchedImport: status.SkipUnwatchedImport,
    ExcludedLibraryIds: [...status.ExcludedLibraryIds],
  }
}

export default function ScrobbleProviderPage({ provider }: Props) {
  const meta = PROVIDER_META[provider]
  const feedback = useFeedback()

  const [status, setStatus] = useState<ScrobbleStatus | null>(null)
  const [logs, setLogs] = useState<ScrobbleLogEntry[]>([])
  const [form, setForm] = useState<ScrobbleOptionsPayload | null>(null)
  const [loading, setLoading] = useState(true)
  const [error, setError] = useState('')

  const [deviceFlow, setDeviceFlow] = useState<ScrobbleDeviceCodeStart | null>(null)
  const [deviceExpiresAt, setDeviceExpiresAt] = useState<number>(0)
  const [remainingSecs, setRemainingSecs] = useState<number>(0)
  const [startingAuth, setStartingAuth] = useState(false)
  const [copiedCode, setCopiedCode] = useState(false)

  const [saving, setSaving] = useState(false)
  const [syncingImport, setSyncingImport] = useState(false)
  const [syncingExport, setSyncingExport] = useState(false)
  const [disconnecting, setDisconnecting] = useState(false)
  const [refreshingLogs, setRefreshingLogs] = useState(false)

  const scopeSeqRef = useRef(0)
  const reqSeqRef = useRef(0)
  const authSeqRef = useRef(0)
  const pollTimerRef = useRef<number | null>(null)
  const pollActiveRef = useRef(false)

  const stopPolling = useCallback(() => {
    pollActiveRef.current = false
    if (pollTimerRef.current !== null) {
      window.clearTimeout(pollTimerRef.current)
      pollTimerRef.current = null
    }
  }, [])

  const loadData = useCallback(
    async (expectedScopeSeq?: number) => {
      const activeScope = expectedScopeSeq ?? scopeSeqRef.current
      const seq = ++reqSeqRef.current
      setLoading(true)
      setError('')
      try {
        const [statusData, logsData] = await Promise.all([
          api.getScrobbleStatus(provider),
          api.getScrobbleLogs(provider),
        ])
        if (scopeSeqRef.current !== activeScope || seq !== reqSeqRef.current) return
        setStatus(statusData)
        setForm(optionsFromStatus(statusData))
        setLogs(logsData)
      } catch (err) {
        if (scopeSeqRef.current !== activeScope || seq !== reqSeqRef.current) return
        setError(err instanceof Error ? err.message : '加载同步状态失败')
      } finally {
        if (scopeSeqRef.current === activeScope && seq === reqSeqRef.current) {
          setLoading(false)
        }
      }
    },
    [provider],
  )

  useEffect(() => {
    const scopeSeq = ++scopeSeqRef.current
    authSeqRef.current += 1
    stopPolling()
    setDeviceFlow(null)
    setDeviceExpiresAt(0)
    setRemainingSecs(0)
    setCopiedCode(false)
    setStartingAuth(false)
    setSaving(false)
    setSyncingImport(false)
    setSyncingExport(false)
    setDisconnecting(false)
    setRefreshingLogs(false)
    setStatus(null)
    setForm(null)
    setLogs([])
    void loadData(scopeSeq)
    return () => {
      scopeSeqRef.current += 1
      authSeqRef.current += 1
      stopPolling()
    }
  }, [provider, loadData, stopPolling])

  useEffect(() => {
    if (!deviceFlow || deviceExpiresAt <= 0) return
    const tick = () => {
      const secs = Math.max(0, Math.ceil((deviceExpiresAt - Date.now()) / 1000))
      setRemainingSecs(secs)
      if (secs <= 0) {
        stopPolling()
      }
    }
    tick()
    const id = window.setInterval(tick, 1000)
    return () => window.clearInterval(id)
  }, [deviceFlow, deviceExpiresAt, stopPolling])

  const isDirty = useMemo(() => {
    if (!status || !form) return false
    const baseline = optionsFromStatus(status)
    return JSON.stringify(baseline) !== JSON.stringify(form)
  }, [status, form])

  const optionsBusy = saving || syncingImport || syncingExport || loading
  const syncDisabled = optionsBusy || isDirty || !status?.Configured

  async function handleStartConnect() {
    stopPolling()
    setStartingAuth(true)
    setError('')
    const scopeSeq = scopeSeqRef.current
    const authSeq = ++authSeqRef.current
    const boundProvider = provider
    try {
      const started = await api.startScrobbleDeviceCode(boundProvider)
      if (scopeSeq !== scopeSeqRef.current || authSeq !== authSeqRef.current) return
      setDeviceFlow(started)
      setDeviceExpiresAt(Date.now() + started.ExpiresIn * 1000)
      setRemainingSecs(started.ExpiresIn)
      setCopiedCode(false)

      pollActiveRef.current = true
      const schedulePoll = (delaySecs: number) => {
        if (!pollActiveRef.current || scopeSeq !== scopeSeqRef.current || authSeq !== authSeqRef.current) return
        pollTimerRef.current = window.setTimeout(async () => {
          if (!pollActiveRef.current || scopeSeq !== scopeSeqRef.current || authSeq !== authSeqRef.current) return
          try {
            const res = await api.pollScrobbleDeviceCode(boundProvider)
            if (!pollActiveRef.current || scopeSeq !== scopeSeqRef.current || authSeq !== authSeqRef.current) return
            if (res.Status === 'authorized') {
              stopPolling()
              setDeviceFlow(null)
              feedback.toast.success(
                res.RemoteUsername
                  ? `已成功连接 ${meta.title}（${res.RemoteUsername}）`
                  : `已成功连接 ${meta.title}`,
              )
              await loadData(scopeSeq)
              return
            }
            if (res.Status === 'pending') {
              schedulePoll(Math.max(res.Interval || started.Interval || 5, 2))
              return
            }
            stopPolling()
            setDeviceFlow(null)
            feedback.toast.error(res.Error || '设备码授权未完成，请重试')
          } catch (err) {
            if (!pollActiveRef.current || scopeSeq !== scopeSeqRef.current || authSeq !== authSeqRef.current) return
            stopPolling()
            feedback.toast.error(err instanceof Error ? err.message : '轮询授权状态失败')
          }
        }, delaySecs * 1000)
      }
      schedulePoll(Math.max(started.Interval || 5, 2))
    } catch (err) {
      if (scopeSeq !== scopeSeqRef.current || authSeq !== authSeqRef.current) return
      feedback.toast.error(err instanceof Error ? err.message : '发起设备码授权失败')
    } finally {
      if (scopeSeq === scopeSeqRef.current && authSeq === authSeqRef.current) {
        setStartingAuth(false)
      }
    }
  }

  function handleCancelConnect() {
    authSeqRef.current += 1
    stopPolling()
    setDeviceFlow(null)
    setDeviceExpiresAt(0)
    setRemainingSecs(0)
    setStartingAuth(false)
  }

  async function handleCopyCode() {
    if (!deviceFlow) return
    try {
      await copyText(deviceFlow.UserCode)
      setCopiedCode(true)
      window.setTimeout(() => setCopiedCode(false), 1800)
    } catch {
      feedback.toast.error('复制失败，请手动选中配对码复制')
    }
  }

  async function handleDisconnect() {
    const scopeSeq = scopeSeqRef.current
    const boundProvider = provider
    const ok = await feedback.confirm({
      title: `断开 ${meta.title} 连接`,
      description: `断开后将撤销授权并停止你的 ${meta.title} 观影同步（不会删除本地已有观看记录）。`,
      confirmLabel: '确认断开',
      danger: true,
    })
    if (!ok || scopeSeq !== scopeSeqRef.current) return
    setDisconnecting(true)
    try {
      await api.disconnectScrobble(boundProvider)
      if (scopeSeq !== scopeSeqRef.current) return
      authSeqRef.current += 1
      stopPolling()
      setDeviceFlow(null)
      feedback.toast.success(`已断开 ${meta.title} 连接`)
      await loadData(scopeSeq)
    } catch (err) {
      if (scopeSeq !== scopeSeqRef.current) return
      feedback.toast.error(err instanceof Error ? err.message : '断开连接失败')
    } finally {
      if (scopeSeq === scopeSeqRef.current) {
        setDisconnecting(false)
      }
    }
  }

  async function handleSaveOptions() {
    if (!form || optionsBusy || !isDirty) return
    const scopeSeq = scopeSeqRef.current
    const boundProvider = provider
    const payload = { ...form, ExcludedLibraryIds: [...form.ExcludedLibraryIds] }
    setSaving(true)
    try {
      await api.updateScrobbleOptions(boundProvider, payload)
      if (scopeSeq !== scopeSeqRef.current) return
      feedback.toast.success('同步选项已保存')
      await loadData(scopeSeq)
    } catch (err) {
      if (scopeSeq !== scopeSeqRef.current) return
      feedback.toast.error(err instanceof Error ? err.message : '保存选项失败')
    } finally {
      if (scopeSeq === scopeSeqRef.current) {
        setSaving(false)
      }
    }
  }

  async function handleImport(forceFull: boolean) {
    if (syncDisabled) return
    const scopeSeq = scopeSeqRef.current
    const boundProvider = provider
    setSyncingImport(true)
    try {
      const report = await api.importScrobble(boundProvider, forceFull)
      if (scopeSeq !== scopeSeqRef.current) return
      const msg = report.SkippedUnchanged
        ? '远端记录无变化，无需更新'
        : `导入完成：已看电影 ${report.MoviesMarked}、剧集 ${report.EpisodesMarked}、续播 ${report.ProgressUpdated}`
      feedback.toast.success(report.Unmarked > 0 ? `${msg}、改为未看 ${report.Unmarked}` : msg)
      await loadData(scopeSeq)
    } catch (err) {
      if (scopeSeq !== scopeSeqRef.current) return
      feedback.toast.error(err instanceof Error ? err.message : '从云端拉取失败')
      await refreshLogsOnly(scopeSeq)
    } finally {
      if (scopeSeq === scopeSeqRef.current) {
        setSyncingImport(false)
      }
    }
  }

  async function handleExport() {
    if (syncDisabled) return
    const scopeSeq = scopeSeqRef.current
    const boundProvider = provider
    const includeCollection = Boolean(status?.SupportsCollection && form?.SyncCollection)
    setSyncingExport(true)
    try {
      const report = await api.exportScrobble(boundProvider)
      if (scopeSeq !== scopeSeqRef.current) return
      const extra = includeCollection ? `、片库 ${report.CollectionExported}` : ''
      feedback.toast.success(
        `推送完成：新增电影 ${report.MoviesExported}、剧集 ${report.EpisodesExported}${extra}`,
      )
      await loadData(scopeSeq)
    } catch (err) {
      if (scopeSeq !== scopeSeqRef.current) return
      feedback.toast.error(err instanceof Error ? err.message : '推送到云端失败')
      await refreshLogsOnly(scopeSeq)
    } finally {
      if (scopeSeq === scopeSeqRef.current) {
        setSyncingExport(false)
      }
    }
  }

  async function refreshLogsOnly(expectedScopeSeq?: number) {
    const scopeSeq = expectedScopeSeq ?? scopeSeqRef.current
    setRefreshingLogs(true)
    try {
      const logsData = await api.getScrobbleLogs(provider)
      if (scopeSeq === scopeSeqRef.current) setLogs(logsData)
    } catch {
      // ignore transient log refresh error
    } finally {
      if (scopeSeq === scopeSeqRef.current) setRefreshingLogs(false)
    }
  }

  async function handleClearLogs() {
    const scopeSeq = scopeSeqRef.current
    try {
      await api.clearScrobbleLogs(provider)
      if (scopeSeq !== scopeSeqRef.current) return
      setLogs([])
      feedback.toast.success('操作日志已清空')
    } catch (err) {
      if (scopeSeq !== scopeSeqRef.current) return
      feedback.toast.error(err instanceof Error ? err.message : '清空日志失败')
    }
  }

  function toggleExcludedLibrary(libraryId: string) {
    if (!form) return
    const exists = form.ExcludedLibraryIds.includes(libraryId)
    setForm({
      ...form,
      ExcludedLibraryIds: exists
        ? form.ExcludedLibraryIds.filter(id => id !== libraryId)
        : [...form.ExcludedLibraryIds, libraryId],
    })
  }

  if (loading && !status) {
    return <LoadingState label={`加载 ${meta.title} 配置...`} />
  }

  return (
    <div className="space-y-6">
      <div>
        <PageHeader
          title={meta.title}
          className="mb-1.5"
          actions={
            <Button variant="secondary" size="sm" onClick={() => void loadData()} disabled={optionsBusy || isDirty}>
              <RefreshCw className={cn('h-3.5 w-3.5', loading && 'animate-spin')} />
              刷新
            </Button>
          }
        />
        <p className="text-sm text-ink-muted">{meta.subtitle}</p>
      </div>

      {error && <AlertBanner tone="error">{error}</AlertBanner>}

      {/* 账号连接与手动同步 */}
      <SectionCard
        title="账号连接"
        action={
          status?.Connected ? (
            <Badge tone={status.Enabled ? 'success' : 'warning'}>
              {status.Enabled ? '已连接' : '已暂停'}
            </Badge>
          ) : (
            <Badge tone="neutral">未连接</Badge>
          )
        }
      >
        <p className="mb-4 text-xs text-ink-muted">{meta.hint}</p>

        {status && !status.Configured && (
          <div className="mb-4">
            <AlertBanner tone="info">
              当前构建未内置 {meta.title} 客户端凭据，请使用官方发布镜像或在编译期注入 CI Secrets。
            </AlertBanner>
          </div>
        )}

        {status?.LastError && (
          <div className="mb-4">
            <AlertBanner tone="error">最近异常：{status.LastError}</AlertBanner>
          </div>
        )}

        {status?.Connected ? (
          <div className="space-y-4">
            <div className="grid gap-3 sm:grid-cols-2 lg:grid-cols-3">
              <div className="rounded-xl border border-line bg-subtle/40 px-4 py-3">
                <div className="text-[11px] font-medium text-ink-faint">远端账号</div>
                <div className="mt-1 text-sm font-semibold text-ink">
                  {status.RemoteUsername || '已授权账号'}
                </div>
              </div>
              <div className="rounded-xl border border-line bg-subtle/40 px-4 py-3">
                <div className="text-[11px] font-medium text-ink-faint">上次同步时间</div>
                <div className="mt-1 text-sm font-semibold text-ink">
                  {formatDateTime(status.LastSyncAt, { empty: '从未同步', includeSeconds: true, rawOnInvalid: true })}
                </div>
              </div>
              <div className="rounded-xl border border-line bg-subtle/40 px-4 py-3">
                <div className="text-[11px] font-medium text-ink-faint">同步模式</div>
                <div className="mt-1 text-sm font-semibold text-ink">
                  {status.Enabled ? '实时同步 + 双向增量' : '已暂停（仅保留绑定）'}
                </div>
              </div>
            </div>

            {isDirty && (
              <div className="flex items-center gap-2 text-sm text-ink-muted">
                请先保存或放弃同步选项更改，再手动同步。
                <Button size="sm" variant="ghost" disabled={optionsBusy} onClick={() => setForm(optionsFromStatus(status))}>
                  放弃更改
                </Button>
              </div>
            )}
            <div className="flex flex-wrap items-center gap-2.5 pt-1">
              <Button
                variant="primary"
                size="sm"
                onClick={() => void handleImport(false)}
                disabled={syncDisabled}
              >
                <CloudDownload className={cn('h-4 w-4', syncingImport && 'animate-pulse')} />
                {syncingImport ? '正在拉取...' : '立即从云端拉取'}
              </Button>
              <Button
                variant="secondary"
                size="sm"
                onClick={() => void handleImport(true)}
                disabled={syncDisabled}
                title="忽略增量缓存，完整比对远端记录（新入库影片补齐已看状态时使用）"
              >
                全量强制拉取
              </Button>
              <Button
                variant="secondary"
                size="sm"
                onClick={() => void handleExport()}
                disabled={syncDisabled}
              >
                <CloudUpload className={cn('h-4 w-4', syncingExport && 'animate-pulse')} />
                {syncingExport ? '正在推送...' : '立即推送到云端'}
              </Button>
              <div className="flex-1" />
              <Button
                variant="secondary"
                size="sm"
                onClick={() => void handleStartConnect()}
                disabled={startingAuth || !status.Configured}
              >
                <Link2 className="h-3.5 w-3.5" />
                重新授权
              </Button>
              <Button
                variant="danger"
                size="sm"
                onClick={() => void handleDisconnect()}
                disabled={disconnecting}
              >
                <Unlink className="h-3.5 w-3.5" />
                {disconnecting ? '断开中...' : '断开连接'}
              </Button>
            </div>
          </div>
        ) : (
          <div className="flex flex-col items-start gap-4 sm:flex-row sm:items-center sm:justify-between">
            <p className="text-sm text-ink-muted">
              尚未绑定 {meta.title} 账号。完成设备码授权后即可自动同步你的观影进度与观看历史。
            </p>
            <Button
              variant="primary"
              onClick={() => void handleStartConnect()}
              disabled={startingAuth || !status?.Configured}
            >
              <Link2 className="h-4 w-4" />
              {startingAuth ? '正在获取配对码...' : meta.buttonLabel}
            </Button>
          </div>
        )}

        {/* 设备码授权面板 */}
        {deviceFlow && (
          <div className="mt-5 rounded-xl border border-accent/30 bg-accent-soft/20 p-5">
            <div className="flex flex-wrap items-start justify-between gap-3">
              <div>
                <h3 className="text-sm font-semibold text-ink">
                  请前往 {meta.title} 完成设备授权
                </h3>
                <p className="mt-1 text-xs text-ink-muted">
                  {provider === 'ducklog'
                    ? '点击下方「打开授权页」将自动预填配对码，登录并点击同意后本页面会自动完成连接。'
                    : '点击下方「打开授权页」，输入以下配对码并同意授权，本页面会自动检测并完成连接。'}
                </p>
              </div>
              <Badge tone="accent">
                {remainingSecs > 0 ? `剩余 ${remainingSecs}s` : '已过期'}
              </Badge>
            </div>

            <div className="mt-4 flex flex-wrap items-center gap-3">
              <div className="flex items-center gap-2 rounded-lg border border-line bg-surface px-4 py-2.5">
                <span className="font-mono text-2xl font-bold tracking-[0.22em] text-ink select-all">
                  {deviceFlow.UserCode}
                </span>
                <Button variant="ghost" size="icon-sm" onClick={() => void handleCopyCode()} title="复制配对码">
                  {copiedCode ? (
                    <Check className="h-4 w-4 text-emerald-500" />
                  ) : (
                    <Copy className="h-4 w-4" />
                  )}
                </Button>
              </div>

              <a
                href={deviceFlow.ActivateUrl}
                target="_blank"
                rel="noopener noreferrer"
                className="inline-flex h-10 items-center gap-1.5 rounded-lg bg-accent px-4 text-sm font-medium text-white shadow-sm transition-colors hover:bg-accent/90"
              >
                打开授权页
                <ExternalLink className="h-4 w-4" />
              </a>

              <Button variant="secondary" size="sm" onClick={handleCancelConnect}>
                取消
              </Button>
            </div>

            <p className="mt-3 text-[11px] text-ink-faint">
              正在自动等待授权确认（每 {deviceFlow.Interval} 秒检测一次）…
            </p>
          </div>
        )}
      </SectionCard>

      {/* 同步选项 */}
      {status?.Connected && form && (
        <SectionCard
          title="同步选项"
          action={
            <Button
              variant="primary"
              size="sm"
              onClick={() => void handleSaveOptions()}
              disabled={!isDirty || optionsBusy}
            >
              <Save className="h-3.5 w-3.5" />
              {saving ? '保存中...' : '保存更改'}
            </Button>
          }
        >
          <p className="mb-3 text-xs text-ink-muted">
            实时写操作均受单账号 API 限流器保护（自动合并与 1 req/s 节流），定时同步可在「计划任务」页分别配置 {meta.title} 导入与导出周期。
          </p>
          <div className="divide-y divide-line">
            <SwitchRow
              disabled={optionsBusy}
              label={`启用 ${meta.title} 同步`}
              hint="关闭后暂停实时上报与定时同步，但保留账号授权。"
              checked={form.Enabled}
              onCheckedChange={v => setForm({ ...form, Enabled: v })}
            />
            <SwitchRow
              disabled={optionsBusy}
              label="实时播放进度同步（Scrobble）"
              hint="在播放开始、暂停、恢复与完播时实时上报（自动去抖合并，不发送冗余心跳）。"
              checked={form.ScrobbleEnabled}
              onCheckedChange={v => setForm({ ...form, ScrobbleEnabled: v })}
            />
            <SwitchRow
              disabled={optionsBusy}
              label="手动标记已看 / 未看同步"
              hint="在客户端手动标记电影、单集、整季或整剧已看/未看时自动批量同步到云端。"
              checked={form.SyncManualPlaystate}
              onCheckedChange={v => setForm({ ...form, SyncManualPlaystate: v })}
            />
            <SwitchRow
              disabled={optionsBusy}
              label="收藏状态同步"
              hint="收藏或取消收藏电影与剧集时同步到云端收藏列表。"
              checked={form.SyncFavorites}
              onCheckedChange={v => setForm({ ...form, SyncFavorites: v })}
            />
            {status.SupportsCollection && (
              <SwitchRow
                disabled={optionsBusy}
                label="片库 Collection 导出"
                hint="执行导出时将本地电影与剧集目录增量同步到 Trakt Collection。"
                checked={form.SyncCollection}
                onCheckedChange={v => setForm({ ...form, SyncCollection: v })}
              />
            )}
            <SwitchRow
              disabled={optionsBusy}
              label="从云端导入已看记录"
              hint="拉取同步时以合并方式写入云端已看电影与剧集（取最新观看时间与最大播放次数，保留更新的本地重看续播进度）。"
              checked={form.ImportWatchedEnabled}
              onCheckedChange={v => setForm({ ...form, ImportWatchedEnabled: v })}
            />
            <SwitchRow
              disabled={optionsBusy}
              label="从云端导入续播进度"
              hint="拉取同步时仅当云端暂停时间更新时，写入本地「继续观看」列表，绝不倒退本地进度。"
              checked={form.ImportPlaybackProgress}
              onCheckedChange={v => setForm({ ...form, ImportPlaybackProgress: v })}
            />
            <SwitchRow
              disabled={optionsBusy}
              label="安全合并：跳过未看覆盖"
              hint="推荐开启。开启后云端缺失记录不会反向清除本地已看历史。"
              checked={form.SkipUnwatchedImport}
              onCheckedChange={v => setForm({ ...form, SkipUnwatchedImport: v })}
            />
          </div>

          {status.AvailableLibraries.length > 0 && (
            <div className="mt-5 border-t border-line pt-4">
              <div className="text-sm font-medium text-ink">排除媒体库</div>
              <p className="mt-0.5 text-xs text-ink-muted">
                被选中的媒体库不会触发实时同步，也不参与双向拉取/推送。
              </p>
              <div className="mt-3 flex flex-wrap gap-2">
                {status.AvailableLibraries.map(lib => {
                  const excluded = form.ExcludedLibraryIds.includes(lib.Id)
                  return (
                    <button
                      key={lib.Id}
                      type="button"
                      disabled={optionsBusy}
                      onClick={() => toggleExcludedLibrary(lib.Id)}
                      className={cn(
                        'inline-flex items-center gap-1.5 rounded-full border px-3 py-1 text-xs font-medium transition-colors',
                        excluded
                          ? 'border-amber-500/50 bg-amber-500/15 text-amber-400'
                          : 'border-line bg-surface text-ink-muted hover:border-line-strong hover:text-ink',
                      )}
                    >
                      <span>{lib.Name}</span>
                      {excluded && <span className="text-[10px]">（已排除）</span>}
                    </button>
                  )
                })}
              </div>
            </div>
          )}
        </SectionCard>
      )}

      {/* 最近同步日志 */}
      <SectionCard
        title="最近同步日志"
        action={
          <div className="flex items-center gap-2">
            <Button
              variant="secondary"
              size="sm"
              onClick={() => void refreshLogsOnly()}
              disabled={refreshingLogs}
            >
              <RefreshCw className={cn('h-3.5 w-3.5', refreshingLogs && 'animate-spin')} />
              刷新
            </Button>
            {logs.length > 0 && (
              <Button variant="ghost" size="sm" onClick={() => void handleClearLogs()}>
                <Trash2 className="h-3.5 w-3.5" />
                清空
              </Button>
            )}
          </div>
        }
      >
        <p className="mb-3 text-xs text-ink-muted">
          内存中保留当前用户在该平台最近 50 条操作记录（已脱敏）。
        </p>
        {logs.length === 0 ? (
          <EmptyState
            icon={<History className="h-6 w-6" />}
            title={`暂无 ${meta.title} 同步记录`}
            compact
          />
        ) : (
          <div className="divide-y divide-line">
            {logs.map((entry, index) => (
              <div
                key={`${entry.Timestamp}-${index}`}
                className="flex items-start justify-between gap-3 py-2.5 text-xs"
              >
                <div className="flex items-start gap-2.5 min-w-0">
                  {entry.Success ? (
                    <CheckCircle2 className="mt-0.5 h-4 w-4 shrink-0 text-emerald-500" />
                  ) : (
                    <XCircle className="mt-0.5 h-4 w-4 shrink-0 text-rose-500" />
                  )}
                  <div className="min-w-0">
                    <div className="flex flex-wrap items-center gap-2">
                      <span className="font-medium text-ink">
                        {ACTION_LABELS[entry.Action] || entry.Action}
                      </span>
                      <span className="text-ink-muted break-all">{entry.Detail}</span>
                    </div>
                  </div>
                </div>
                <span className="shrink-0 font-mono text-[11px] text-ink-faint">
                  {formatDateTime(entry.Timestamp, { empty: '从未同步', includeSeconds: true, rawOnInvalid: true })}
                </span>
              </div>
            ))}
          </div>
        )}
      </SectionCard>
    </div>
  )
}
