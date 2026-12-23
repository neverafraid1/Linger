import { type FormEvent, useCallback, useEffect, useMemo, useRef, useState } from 'react'
import { Link } from 'react-router-dom'
import {
  AlertTriangle,
  ArrowRightLeft,
  BarChart3,
  CheckCircle2,
  Download,
  FolderKanban,
  History,
  ListVideo,
  Plus,
  RefreshCw,
  Server,
  Trash2,
  Users,
  X,
} from 'lucide-react'
import {
  api,
  type EmbyImportJob,
  type EmbyMigrationLibrary,
  type EmbyMigrationModuleSummary,
  type EmbyMigrationPreview,
  type EmbyMigrationSummary,
  subscribeAdminEvents,
} from '../api'
import {
  applyMigrationProgressEvent,
  buildMigrationRequestPayload,
  buildSubmittedPathMappings,
  clampTimezoneOffset,
  defaultPreviewOptions,
  getDefaultHistoryDays,
  getHistoryDaysOptions,
  getMigrationJobBadge,
  hasUnmappedSameNameWarning,
  parseTimezoneOffsetInput,
  validateUserMappingsForSubmit,
} from './embyMigrationLogic'
import { useFeedback } from '../components/Feedback'
import { Button } from '../components/ui/button'
import { Field, Input } from '../components/ui/input'
import {
  AlertBanner,
  Badge,
  EmptyState,
  PageHeader,
  SectionCard,
} from '../components/ui/primitives'
import { SwitchRow } from '../components/ui/switch'
import { formatDateTime } from '../lib/format'
import { cn } from '../lib/utils'

const PHASE_LABELS: Record<string, string> = {
  queued: '排队中',
  connect: '连接源服务器',
  library: '准备媒体库',
  scan: '扫描媒体库',
  people: '同步演员资料',
  metadata: '导入元数据',
  artwork: '导入封面图片',
  collection: '导入合集',
  user: '处理用户账号',
  user_data: '同步观影记录与收藏',
  playlist: '同步播放列表',
  playback_history: '导入播放统计历史',
  complete: '迁移完成',
  error: '发生错误',
}

function SourceLibraryImage({ library }: { library: EmbyMigrationLibrary }) {
  return library.PrimaryImageDataUrl ? (
    <img src={library.PrimaryImageDataUrl} alt="" className="h-9 w-9 shrink-0 rounded-md object-cover" />
  ) : (
    <div aria-hidden="true" className="h-9 w-9 shrink-0 rounded-md bg-subtle" />
  )
}

function ModuleSummaryGrid({ summary }: { summary?: EmbyMigrationSummary | null }) {
  if (!summary) return null
  const rawEntries: { key: keyof EmbyMigrationSummary; label: string; data?: EmbyMigrationModuleSummary }[] = [
    { key: 'Libraries', label: '媒体库', data: summary.Libraries },
    { key: 'Collections', label: '合集', data: summary.Collections },
    { key: 'Users', label: '用户', data: summary.Users },
    { key: 'UserData', label: '观影与收藏', data: summary.UserData },
    { key: 'Playlists', label: '播放列表', data: summary.Playlists },
    { key: 'PlaybackHistory', label: '播放统计', data: summary.PlaybackHistory },
  ]
  const entries = rawEntries.filter(item => {
    const d = item.data
    return d && (d.Imported + d.Linked + d.Deferred + d.Skipped + d.Failed > 0)
  })
  if (entries.length === 0) return null

  return (
    <div className="grid grid-cols-2 gap-2.5 sm:grid-cols-3 lg:grid-cols-6">
      {entries.map(({ key, label, data }) => (
        <div key={key} className="rounded-lg border border-line bg-surface px-3 py-2 text-xs">
          <div className="font-medium text-ink">{label}</div>
          <div className="mt-1 flex flex-wrap gap-x-2 gap-y-0.5 text-[11px] text-ink-muted tabular-nums">
            {data!.Imported > 0 && <span className="text-emerald-500">成功 {data!.Imported}</span>}
            {data!.Linked > 0 && <span className="text-sky-500">关联 {data!.Linked}</span>}
            {data!.Deferred > 0 && <span className="text-amber-500">待匹配 {data!.Deferred}</span>}
            {data!.Skipped > 0 && <span>跳过 {data!.Skipped}</span>}
            {data!.Failed > 0 && <span className="text-rose-500">失败 {data!.Failed}</span>}
          </div>
        </div>
      ))}
    </div>
  )
}

export default function EmbyMigrationPage() {
  const feedback = useFeedback()
  const [serverUrl, setServerUrl] = useState('')
  const [apiKey, setApiKey] = useState('')
  const [connecting, setConnecting] = useState(false)
  const [submitting, setSubmitting] = useState(false)
  const [error, setError] = useState('')

  const [preview, setPreview] = useState<EmbyMigrationPreview | null>(null)
  const [selectedLibraries, setSelectedLibraries] = useState<Set<string>>(new Set())
  const [selectedUsers, setSelectedUsers] = useState<Set<string>>(new Set())
  // source_user_id -> '' (create new) | target_user_id
  const [userMappingMap, setUserMappingMap] = useState<Record<string, string>>({})
  const [pathRows, setPathRows] = useState<Array<{ from: string; to: string }>>([])

  // Data module switches
  const [importUserData, setImportUserData] = useState(true)
  const [importPlaylists, setImportPlaylists] = useState(true)
  const [replaceExistingPlaylists, setReplaceExistingPlaylists] = useState(false)
  const [importPlaybackHistory, setImportPlaybackHistory] = useState(false)
  const [playbackHistoryDays, setPlaybackHistoryDays] = useState(90)
  const [sourceTzInput, setSourceTzInput] = useState(() =>
    String(clampTimezoneOffset(-new Date().getTimezoneOffset())),
  )

  // Jobs
  const [jobs, setJobs] = useState<EmbyImportJob[]>([])
  const [activeJobId, setActiveJobId] = useState<string | null>(null)
  const [loadingJobs, setLoadingJobs] = useState(true)
  const knownJobIdsRef = useRef<Set<string>>(new Set())
  const syncRequestSeqRef = useRef(0)

  // Clear in-memory API key on unmount.
  useEffect(() => {
    return () => {
      setApiKey('')
    }
  }, [])

  const syncJobs = useCallback(async (surfaceError = false) => {
    const seq = ++syncRequestSeqRef.current
    try {
      const result = await api.getEmbyImportJobs()
      if (seq !== syncRequestSeqRef.current) return
      knownJobIdsRef.current = new Set(result.map(entry => entry.Id))
      setJobs(result)
      setActiveJobId(prev => {
        if (prev && result.some(j => j.Id === prev)) return prev
        const running = result.find(j => j.State === 'Running' || j.State === 'Queued')
        return running ? running.Id : prev
      })
    } catch (reason) {
      if (seq !== syncRequestSeqRef.current) return
      if (surfaceError) {
        setError(reason instanceof Error ? reason.message : '无法读取迁移任务列表')
      }
    } finally {
      if (seq === syncRequestSeqRef.current) {
        setLoadingJobs(false)
      }
    }
  }, [])

  useEffect(() => {
    void syncJobs(true)
  }, [syncJobs])

  useEffect(() => {
    return subscribeAdminEvents(event => {
      if (event.MessageType === 'AdminEventsReconnected') {
        void syncJobs(false)
        return
      }
      if (event.MessageType !== 'EmbyMigrationProgress' || !event.Data) return
      const data = event.Data
      const jobId = typeof data.JobId === 'string' ? data.JobId : ''
      if (!jobId) return
      const done = data.Done === true
      const isKnown = knownJobIdsRef.current.has(jobId)
      if (isKnown) {
        setJobs(current =>
          current.map(entry => (entry.Id === jobId ? applyMigrationProgressEvent(entry, data) : entry)),
        )
      }
      if (done || !isKnown) {
        void syncJobs(false)
      }
    })
  }, [syncJobs])

  const hasRunningJob = useMemo(
    () => jobs.some(j => j.State === 'Queued' || j.State === 'Running'),
    [jobs],
  )

  // Periodic authoritative calibration while a job is active so a transient
  // WebSocket drop/missed terminal event can never strand the page in "running".
  useEffect(() => {
    if (!hasRunningJob) return
    const timer = window.setInterval(() => {
      void syncJobs(false)
    }, 5000)
    return () => window.clearInterval(timer)
  }, [hasRunningJob, syncJobs])

  const activeJob = useMemo(
    () => jobs.find(j => j.Id === activeJobId) ?? null,
    [jobs, activeJobId],
  )

  const supportedLibraries = useMemo(
    () => preview?.Libraries.filter(l => l.Supported) ?? [],
    [preview],
  )

  const historyDaysOptions = useMemo(
    () => getHistoryDaysOptions(preview?.CurrentPlaybackRetentionDays ?? 0),
    [preview?.CurrentPlaybackRetentionDays],
  )

  function clearPreviewState() {
    setPreview(null)
    setSelectedLibraries(new Set())
    setSelectedUsers(new Set())
    setUserMappingMap({})
    setPathRows([])
    const defaults = defaultPreviewOptions(-new Date().getTimezoneOffset())
    setImportPlaybackHistory(defaults.importPlaybackHistory)
    setReplaceExistingPlaylists(defaults.replaceExistingPlaylists)
    setSourceTzInput(String(defaults.sourceTzOffsetMinutes))
  }

  async function handleConnect(event: FormEvent) {
    event.preventDefault()
    setConnecting(true)
    setError('')
    clearPreviewState()
    try {
      const result = await api.previewEmbyMigration(serverUrl.trim(), apiKey.trim())
      setPreview(result)
      setSelectedLibraries(new Set(result.Libraries.filter(l => l.Supported).map(l => l.Id)))
      setSelectedUsers(new Set(result.Users.map(u => u.Id)))

      // Pre-populate mappings ONLY for users previously imported from this exact source server.
      const nextMappings: Record<string, string> = {}
      for (const srcUser of result.Users) {
        const previouslyImported = result.ExistingUsers.find(
          existing =>
            existing.SourceServerId === result.ServerId &&
            existing.SourceUserId === srcUser.Id,
        )
        nextMappings[srcUser.Id] = previouslyImported ? previouslyImported.Id : ''
      }
      setUserMappingMap(nextMappings)

      // Collect all distinct source locations across preview libraries so even
      // user-data-only migrations can remap local paths cleanly.
      const uniquePaths = Array.from(
        new Set(result.Libraries.flatMap(l => l.Locations).filter(Boolean)),
      )
      setPathRows(uniquePaths.map(p => ({ from: p, to: p })))

      setPlaybackHistoryDays(getDefaultHistoryDays(result.CurrentPlaybackRetentionDays))
    } catch (reason) {
      setError(reason instanceof Error ? reason.message : '无法连接源 Emby 服务器')
    } finally {
      setConnecting(false)
    }
  }

  function toggleLibrary(id: string) {
    setSelectedLibraries(curr => {
      const next = new Set(curr)
      if (next.has(id)) next.delete(id)
      else next.add(id)
      return next
    })
  }

  function toggleUser(id: string) {
    setSelectedUsers(curr => {
      const next = new Set(curr)
      if (next.has(id)) next.delete(id)
      else next.add(id)
      return next
    })
  }

  async function handleStartMigration() {
    if (!preview) return
    const libIds = Array.from(selectedLibraries)
    const userIds = Array.from(selectedUsers)
    if (libIds.length === 0 && userIds.length === 0) {
      setError('请至少选择一个媒体库或用户')
      return
    }

    const pathRes = buildSubmittedPathMappings(pathRows, preview, selectedLibraries)
    if (!pathRes.ok) {
      setError(pathRes.error)
      return
    }

    const mappingRes = validateUserMappingsForSubmit(preview, userIds, userMappingMap)
    if (!mappingRes.ok) {
      setError(mappingRes.error)
      return
    }

    const enableHistory =
      userIds.length > 0 && preview.PlaybackReportingAvailable && importPlaybackHistory
    let parsedTzOffset = clampTimezoneOffset(-new Date().getTimezoneOffset())
    if (enableHistory) {
      const parsed = parseTimezoneOffsetInput(sourceTzInput)
      if (parsed === null) {
        setError('源服务器时区偏移必须为 -720 到 840 之间的整数（单位：分钟）')
        return
      }
      parsedTzOffset = parsed
    }

    setSubmitting(true)
    setError('')
    try {
      const accepted = await api.importEmbyMigration(
        buildMigrationRequestPayload({
          serverUrl,
          apiKey,
          preview,
          libraryIds: libIds,
          userIds,
          pathMappings: pathRes.mappings,
          userMappings: mappingRes.mappings,
          importUserData,
          importPlaylists,
          replaceExistingPlaylists,
          importPlaybackHistory,
          playbackHistoryDays,
          sourceTzOffsetMinutes: parsedTzOffset,
        }),
      )
      const optimisticJob: EmbyImportJob = {
        Id: accepted.Id,
        Scope: libIds.length > 0 && userIds.length > 0 ? 'Full' : libIds.length > 0 ? 'Libraries' : 'UsersAndData',
        SourceUrl: serverUrl.trim(),
        State: accepted.State,
        Phase: 'queued',
        CurrentName: null,
        CurrentType: null,
        Processed: 0,
        Total: 0,
        Imported: 0,
        Skipped: 0,
        Failed: 0,
        Message: '已加入后台迁移队列',
        Error: null,
        CreatedAt: new Date().toISOString(),
      }
      knownJobIdsRef.current.add(accepted.Id)
      setJobs(curr => [optimisticJob, ...curr.filter(j => j.Id !== accepted.Id)])
      setActiveJobId(accepted.Id)
      // Clear API key from memory immediately after successful submission.
      setApiKey('')
      clearPreviewState()
      feedback.toast.success('迁移任务已启动，可在下方实时查看进度')
    } catch (reason) {
      setError(reason instanceof Error ? reason.message : '提交迁移任务失败')
    } finally {
      setSubmitting(false)
    }
  }

  async function handleDeleteJob(job: EmbyImportJob) {
    const ok = await feedback.confirm({
      title: '删除迁移任务记录',
      description: '确定删除这条已结束的迁移任务记录吗？不会影响已导入的数据。',
      confirmLabel: '删除',
      danger: true,
    })
    if (!ok) return
    try {
      await api.deleteEmbyImportJob(job.Id)
      setJobs(curr => curr.filter(j => j.Id !== job.Id))
      if (activeJobId === job.Id) setActiveJobId(null)
      feedback.toast.success('任务记录已删除')
    } catch (reason) {
      feedback.toast.error(reason instanceof Error ? reason.message : '删除任务记录失败')
    }
  }

  const retentionExceedsWarning =
    preview &&
    importPlaybackHistory &&
    preview.CurrentPlaybackRetentionDays > 0 &&
    playbackHistoryDays > preview.CurrentPlaybackRetentionDays

  return (
    <div className="space-y-5">
      <PageHeader
        title="Emby 一键迁移"
        actions={
          <Button
            variant="secondary"
            size="sm"
            onClick={() => void syncJobs(true)}
            disabled={loadingJobs}
          >
            <RefreshCw className={cn('h-3.5 w-3.5', loadingJobs && 'animate-spin')} />
            刷新任务
          </Button>
        }
      />

      {error && <AlertBanner tone="error">{error}</AlertBanner>}

      {/* ── Step 0: 源 Emby 连接 ─────────────────────────────── */}
      <SectionCard
        title="连接源 Emby 服务器"
        icon={<Server className="h-4 w-4" />}
        action={
          preview && (
            <div className="flex flex-wrap items-center gap-2">
              <Badge tone="success">
                {preview.ServerName}
                {preview.ServerVersion ? ` · v${preview.ServerVersion}` : ''}
              </Badge>
              {preview.PlaybackReportingAvailable && (
                <Badge tone="accent">已检测到 Playback Reporting</Badge>
              )}
            </div>
          )
        }
      >
        <form onSubmit={handleConnect} className="space-y-3">
          <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
            <Field label="源 Emby 地址（需 Linlang 容器可直连）">
              <Input
                value={serverUrl}
                onChange={e => {
                  setServerUrl(e.target.value)
                  if (preview) clearPreviewState()
                }}
                placeholder="http://192.168.1.10:8096"
                disabled={connecting || submitting}
                required
              />
            </Field>
            <Field label="源 Emby 管理员 API Key（仅内存使用，不持久化）">
              <Input
                type="password"
                value={apiKey}
                onChange={e => {
                  setApiKey(e.target.value)
                  if (preview) clearPreviewState()
                }}
                autoComplete="off"
                disabled={connecting || submitting}
                required
              />
            </Field>
          </div>
          <div className="flex flex-wrap items-center gap-3">
            <Button
              type="submit"
              variant="secondary"
              disabled={connecting || submitting || !serverUrl.trim() || !apiKey.trim()}
            >
              <ArrowRightLeft className="h-4 w-4" />
              {connecting ? '正在连接读取...' : preview ? '重新读取源服务器' : '连接并读取可迁移项'}
            </Button>
            {hasRunningJob && (
              <span className="text-xs text-amber-500">
                当前已有运行中的迁移任务，请等待完成后再发起新任务。
              </span>
            )}
          </div>
        </form>
      </SectionCard>

      {/* ── 配置区（预览成功后展开）─────────────────────────────── */}
      {preview && (
        <div className="space-y-5">
          {/* Step 1: 媒体库与合集 */}
          <SectionCard
            title={`1. 媒体库与合集（已选 ${selectedLibraries.size} / ${supportedLibraries.length}）`}
            icon={<FolderKanban className="h-4 w-4" />}
            action={
              <div className="flex items-center gap-2">
                <Button
                  variant="ghost"
                  size="sm"
                  onClick={() =>
                    setSelectedLibraries(new Set(supportedLibraries.map(l => l.Id)))
                  }
                >
                  全选
                </Button>
                <Button
                  variant="ghost"
                  size="sm"
                  onClick={() => setSelectedLibraries(new Set())}
                >
                  全不选
                </Button>
              </div>
            }
          >
            <p className="mb-3 text-xs text-ink-muted">
              可选择全部或部分电影、剧集、合集库导入（含元数据、媒体流、章节、演员与图片）。若已建好媒体库，也可全部取消勾选，仅迁移下方用户与观影数据。
            </p>
            {preview.Libraries.length === 0 ? (
              <EmptyState icon={<FolderKanban className="h-6 w-6" />} title="源服务器没有媒体库" />
            ) : (
              <div className="grid grid-cols-1 gap-2 sm:grid-cols-2">
                {preview.Libraries.map(lib => {
                  const checked = lib.Supported && selectedLibraries.has(lib.Id)
                  return (
                    <label
                      key={lib.Id}
                      className={cn(
                        'flex items-center gap-3 rounded-xl border border-line px-3.5 py-2.5 text-sm transition-colors',
                        lib.Supported
                          ? 'cursor-pointer hover:bg-subtle'
                          : 'cursor-not-allowed opacity-45',
                        checked && 'border-accent/60 bg-accent-soft/40',
                      )}
                    >
                      <input
                        type="checkbox"
                        className="h-4 w-4 accent-sky-500"
                        checked={checked}
                        disabled={!lib.Supported || submitting}
                        onChange={() => toggleLibrary(lib.Id)}
                      />
                      <SourceLibraryImage library={lib} />
                      <div className="min-w-0 flex-1">
                        <div className="truncate font-medium text-ink">{lib.Name}</div>
                        <div className="truncate text-xs text-ink-muted">
                          {lib.CollectionType === 'boxsets'
                            ? '合集库（支持电影与剧集成员）'
                            : `${lib.CollectionType} · ${lib.Locations.join(', ') || '-'}`}
                          {!lib.Supported ? ' · 暂不支持' : ''}
                        </div>
                      </div>
                    </label>
                  )
                })}
              </div>
            )}

            {/* 独立路径映射区（媒体库导入与纯用户数据导入均可使用） */}
            <div className="mt-5 border-t border-line pt-4">
              <div className="mb-2 flex items-center justify-between gap-2">
                <div>
                  <div className="text-xs font-semibold text-ink">
                    路径映射（源 Emby 路径 → Linlang 容器路径）
                  </div>
                  <div className="text-[11px] text-ink-faint">
                    用于媒体库创建扫描，以及纯用户数据迁移时按路径匹配无外部 ID 的本地视频。
                  </div>
                </div>
                <Button
                  variant="secondary"
                  size="sm"
                  disabled={submitting}
                  onClick={() => setPathRows(rows => [...rows, { from: '', to: '' }])}
                >
                  <Plus className="h-3.5 w-3.5" />
                  添加映射
                </Button>
              </div>
              {pathRows.length === 0 ? (
                <div className="text-xs text-ink-faint">暂无路径映射（如需按路径匹配可点击上方添加）。</div>
              ) : (
                <div className="space-y-2">
                  {pathRows.map((row, idx) => (
                    <div key={idx} className="grid grid-cols-1 items-center gap-2 sm:grid-cols-[1fr_1fr_auto]">
                      <Input
                        value={row.from}
                        onChange={e =>
                          setPathRows(curr =>
                            curr.map((item, i) => (i === idx ? { ...item, from: e.target.value } : item)),
                          )
                        }
                        placeholder="源 Emby 路径，如 /strm/电影"
                        className="font-mono text-xs"
                        disabled={submitting}
                      />
                      <Input
                        value={row.to}
                        onChange={e =>
                          setPathRows(curr =>
                            curr.map((item, i) => (i === idx ? { ...item, to: e.target.value } : item)),
                          )
                        }
                        placeholder="Linlang 容器路径，如 /media/电影"
                        className="font-mono text-xs"
                        disabled={submitting}
                      />
                      <Button
                        variant="ghost"
                        size="sm"
                        disabled={submitting}
                        onClick={() => setPathRows(curr => curr.filter((_, i) => i !== idx))}
                      >
                        <X className="h-3.5 w-3.5" />
                      </Button>
                    </div>
                  ))}
                </div>
              )}
            </div>
          </SectionCard>

          {/* Step 2: 用户与个人数据 */}
          <SectionCard
            title={`2. 用户与个人数据（已选 ${selectedUsers.size} / ${preview.Users.length}）`}
            icon={<Users className="h-4 w-4" />}
            action={
              <div className="flex items-center gap-2">
                <Button
                  variant="ghost"
                  size="sm"
                  onClick={() => setSelectedUsers(new Set(preview.Users.map(u => u.Id)))}
                >
                  全选
                </Button>
                <Button
                  variant="ghost"
                  size="sm"
                  onClick={() => setSelectedUsers(new Set())}
                >
                  全不选
                </Button>
              </div>
            }
          >
            <p className="mb-3 text-xs text-ink-muted">
              新建账号采用随机不可知密码并默认禁用（重设密码后启用）；关联已有 Linlang 账号时仅同步下方勾选的个人数据，<strong>绝不修改</strong>其密码、启用状态或权限策略。
            </p>
            {preview.Users.length === 0 ? (
              <EmptyState icon={<Users className="h-6 w-6" />} title="源服务器没有用户" />
            ) : (
              <div className="divide-y divide-line rounded-xl border border-line bg-canvas/40">
                {preview.Users.map(u => {
                  const checked = selectedUsers.has(u.Id)
                  const mappedTargetId = userMappingMap[u.Id] || ''
                  const unmappedSameName = hasUnmappedSameNameWarning(
                    preview,
                    u,
                    checked,
                    mappedTargetId,
                  )
                  return (
                    <div
                      key={u.Id}
                      className="flex flex-col gap-2 px-3.5 py-2.5 sm:flex-row sm:items-center sm:justify-between"
                    >
                      <label className="flex cursor-pointer items-center gap-3 text-sm">
                        <input
                          type="checkbox"
                          className="h-4 w-4 accent-sky-500"
                          checked={checked}
                          disabled={submitting}
                          onChange={() => toggleUser(u.Id)}
                        />
                        <div>
                          <div className="flex flex-wrap items-center gap-2 font-medium text-ink">
                            <span>{u.Name}</span>
                            <Badge tone={u.Policy?.IsAdministrator ? 'accent' : 'neutral'}>
                              {u.Policy?.IsAdministrator ? '源管理员' : '普通用户'}
                            </Badge>
                            {unmappedSameName && (
                              <Badge tone="warning">
                                本地已有同名用户，未关联将跳过
                              </Badge>
                            )}
                          </div>
                        </div>
                      </label>

                      <div className="flex items-center gap-2 pl-7 sm:pl-0">
                        <span className="shrink-0 text-xs text-ink-faint">目标：</span>
                        <select
                          value={mappedTargetId}
                          disabled={!checked || submitting}
                          onChange={e =>
                            setUserMappingMap(curr => ({ ...curr, [u.Id]: e.target.value }))
                          }
                          className="h-8 max-w-64 rounded-lg border border-line bg-surface px-2.5 text-xs text-ink disabled:opacity-45 focus:border-accent focus:outline-none"
                        >
                          <option value="">新建禁用用户（自动续接同源迁移账号）</option>
                          {preview.ExistingUsers.map(ex => (
                            <option key={ex.Id} value={ex.Id}>
                              关联已有：{ex.Name}
                              {ex.IsAdministrator ? '（管理员）' : ''}
                              {ex.SourceServerId === preview.ServerId && ex.SourceUserId === u.Id
                                ? ' · 曾迁移'
                                : ''}
                            </option>
                          ))}
                        </select>
                      </div>
                    </div>
                  )
                })}
              </div>
            )}

            {/* 数据模块开关 */}
            <div className="mt-5 space-y-1 border-t border-line pt-4">
              <SwitchRow
                label="同步观影记录、播放进度与收藏"
                hint="包含已看状态、播放次数、继续观看进度、影片/剧集收藏与合集收藏；采用时间感知非破坏合并，绝不恢复本地主动标记的未看状态或覆盖更新的进度。"
                checked={importUserData}
                disabled={selectedUsers.size === 0 || submitting}
                onCheckedChange={setImportUserData}
              />
              <SwitchRow
                label="同步个人视频播放列表"
                hint="迁移视频播放列表与精确条目顺序（保留重复项）；跳过纯音频列表。"
                checked={importPlaylists}
                disabled={selectedUsers.size === 0 || submitting}
                onCheckedChange={checked => {
                  setImportPlaylists(checked)
                  if (!checked) setReplaceExistingPlaylists(false)
                }}
              />
              {importPlaylists && (
                <div className="pl-4">
                  <SwitchRow
                    label="覆盖已导入的播放列表"
                    hint="默认关闭以保护你在 Linlang 中的本地编辑；开启后仅在源列表完整解析成功时才替换成员。"
                    checked={replaceExistingPlaylists}
                    disabled={selectedUsers.size === 0 || submitting}
                    onCheckedChange={setReplaceExistingPlaylists}
                  />
                </div>
              )}
              <SwitchRow
                label="导入 Playback Reporting 播放统计历史"
                hint={
                  preview.PlaybackReportingAvailable
                    ? '检测到源 Emby 可用官方 Playback Reporting 只读接口，可按日期分片幂等导入到 Linlang 播放统计。'
                    : '源 Emby 未检测到可用的 Playback Reporting 接口（可能未安装或权限不足）。'
                }
                checked={preview.PlaybackReportingAvailable && importPlaybackHistory}
                disabled={
                  !preview.PlaybackReportingAvailable || selectedUsers.size === 0 || submitting
                }
                onCheckedChange={setImportPlaybackHistory}
              />

              {preview.PlaybackReportingAvailable && importPlaybackHistory && (
                <div className="mt-3 space-y-3 rounded-xl border border-line bg-subtle/40 p-3.5">
                  <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
                    <div>
                      <label className="block text-xs font-medium text-ink">
                        导入历史范围
                      </label>
                      <select
                        value={playbackHistoryDays}
                        disabled={submitting}
                        onChange={e => setPlaybackHistoryDays(Number(e.target.value))}
                        className="mt-1.5 h-9 w-full rounded-lg border border-line bg-surface px-3 text-xs text-ink focus:border-accent focus:outline-none"
                      >
                        {historyDaysOptions.map(opt => (
                          <option key={opt.days} value={opt.days}>
                            {opt.label}
                          </option>
                        ))}
                      </select>
                    </div>
                    <div>
                      <label className="block text-xs font-medium text-ink">
                        源服务器时区偏移（分钟，如 UTC+8 为 480、UTC-5 为 -300）
                      </label>
                      <Input
                        type="text"
                        inputMode="numeric"
                        value={sourceTzInput}
                        disabled={submitting}
                        onChange={e => setSourceTzInput(e.target.value)}
                        onBlur={() => {
                          const parsed = parseTimezoneOffsetInput(sourceTzInput)
                          if (parsed !== null) setSourceTzInput(String(parsed))
                        }}
                        className="mt-1.5 h-9 text-xs"
                      />
                    </div>
                  </div>
                  {retentionExceedsWarning && (
                    <AlertBanner tone="info" className="mb-0">
                      <div className="flex flex-wrap items-center justify-between gap-2 text-xs">
                        <span className="flex items-center gap-1.5">
                          <AlertTriangle className="h-4 w-4 shrink-0" />
                          当前 Linlang 播放统计保留天数为 {preview.CurrentPlaybackRetentionDays}{' '}
                          天，超出部分会在下次每日清理任务运行时被清除。
                        </span>
                        <Link
                          to="/playback-stats"
                          className="font-medium underline underline-offset-2"
                        >
                          前往「播放统计 → 统计设置」调大保留天数
                        </Link>
                      </div>
                    </AlertBanner>
                  )}
                </div>
              )}
            </div>

            <div className="mt-5 flex flex-wrap items-center justify-end gap-3 border-t border-line pt-4">
              <Button
                variant="primary"
                disabled={
                  submitting ||
                  hasRunningJob ||
                  (selectedLibraries.size === 0 && selectedUsers.size === 0)
                }
                onClick={() => void handleStartMigration()}
              >
                <Download className="h-4 w-4" />
                {submitting ? '正在提交任务...' : '一键开始迁移'}
              </Button>
            </div>
          </SectionCard>
        </div>
      )}

      {/* ── 当前追踪任务实时进度 ───────────────────────────────── */}
      {activeJob && (
        <SectionCard
          title="迁移任务详情"
          icon={
            activeJob.State === 'Completed' && activeJob.Failed === 0 ? (
              <CheckCircle2 className="h-4 w-4 text-emerald-500" />
            ) : (
              <BarChart3 className="h-4 w-4" />
            )
          }
          action={
            <Badge tone={getMigrationJobBadge(activeJob).tone}>
              {getMigrationJobBadge(activeJob).label}
            </Badge>
          }
        >
          <div className="space-y-3">
            <div className="flex flex-wrap items-center justify-between gap-2 text-xs">
              <div className="flex items-center gap-2">
                <Badge tone="neutral">{PHASE_LABELS[activeJob.Phase] || activeJob.Phase}</Badge>
                <span className="font-medium text-ink">{activeJob.Message}</span>
              </div>
              <span className="text-ink-muted tabular-nums">
                {activeJob.Processed} / {activeJob.Total}
              </span>
            </div>
            <div className="h-2 overflow-hidden rounded-full bg-subtle">
              <div
                className={cn(
                  'h-full rounded-full transition-all',
                  activeJob.Error ? 'bg-rose-500' : activeJob.Failed > 0 ? 'bg-amber-500' : 'bg-accent',
                )}
                style={{
                  width: `${
                    activeJob.Total > 0
                      ? Math.min(100, Math.round((activeJob.Processed / activeJob.Total) * 100))
                      : activeJob.State === 'Completed'
                        ? 100
                        : 5
                  }%`,
                }}
              />
            </div>
            {activeJob.CurrentName && (
              <div className="truncate text-xs text-ink-muted">
                当前处理：{activeJob.CurrentName}
                {activeJob.CurrentType ? ` (${activeJob.CurrentType})` : ''}
              </div>
            )}
            <ModuleSummaryGrid summary={activeJob.SummaryJson} />
            {activeJob.Error && <AlertBanner tone="error">{activeJob.Error}</AlertBanner>}
            {activeJob.Libraries && activeJob.Libraries.length > 0 && (
              <div className="flex flex-wrap gap-2 pt-1">
                {activeJob.Libraries.map(lib => (
                  <Badge
                    key={lib.SourceLibraryId}
                    tone={
                      lib.State === 'Completed'
                        ? 'success'
                        : lib.State === 'Failed'
                          ? 'danger'
                          : 'neutral'
                    }
                  >
                    {lib.Name} · {lib.State}
                  </Badge>
                ))}
              </div>
            )}
          </div>
        </SectionCard>
      )}

      {/* ── 历史迁移任务 ──────────────────────────────────────── */}
      <SectionCard title="迁移任务历史" icon={<History className="h-4 w-4" />}>
        {jobs.length === 0 ? (
          <EmptyState
            icon={<ListVideo className="h-6 w-6" />}
            title="暂无迁移任务记录"
          />
        ) : (
          <div className="divide-y divide-line rounded-xl border border-line bg-canvas/40">
            {jobs.map(job => {
              const badge = getMigrationJobBadge(job)
              const finished = job.State === 'Completed' || job.State === 'Failed'
              return (
                <div
                  key={job.Id}
                  className={cn(
                    'flex items-center justify-between gap-3 px-4 py-3 text-xs transition-colors hover:bg-subtle/60',
                    activeJobId === job.Id && 'bg-accent-soft/30',
                  )}
                >
                  <button
                    type="button"
                    onClick={() => setActiveJobId(job.Id)}
                    className="min-w-0 flex-1 text-left"
                  >
                    <div className="flex flex-wrap items-center gap-2">
                      <Badge tone={badge.tone}>{badge.label}</Badge>
                      <span className="truncate font-medium text-ink">
                        {job.Message || job.Scope}
                      </span>
                      <span className="font-mono text-[11px] text-ink-faint">
                        {job.SourceUrl}
                      </span>
                    </div>
                    <div className="mt-1 flex flex-wrap gap-x-3 text-[11px] text-ink-muted tabular-nums">
                      <span>{formatDateTime(job.CreatedAt)}</span>
                      <span>
                        进度 {job.Processed} / {job.Total}
                      </span>
                      <span>成功 {job.Imported}</span>
                      <span>跳过 {job.Skipped}</span>
                      {job.Failed > 0 && <span className="text-rose-500">失败 {job.Failed}</span>}
                    </div>
                  </button>
                  {finished && (
                    <Button
                      variant="ghost"
                      size="sm"
                      title="删除任务记录"
                      onClick={() => void handleDeleteJob(job)}
                    >
                      <Trash2 className="h-3.5 w-3.5 text-ink-faint hover:text-rose-500" />
                    </Button>
                  )}
                </div>
              )
            })}
          </div>
        )}
      </SectionCard>
    </div>
  )
}
