import { type FormEvent, useCallback, useEffect, useRef, useState } from 'react'
import {
  Activity,
  ChevronDown,
  ChevronRight,
  Cloud,
  FolderSync,
  HardDrive,
  Plug,
  SlidersHorizontal,
  Zap,
} from 'lucide-react'
import { withTokenDraft } from './cloudDriveLogic'
import {
  api,
  type CloudDriveConfigView,
  type CloudDriveInfo,
  type CloudDriveMonitorStatus,
  type CloudDrivePathMappings,
  type CloudDrivePrefetchStatus,
  type CloudDriveTestResult,
  type UpdateCloudDriveConfigPayload,
} from '../api'
import { useFeedback } from '../components/Feedback'
import { Button, RefreshButton } from '../components/ui/button'
import { Field, Input, NumericInput, Textarea } from '../components/ui/input'
import {
  AlertBanner,
  Badge,
  EmptyState,
  LoadingState,
  PageHeader,
  SectionCard,
  SectionNav,
} from '../components/ui/primitives'
import { SwitchRow } from '../components/ui/switch'
import { formatDateTime } from '../lib/format'
import { getCachedView, invalidateViewCache, setCachedView } from '../lib/viewCache'
import { cn } from '../lib/utils'

type SectionId = 'config' | 'status'

const CACHE_KEY = 'page:clouddrive'

interface CachedSnapshot {
  config: CloudDriveConfigView
  monitor: CloudDriveMonitorStatus
  prefetch: CloudDrivePrefetchStatus
}

const SECTIONS: Array<{ id: SectionId; label: string; icon: typeof Plug }> = [
  { id: 'config', label: '连接与配置', icon: SlidersHorizontal },
  { id: 'status', label: '运行状态', icon: Activity },
]

function StatTile({ label, value, mono }: { label: string; value: string | number; mono?: boolean }) {
  return (
    <div className="rounded-lg border border-line bg-canvas/40 px-3.5 py-2.5">
      <div className="text-[11.5px] text-ink-faint">{label}</div>
      <div className={cn('mt-1 text-[15px] font-semibold text-ink tabular-nums truncate', mono && 'font-mono text-xs')}>
        {value}
      </div>
    </div>
  )
}

function RecentLogPanel({ entries }: { entries: string[] }) {
  const [open, setOpen] = useState(false)
  if (entries.length === 0) return null
  return (
    <div className="mt-4 border-t border-line pt-3">
      <button
        type="button"
        onClick={() => setOpen(v => !v)}
        className="flex items-center gap-1.5 text-xs font-medium text-ink-muted hover:text-ink transition-colors"
      >
        {open ? <ChevronDown className="h-3.5 w-3.5" /> : <ChevronRight className="h-3.5 w-3.5" />}
        <span>最近记录（{entries.length}）</span>
      </button>
      {open && (
        <pre className="mt-2 max-h-48 overflow-auto rounded-lg border border-line bg-canvas/60 p-3 font-mono text-[11.5px] leading-relaxed text-ink-muted">
          {entries.join('\n')}
        </pre>
      )}
    </div>
  )
}

function parseUrlOrigin(raw: string): string | null {
  const trimmed = raw.trim()
  if (!trimmed) return null
  try {
    return new URL(trimmed).origin.toLowerCase()
  } catch {
    return null
  }
}

export default function CloudDrivePage() {
  const { toast } = useFeedback()
  const cached = getCachedView<CachedSnapshot>(CACHE_KEY)

  const [section, setSection] = useState<SectionId>('config')
  const [config, setConfig] = useState<CloudDriveConfigView | null>(() => cached?.config || null)
  const [monitor, setMonitor] = useState<CloudDriveMonitorStatus | null>(() => cached?.monitor || null)
  const [prefetch, setPrefetch] = useState<CloudDrivePrefetchStatus | null>(() => cached?.prefetch || null)
  const [info, setInfo] = useState<CloudDriveInfo | null>(null)
  const [mappings, setMappings] = useState<CloudDrivePathMappings | null>(null)

  const [draft, setDraft] = useState<UpdateCloudDriveConfigPayload>({})
  const [loading, setLoading] = useState(!cached)
  const [statusLoading, setStatusLoading] = useState(false)
  const [saving, setSaving] = useState(false)
  const [testing, setTesting] = useState(false)
  const [testResult, setTestResult] = useState<CloudDriveTestResult | null>(null)
  const [error, setError] = useState('')

  const editVersionRef = useRef(0)
  const saveSeqRef = useRef(0)
  const loadSeqRef = useRef(0)
  const statusSeqRef = useRef(0)
  const testSeqRef = useRef(0)
  const isDirty = Object.keys(draft).length > 0

  const invalidateTest = useCallback(() => {
    testSeqRef.current += 1
    setTesting(false)
    setTestResult(null)
  }, [])

  const loadCore = useCallback(async () => {
    const seq = ++loadSeqRef.current
    const editVersion = editVersionRef.current
    setLoading(true)
    setError('')
    try {
      const [cfg, mon, pf] = await Promise.all([
        api.getCloudDriveConfig(),
        api.getCloudDriveStatus(),
        api.getCloudDrivePrefetchStatus(),
      ])
      if (seq !== loadSeqRef.current || editVersion !== editVersionRef.current) return
      setConfig(cfg)
      setMonitor(mon)
      setPrefetch(pf)
      invalidateTest()
      setCachedView<CachedSnapshot>(CACHE_KEY, { config: cfg, monitor: mon, prefetch: pf })
    } catch (reason) {
      if (seq === loadSeqRef.current) {
        setError(reason instanceof Error ? reason.message : '加载 CloudDrive2 配置失败')
      }
    } finally {
      if (seq === loadSeqRef.current) {
        setLoading(false)
      }
    }
  }, [invalidateTest])

  const loadLiveStatus = useCallback(async (configured?: boolean) => {
    const seq = ++statusSeqRef.current
    const hasUrl = configured ?? Boolean(config?.CloudDriveUrl?.trim())
    setStatusLoading(true)
    try {
      if (!hasUrl) {
        const [mon, pf] = await Promise.all([
          api.getCloudDriveStatus(),
          api.getCloudDrivePrefetchStatus(),
        ])
        if (seq !== statusSeqRef.current) return
        setMonitor(mon)
        setPrefetch(pf)
        setInfo(null)
        setMappings(null)
        return
      }
      const [mon, pf, cdInfo, cdMappings] = await Promise.all([
        api.getCloudDriveStatus(),
        api.getCloudDrivePrefetchStatus(),
        api.getCloudDriveInfo(),
        api.getCloudDrivePathMappings(),
      ])
      if (seq !== statusSeqRef.current) return
      setMonitor(mon)
      setPrefetch(pf)
      setInfo(cdInfo)
      setMappings(cdMappings)
    } catch (reason) {
      if (seq === statusSeqRef.current) {
        toast.error(reason instanceof Error ? reason.message : '刷新运行状态失败')
      }
    } finally {
      if (seq === statusSeqRef.current) {
        setStatusLoading(false)
      }
    }
  }, [config?.CloudDriveUrl, toast])

  useEffect(() => {
    void loadCore()
  }, [loadCore])

  useEffect(() => {
    if (section === 'status') {
      void loadLiveStatus()
    }
  }, [section, loadLiveStatus])

  function editDraft(update: (current: UpdateCloudDriveConfigPayload) => UpdateCloudDriveConfigPayload) {
    editVersionRef.current++
    invalidateTest()
    setDraft(update)
  }

  function patchDraft<K extends keyof UpdateCloudDriveConfigPayload>(
    key: K,
    value: UpdateCloudDriveConfigPayload[K],
  ) {
    editDraft(current => ({ ...current, [key]: value }))
  }

  async function handleSave(event: FormEvent) {
    event.preventDefault()
    if (!config || !isDirty || saving) return
    const seq = ++saveSeqRef.current
    const editVersion = ++editVersionRef.current
    loadSeqRef.current++
    setLoading(false)
    invalidateTest()
    setSaving(true)
    setError('')
    try {
      const saved = await api.updateCloudDriveConfig(draft)
      if (seq !== saveSeqRef.current) return
      setConfig(saved)
      if (editVersion === editVersionRef.current) setDraft({})
      invalidateTest()
      invalidateViewCache([CACHE_KEY])
      toast.success('CloudDrive2 配置已保存并生效')
      void loadLiveStatus(Boolean(saved.CloudDriveUrl?.trim()))
    } catch (reason) {
      if (seq === saveSeqRef.current) toast.error(reason instanceof Error ? reason.message : '保存失败')
    } finally {
      if (seq === saveSeqRef.current) setSaving(false)
    }
  }

  async function handleTest() {
    const seq = ++testSeqRef.current
    setTesting(true)
    setTestResult(null)
    try {
      const result = await api.testCloudDriveConnection(draft)
      if (seq !== testSeqRef.current) return
      setTestResult(result)
    } catch (reason) {
      if (seq === testSeqRef.current) {
        toast.error(reason instanceof Error ? reason.message : '测试连接失败')
      }
    } finally {
      if (seq === testSeqRef.current) {
        setTesting(false)
      }
    }
  }

  if (loading && !config) return <LoadingState />
  if (!config) return <AlertBanner tone="error">{error || 'CloudDrive2 配置不可用'}</AlertBanner>

  const effectiveUrl = draft.CloudDriveUrl ?? config.CloudDriveUrl
  const effectiveUsername = draft.Username ?? config.Username
  const effectiveRefresh = draft.EnableLibraryRefresh ?? config.EnableLibraryRefresh
  const effectivePrefetch = draft.EnablePlaybackPrefetch ?? config.EnablePlaybackPrefetch
  const effectiveHeadMb = draft.PrefetchHeadMegabytes ?? config.PrefetchHeadMegabytes
  const effectiveOverrides = draft.PathPrefixOverrides ?? config.PathPrefixOverrides
  const tokenCleared = draft.ClearApiToken === true
  const passwordCleared = draft.ClearPassword === true
  const originChanged =
    Boolean(config.CloudDriveUrl) &&
    draft.CloudDriveUrl !== undefined &&
    parseUrlOrigin(effectiveUrl) !== parseUrlOrigin(config.CloudDriveUrl)

  const monitorBadge = !monitor?.Enabled
    ? { tone: 'neutral' as const, label: '已关闭' }
    : monitor.Connected
      ? { tone: 'success' as const, label: '已连接' }
      : monitor.Running
        ? { tone: 'warning' as const, label: '重连中' }
        : { tone: 'neutral' as const, label: '未配置' }

  return (
    <div>
      <PageHeader
        title="CloudDrive2"
        actions={
          <RefreshButton
            onClick={() => void (section === 'status' ? loadLiveStatus() : loadCore())}
            spinning={loading || statusLoading}
            disabled={loading || statusLoading || saving}
          />
        }
      />

      {error && <AlertBanner tone="error">{error}</AlertBanner>}

      <div className="grid grid-cols-1 lg:grid-cols-[200px_minmax(0,780px)] gap-6 items-start">
        <SectionNav items={SECTIONS} value={section} onChange={setSection} />

        {section === 'config' ? (
          <form onSubmit={handleSave} className="space-y-4">
            <fieldset disabled={saving} className="space-y-4 min-w-0">
              <SectionCard
                title="连接配置"
                icon={<Plug className="h-4 w-4" />}
                action={
                  <Button
                    type="button"
                    variant="secondary"
                    size="sm"
                    onClick={() => void handleTest()}
                    disabled={testing || !effectiveUrl.trim()}
                  >
                    <Cloud className={cn('h-3.5 w-3.5', testing && 'animate-pulse')} />
                    {testing ? '测试中...' : '测试连接'}
                  </Button>
                }
              >
                <div className="space-y-4">
                  {testResult && (
                    <AlertBanner tone={testResult.Ok ? 'success' : 'error'}>
                      {testResult.Ok
                        ? `连接成功 · 账号 ${testResult.AccountName || '—'} · 发现 ${testResult.MountCount} 个挂载点`
                        : testResult.Error || '连接失败'}
                    </AlertBanner>
                  )}

                  <Field label="服务地址">
                    <Input
                      value={effectiveUrl}
                      onChange={e => patchDraft('CloudDriveUrl', e.target.value)}
                      placeholder="http://127.0.0.1:19798"
                    />
                  </Field>

                  <Field
                    label="API Token"
                    hint="优先使用 API Token；未配置时回退至下方账号密码登录"
                  >
                    <div className="flex items-center gap-2">
                      <Input
                        type="password"
                        autoComplete="off"
                        value={draft.ApiToken ?? ''}
                        onChange={e => {
                          const value = e.target.value
                          editDraft(current => withTokenDraft(current, value))
                        }}
                        placeholder={
                          originChanged
                            ? '切换服务地址后需重新填写 API Token'
                            : config.HasApiToken && !tokenCleared
                              ? '已配置（留空保持不变）'
                              : '输入 CloudDrive2 API Token'
                        }
                      />
                      {config.HasApiToken && !tokenCleared && !originChanged && (
                        <Button
                          type="button"
                          variant="ghost"
                          size="sm"
                          onClick={() => {
                            editDraft(current => {
                              const next = { ...current, ClearApiToken: true }
                              delete next.ApiToken
                              return next
                            })
                          }}
                        >
                          清除
                        </Button>
                      )}
                    </div>
                  </Field>

                  <div className="grid grid-cols-1 sm:grid-cols-2 gap-4">
                    <Field label="账号（可选）">
                      <Input
                        value={effectiveUsername}
                        onChange={e => patchDraft('Username', e.target.value)}
                        placeholder="CloudDrive2 用户名"
                      />
                    </Field>
                    <Field label="密码（可选）">
                      <div className="flex items-center gap-2">
                        <Input
                          type="password"
                          autoComplete="off"
                          value={draft.Password ?? ''}
                          onChange={e => {
                            const value = e.target.value
                            editDraft(current => {
                              const next = { ...current }
                              if (value === '') {
                                delete next.Password
                              } else {
                                next.Password = value
                              }
                              delete next.ClearPassword
                              return next
                            })
                          }}
                          placeholder={
                            originChanged
                              ? '切换服务地址后需重新填写密码'
                              : config.HasPassword && !passwordCleared
                                ? '已配置（留空保持不变）'
                                : '输入密码'
                          }
                        />
                        {config.HasPassword && !passwordCleared && !originChanged && (
                          <Button
                            type="button"
                            variant="ghost"
                            size="sm"
                            onClick={() => {
                              editDraft(current => {
                                const next = { ...current, ClearPassword: true }
                                delete next.Password
                                return next
                              })
                            }}
                          >
                            清除
                          </Button>
                        )}
                      </div>
                    </Field>
                  </div>

                  <Field
                    label="路径前缀覆盖"
                    hint="容器内外挂载路径不一致时填写，每行一条：CD2路径=>服务器路径"
                  >
                    <Textarea
                      value={effectiveOverrides}
                      onChange={e => patchDraft('PathPrefixOverrides', e.target.value)}
                      placeholder="/CloudNAS=>/media"
                      className="font-mono text-xs"
                    />
                  </Field>
                </div>
              </SectionCard>

              <SectionCard title="同步与预取" icon={<Zap className="h-4 w-4" />}>
                <div className="space-y-4">
                  <div className="rounded-xl border border-line bg-canvas/40 px-4 py-1">
                    <SwitchRow
                      label="实时同步媒体库"
                      hint="订阅 CD2 文件变更推送并精准增量刷新，媒体库无需开启本地实时监控"
                      checked={effectiveRefresh}
                      onCheckedChange={value => patchDraft('EnableLibraryRefresh', value)}
                    />
                    <SwitchRow
                      label="播放预取"
                      hint="起播预热文件头尾、90% 进度预热下一集、停播自动释放云端读取"
                      checked={effectivePrefetch}
                      onCheckedChange={value => patchDraft('EnablePlaybackPrefetch', value)}
                    />
                  </div>
                  {effectivePrefetch && (
                    <Field
                      label="起播预热大小（MB）"
                      hint="范围 1–256 MB，默认 32 MB"
                      className="max-w-xs"
                    >
                      <NumericInput
                        min={1}
                        max={256}
                        fallback={32}
                        value={effectiveHeadMb}
                        onValueChange={value => patchDraft('PrefetchHeadMegabytes', value)}
                      />
                    </Field>
                  )}
                </div>
              </SectionCard>
            </fieldset>

            <div className="sticky bottom-0 -mb-6 flex items-center justify-end gap-3 border-t border-line bg-canvas/95 pt-3 pb-6 backdrop-blur-sm">
              {isDirty && (
                <Button variant="ghost" disabled={saving} onClick={() => editDraft(() => ({}))}>
                  放弃更改
                </Button>
              )}
              <Button type="submit" variant="primary" disabled={saving || !isDirty}>
                {saving ? '保存中...' : '保存更改'}
              </Button>
            </div>
          </form>
        ) : (
          <div className="space-y-4">
            <SectionCard
              title="文件变更推送"
              icon={<FolderSync className="h-4 w-4" />}
              action={<Badge tone={monitorBadge.tone}>{monitorBadge.label}</Badge>}
            >
              {config.CloudDriveUrl.trim() && monitor?.LastError && (
                <AlertBanner tone="error">{monitor.LastError}</AlertBanner>
              )}
              <div className="grid grid-cols-2 sm:grid-cols-4 gap-3">
                <StatTile label="CD2 账号" value={info?.AccountName || '—'} />
                <StatTile label="收到变更" value={monitor?.ChangesReceived ?? 0} />
                <StatTile label="上报路径" value={monitor?.PathsReported ?? 0} />
                <StatTile
                  label="最近变更"
                  value={formatDateTime(monitor?.LastChangeUtc, { empty: '—', includeSeconds: true, rawOnInvalid: true })}
                />
              </div>
              <RecentLogPanel entries={monitor?.Recent || []} />
            </SectionCard>

            <SectionCard
              title="播放预取"
              icon={<Zap className="h-4 w-4" />}
              action={
                <Badge tone={prefetch?.Running ? 'success' : 'neutral'}>
                  {prefetch?.Running ? `运行中 · ${prefetch.HeadMegabytes} MB` : '未启用'}
                </Badge>
              }
            >
              {config.CloudDriveUrl.trim() && prefetch?.LastError && (
                <AlertBanner tone="error">{prefetch.LastError}</AlertBanner>
              )}
              <div className="grid grid-cols-2 sm:grid-cols-4 gap-3">
                <StatTile label="起播预热" value={prefetch?.Starts ?? 0} />
                <StatTile label="下集预热" value={prefetch?.NextFileHints ?? 0} />
                <StatTile label="关闭读取" value={prefetch?.ReadersClosed ?? 0} />
                <StatTile
                  label="直连跳过"
                  value={`${prefetch?.DirectSkips ?? 0}${prefetch?.DirectPaths ? ` (${prefetch.DirectPaths})` : ''}`}
                />
              </div>
              <RecentLogPanel entries={prefetch?.Recent || []} />
            </SectionCard>

            <SectionCard
              title="挂载点映射"
              icon={<HardDrive className="h-4 w-4" />}
              action={
                config.CloudDriveUrl.trim() && mappings && !mappings.Error ? (
                  <Badge>{mappings.Mappings.length} 个挂载</Badge>
                ) : undefined
              }
            >
              {config.CloudDriveUrl.trim() && mappings?.Error && (
                <AlertBanner tone="error">{mappings.Error}</AlertBanner>
              )}
              {!mappings || mappings.Mappings.length === 0 ? (
                <EmptyState
                  compact
                  icon={<HardDrive className="h-5 w-5" />}
                  title={config.CloudDriveUrl.trim() ? '未获取到挂载点' : '尚未配置 CloudDrive2 服务地址'}
                />
              ) : (
                <div className="rounded-xl border border-line bg-canvas/40 divide-y divide-line">
                  {mappings.Mappings.map((m, idx) => (
                    <div
                      key={`${m.ServerPrefix}-${m.CloudPath}-${idx}`}
                      className="flex flex-wrap items-center justify-between gap-2 px-4 py-3 text-[13px]"
                    >
                      <div className="min-w-0 space-y-0.5">
                        <div className="font-mono text-xs text-ink break-all">{m.ServerPrefix}</div>
                        <div className="font-mono text-[11.5px] text-ink-faint break-all">
                          CD2: {m.CloudPath}
                        </div>
                      </div>
                      <div className="flex items-center gap-1.5 shrink-0">
                        <Badge tone={m.IsMounted ? 'success' : 'neutral'}>
                          {m.IsMounted ? '已挂载' : '未挂载'}
                        </Badge>
                        {m.ReadOnly && <Badge tone="warning">只读</Badge>}
                      </div>
                    </div>
                  ))}
                </div>
              )}
            </SectionCard>
          </div>
        )}
      </div>
    </div>
  )
}
