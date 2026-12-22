import { type FormEvent, useCallback, useEffect, useRef, useState } from 'react'
import {
  Clapperboard,
  Cpu,
  FileVideo,
  Film,
  Gauge,
  RefreshCw,
  Search,
  Sparkles,
  Tv,
} from 'lucide-react'
import {
  api,
  type EnhancementGlobalConfig,
  type EnhancementsPayload,
  type LibraryEnhancementEntry,
  type MediaInfoPersistMode,
} from '../api'
import { useFeedback } from '../components/Feedback'
import { Button } from '../components/ui/button'
import { Field, Input } from '../components/ui/input'
import { AlertBanner, Badge, EmptyState, LoadingState, PageHeader, SectionCard } from '../components/ui/primitives'
import { Select } from '../components/ui/select'
import { Switch, SwitchRow } from '../components/ui/switch'
import { getCachedView, invalidateViewCache, setCachedView } from '../lib/viewCache'
import { cn } from '../lib/utils'

type SectionId = 'concurrency' | 'mediainfo' | 'search' | 'metadata' | 'markers' | 'thumbnails'

const ENHANCEMENTS_CACHE_KEY = 'page:enhancements'

const SECTIONS: Array<{ id: SectionId; label: string; icon: typeof Gauge }> = [
  { id: 'concurrency', label: '并发与限流', icon: Gauge },
  { id: 'mediainfo', label: '媒体信息提取', icon: FileVideo },
  { id: 'search', label: '搜索与排序', icon: Search },
  { id: 'metadata', label: '自动刮削', icon: Sparkles },
  { id: 'markers', label: '片头片尾', icon: Clapperboard },
  { id: 'thumbnails', label: '视频缩略图', icon: Cpu },
]

function collectionLabel(type: string) {
  if (type === 'tvshows') return '剧集'
  if (type === 'movies') return '电影'
  return type || '媒体'
}

function LibraryToggleList({
  libraries,
  checked,
  onToggle,
  onToggleAll,
}: {
  libraries: LibraryEnhancementEntry[]
  checked: (lib: LibraryEnhancementEntry) => boolean
  onToggle: (id: string, value: boolean) => void
  onToggleAll: (value: boolean) => void
}) {
  if (libraries.length === 0) {
    return <EmptyState compact icon={<Film className="h-5 w-5" />} title="暂无可用媒体库" />
  }
  const enabledCount = libraries.filter(checked).length
  const allEnabled = enabledCount === libraries.length

  return (
    <div className="space-y-3">
      <div className="flex items-center justify-between text-xs text-ink-muted">
        <span className="tabular-nums">已启用 {enabledCount} / {libraries.length}</span>
        <Button variant="ghost" size="sm" onClick={() => onToggleAll(!allEnabled)}>
          {allEnabled ? '全部关闭' : '全部开启'}
        </Button>
      </div>
      <div className="rounded-xl border border-line bg-canvas/40 divide-y divide-line">
        {libraries.map(lib => {
          const isChecked = checked(lib)
          return (
            <div key={lib.Id} className="flex items-center justify-between gap-3 px-4 py-3">
              <div className="flex items-center gap-2.5 min-w-0">
                {lib.CollectionType === 'tvshows' ? (
                  <Tv className="h-4 w-4 shrink-0 text-ink-faint" />
                ) : (
                  <Film className="h-4 w-4 shrink-0 text-ink-faint" />
                )}
                <span className="truncate text-[13.5px] font-medium text-ink">{lib.Name}</span>
                <Badge>{collectionLabel(lib.CollectionType)}</Badge>
              </div>
              <Switch
                checked={isChecked}
                onCheckedChange={value => onToggle(lib.Id, value)}
                aria-label={lib.Name}
              />
            </div>
          )
        })}
      </div>
    </div>
  )
}

export default function EnhancementsPage() {
  const { toast } = useFeedback()
  const cached = getCachedView<EnhancementsPayload>(ENHANCEMENTS_CACHE_KEY)
  const [section, setSection] = useState<SectionId>('concurrency')
  const [globalCfg, setGlobalCfg] = useState<EnhancementGlobalConfig | null>(() => cached?.Global || null)
  const [libraries, setLibraries] = useState<LibraryEnhancementEntry[]>(() => cached?.Libraries || [])
  const [loading, setLoading] = useState(!cached)
  const [saving, setSaving] = useState(false)
  const [dirtyGlobal, setDirtyGlobal] = useState(false)
  const [dirtyLibraryPatches, setDirtyLibraryPatches] = useState<
    Record<string, Partial<LibraryEnhancementEntry>>
  >({})
  const [rebuildingIndex, setRebuildingIndex] = useState(false)
  const [triggeringCatchUp, setTriggeringCatchUp] = useState(false)
  const [error, setError] = useState('')
  const loadSeqRef = useRef(0)
  const saveSeqRef = useRef(0)
  const editVersionRef = useRef(0)
  const isDirtyRef = useRef(false)
  const isDirty = dirtyGlobal || Object.keys(dirtyLibraryPatches).length > 0
  isDirtyRef.current = isDirty

  const load = useCallback(async (force = false) => {
    const seq = ++loadSeqRef.current
    const editVersionAtStart = editVersionRef.current
    setLoading(true)
    setError('')
    try {
      const payload = await api.getEnhancements()
      // Ignore superseded loads, edits/saves started while GET was in flight,
      // or an initial background refresh after the user already edited fields.
      if (seq !== loadSeqRef.current) return
      if (editVersionRef.current !== editVersionAtStart) return
      if (!force && isDirtyRef.current) return
      setGlobalCfg(payload.Global)
      setLibraries(payload.Libraries)
      setDirtyGlobal(false)
      setDirtyLibraryPatches({})
      setCachedView(ENHANCEMENTS_CACHE_KEY, payload)
    } catch (reason) {
      if (seq === loadSeqRef.current) {
        setError(reason instanceof Error ? reason.message : '读取增强配置失败')
      }
    } finally {
      if (seq === loadSeqRef.current) {
        setLoading(false)
      }
    }
  }, [])

  useEffect(() => { void load(false) }, [load])

  function updateGlobal<K extends keyof EnhancementGlobalConfig>(key: K, value: EnhancementGlobalConfig[K]) {
    editVersionRef.current += 1
    setDirtyGlobal(true)
    setGlobalCfg(current => (current ? { ...current, [key]: value } : current))
  }

  function updateLibrary(id: string, patch: Partial<LibraryEnhancementEntry>) {
    editVersionRef.current += 1
    setDirtyLibraryPatches(current => ({
      ...current,
      [id]: { ...current[id], ...patch },
    }))
    setLibraries(current => current.map(lib => (lib.Id === id ? { ...lib, ...patch } : lib)))
  }

  function updateAllLibraries(patch: Partial<LibraryEnhancementEntry>) {
    editVersionRef.current += 1
    setDirtyLibraryPatches(existing => {
      const next = { ...existing }
      for (const lib of libraries) {
        next[lib.Id] = { ...next[lib.Id], ...patch }
      }
      return next
    })
    setLibraries(current => current.map(lib => ({ ...lib, ...patch })))
  }

  async function handleSave(event: FormEvent) {
    event.preventDefault()
    if (!globalCfg || !isDirty) return
    setSaving(true)
    setError('')
    const saveSeq = ++saveSeqRef.current
    const editVersionAtSave = ++editVersionRef.current
    try {
      const payload: {
        Global?: EnhancementGlobalConfig
        Libraries?: Array<Partial<LibraryEnhancementEntry> & { Id: string }>
      } = {}
      if (dirtyGlobal) {
        payload.Global = globalCfg
      }
      const patchEntries = Object.entries(dirtyLibraryPatches)
      if (patchEntries.length > 0) {
        payload.Libraries = patchEntries.map(([Id, patch]) => ({ Id, ...patch }))
      }
      const saved = await api.updateEnhancements(payload)
      if (saveSeq === saveSeqRef.current && editVersionRef.current === editVersionAtSave) {
        setGlobalCfg(saved.Global)
        setLibraries(saved.Libraries)
        setDirtyGlobal(false)
        setDirtyLibraryPatches({})
        setCachedView(ENHANCEMENTS_CACHE_KEY, saved)
      }
      invalidateViewCache(['page:libraries', 'page:media:', 'page:home'])
      toast.success('媒体增强配置已保存')
    } catch (reason) {
      toast.error(reason instanceof Error ? reason.message : '保存失败')
    } finally {
      setSaving(false)
    }
  }

  async function handleRebuildSearchIndex() {
    setRebuildingIndex(true)
    try {
      const res = await api.rebuildSearchIndex()
      if (res.Started) {
        toast.info('已在后台启动搜索与拼音索引重建，完成后自动生效')
      } else {
        toast.info('搜索索引重建正在后台运行中')
      }
    } catch (reason) {
      toast.error(reason instanceof Error ? reason.message : '重建索引失败')
    } finally {
      setRebuildingIndex(false)
    }
  }

  async function handleTriggerCatchUp() {
    setTriggeringCatchUp(true)
    try {
      const res = await api.triggerCatchUpRefresh()
      if (res.Started) {
        toast.info('已启动追更元数据刷新，可在「计划任务」查看进度')
      } else {
        toast.info('追更刷新任务正在运行中')
      }
    } catch (reason) {
      toast.error(reason instanceof Error ? reason.message : '启动追更刷新失败')
    } finally {
      setTriggeringCatchUp(false)
    }
  }

  if (loading && !globalCfg) return <LoadingState />
  if (!globalCfg) return <AlertBanner tone="error">{error || '媒体增强不可用'}</AlertBanner>

  const tvLibraries = libraries.filter(lib => lib.CollectionType === 'tvshows')

  return (
    <div>
      <PageHeader
        title="媒体增强"
        actions={
          <Button variant="secondary" size="sm" onClick={() => void load(true)} disabled={loading || saving}>
            <RefreshCw className={cn('h-3.5 w-3.5', loading && 'animate-spin')} />
            刷新
          </Button>
        }
      />

      {error && <AlertBanner tone="error">{error}</AlertBanner>}

      <div className="grid grid-cols-1 lg:grid-cols-[200px_minmax(0,780px)] gap-6 items-start">
        <nav className="flex lg:flex-col gap-1 overflow-x-auto pb-2 lg:pb-0 lg:sticky lg:top-0 border-b lg:border-b-0 border-line">
          {SECTIONS.map(item => {
            const Icon = item.icon
            const active = section === item.id
            return (
              <button
                key={item.id}
                type="button"
                onClick={() => setSection(item.id)}
                className={cn(
                  'flex h-9 shrink-0 items-center gap-2.5 rounded-lg px-3 text-[13.5px] font-medium transition-colors',
                  active
                    ? 'bg-accent-soft text-accent font-semibold'
                    : 'text-ink-muted hover:bg-subtle hover:text-ink',
                )}
              >
                <Icon className="h-4 w-4 shrink-0" />
                <span>{item.label}</span>
              </button>
            )
          })}
        </nav>

        <form onSubmit={handleSave} className="space-y-4">
          <fieldset disabled={saving} className="space-y-4 min-w-0">
          {section === 'concurrency' && (
            <SectionCard title="全局后台并发预算" icon={<Gauge className="h-4 w-4" />}>
              <div className="grid grid-cols-1 sm:grid-cols-3 gap-4">
                <Field label="媒体探测并发数" hint="全局共享，范围 1–16">
                  <Input
                    type="number"
                    min={1}
                    max={16}
                    value={globalCfg.MediaInfoConcurrency}
                    onChange={e =>
                      updateGlobal('MediaInfoConcurrency', Math.min(16, Math.max(1, Number(e.target.value) || 1)))
                    }
                  />
                </Field>
                <Field label="元数据刮削并发数" hint="全局共享，范围 1–16">
                  <Input
                    type="number"
                    min={1}
                    max={16}
                    value={globalCfg.MetadataScrapeConcurrency}
                    onChange={e =>
                      updateGlobal('MetadataScrapeConcurrency', Math.min(16, Math.max(1, Number(e.target.value) || 1)))
                    }
                  />
                </Field>
                <Field label="片头 / 缩略图并发数" hint="FFmpeg 后台分析，范围 1–4">
                  <Input
                    type="number"
                    min={1}
                    max={4}
                    value={globalCfg.MarkerDetectionConcurrency}
                    onChange={e =>
                      updateGlobal('MarkerDetectionConcurrency', Math.min(4, Math.max(1, Number(e.target.value) || 1)))
                    }
                  />
                </Field>
              </div>
            </SectionCard>
          )}

          {section === 'mediainfo' && (
            <>
              <SectionCard title="探测与持久化策略" icon={<FileVideo className="h-4 w-4" />}>
                <div className="space-y-4">
                  <div className="rounded-xl border border-line bg-canvas/40 px-4 py-1">
                    <SwitchRow
                      label="入库时探测远程 STRM"
                      hint="默认关闭；关闭时仅在播放起播时按需探测"
                      checked={globalCfg.ExtractRemoteStrmMediaInfo}
                      onCheckedChange={value => updateGlobal('ExtractRemoteStrmMediaInfo', value)}
                    />
                    <SwitchRow
                      label="优先读取 -mediainfo.json 缓存"
                      hint="命中旁路或数据目录镜像时免重复探测，本地文件体积变化后自动失效"
                      checked={globalCfg.PreferStrmMediainfoSidecar}
                      onCheckedChange={value => updateGlobal('PreferStrmMediainfoSidecar', value)}
                    />
                  </div>
                  <div className="grid grid-cols-1 sm:grid-cols-2 gap-4">
                    <Field
                      label="持久化媒体信息（-mediainfo.json）"
                      hint="探测成功后自动保存为神医助手兼容格式，重建库时免重扫"
                    >
                      <Select
                        value={globalCfg.PersistMediaInfoMode || 'off'}
                        onValueChange={value =>
                          updateGlobal('PersistMediaInfoMode', value as MediaInfoPersistMode)
                        }
                        options={[
                          { value: 'off', label: '关闭' },
                          { value: 'central', label: '数据目录镜像（适配只读挂载）' },
                          { value: 'alongside', label: '媒体文件旁（兼容神医助手 / Symedia）' },
                        ]}
                      />
                    </Field>
                    {globalCfg.ExtractRemoteStrmMediaInfo && (
                      <Field label="远程 STRM 探测间隔（毫秒）" hint="两次远端请求之间的最小间隔，防止网盘触发风控">
                        <Input
                          type="number"
                          min={0}
                          max={60000}
                          step={100}
                          value={globalCfg.RemoteStrmProbeIntervalMs}
                          onChange={e =>
                            updateGlobal(
                              'RemoteStrmProbeIntervalMs',
                              Math.min(60000, Math.max(0, Number(e.target.value) || 0)),
                            )
                          }
                        />
                      </Field>
                    )}
                  </div>
                </div>
              </SectionCard>

              <SectionCard title="入库自动提取媒体信息">
                <LibraryToggleList
                  libraries={libraries}
                  checked={lib => lib.ExtractMediaInfo}
                  onToggle={(id, value) => updateLibrary(id, { ExtractMediaInfo: value })}
                  onToggleAll={value => updateAllLibraries({ ExtractMediaInfo: value })}
                />
              </SectionCard>
            </>
          )}

          {section === 'search' && (
            <SectionCard
              title="中文搜索与拼音排序"
              icon={<Search className="h-4 w-4" />}
              action={
                <Button
                  type="button"
                  variant="secondary"
                  size="sm"
                  onClick={() => void handleRebuildSearchIndex()}
                  disabled={rebuildingIndex}
                >
                  <RefreshCw className={cn('h-3.5 w-3.5', rebuildingIndex && 'animate-spin')} />
                  {rebuildingIndex ? '重建中...' : '重建索引'}
                </Button>
              }
            >
              <div className="rounded-xl border border-line bg-canvas/40 px-4 py-1">
                <SwitchRow
                  label="中文拼音与简繁混搜"
                  hint="支持拼音首字母、全拼（含多音字）及简繁互搜，覆盖影片、剧集、合集与演职员"
                  checked={globalCfg.EnableChineseSearch ?? true}
                  onCheckedChange={value => updateGlobal('EnableChineseSearch', value)}
                />
                <SwitchRow
                  label="拼音首字母排序与 A–Z 索引"
                  hint="中文片名按拼音排序，客户端侧边 A–Z 字母索引条可直接定位中文标题"
                  checked={globalCfg.EnablePinyinSort ?? true}
                  onCheckedChange={value => updateGlobal('EnablePinyinSort', value)}
                />
              </div>
            </SectionCard>
          )}

          {section === 'metadata' && (
            <>
              <SectionCard
                title="追更元数据刷新"
                icon={<Sparkles className="h-4 w-4" />}
                action={
                  <Button
                    type="button"
                    variant="secondary"
                    size="sm"
                    onClick={() => void handleTriggerCatchUp()}
                    disabled={triggeringCatchUp}
                  >
                    <RefreshCw className={cn('h-3.5 w-3.5', triggeringCatchUp && 'animate-spin')} />
                    {triggeringCatchUp ? '启动中...' : '立即刷新'}
                  </Button>
                }
              >
                <div className="space-y-4">
                  <div className="rounded-xl border border-line bg-canvas/40 px-4 py-1">
                    <SwitchRow
                      label="启用定时追更刷新"
                      hint="每 12 小时增量补全近期入库或播出单集的缺失标题、简介与封面，也可在计划任务中自定义时间"
                      checked={globalCfg.EnableEpisodeCatchUp ?? false}
                      onCheckedChange={value => updateGlobal('EnableEpisodeCatchUp', value)}
                    />
                    <SwitchRow
                      label="补全非中文单集标题"
                      hint="媒体库首选中文但当前单集标题不含中文字符时尝试补刷中文译名"
                      checked={globalCfg.EpisodeCatchUpRefreshNonChineseTitles ?? true}
                      onCheckedChange={value =>
                        updateGlobal('EpisodeCatchUpRefreshNonChineseTitles', value)
                      }
                    />
                  </div>
                  <Field
                    label="回溯天数"
                    hint="仅检查最近 N 天内入库或播出的未锁定单集（1–90 天）"
                    className="max-w-xs"
                  >
                    <Input
                      type="number"
                      min={1}
                      max={90}
                      value={globalCfg.EpisodeCatchUpLookbackDays ?? 14}
                      onChange={e =>
                        updateGlobal(
                          'EpisodeCatchUpLookbackDays',
                          Math.min(90, Math.max(1, Number(e.target.value) || 14)),
                        )
                      }
                    />
                  </Field>
                </div>
              </SectionCard>

              <SectionCard title="入库自动刮削元数据与图片">
                <LibraryToggleList
                  libraries={libraries}
                  checked={lib => lib.RefreshMetadata}
                  onToggle={(id, value) => updateLibrary(id, { RefreshMetadata: value })}
                  onToggleAll={value => updateAllLibraries({ RefreshMetadata: value })}
                />
              </SectionCard>
            </>
          )}

          {section === 'markers' && (
            <SectionCard title="片头片尾探测（剧集库）" icon={<Clapperboard className="h-4 w-4" />}>
              {tvLibraries.length === 0 ? (
                <EmptyState compact icon={<Tv className="h-5 w-5" />} title="暂无电视剧媒体库" />
              ) : (
                <div className="rounded-xl border border-line bg-canvas/40 divide-y divide-line">
                  {tvLibraries.map(lib => {
                    const mode = !lib.MarkerDetection
                      ? 'never'
                      : lib.MarkerDetectionOnScan
                        ? 'scanandtask'
                        : 'task'
                    return (
                      <div key={lib.Id} className="flex flex-wrap items-center justify-between gap-3 px-4 py-3">
                        <div className="flex items-center gap-2.5 min-w-0">
                          <Tv className="h-4 w-4 shrink-0 text-ink-faint" />
                          <span className="truncate text-[13.5px] font-medium text-ink">{lib.Name}</span>
                        </div>
                        <div className="w-44 shrink-0">
                          <Select
                            value={mode}
                            onValueChange={value =>
                              updateLibrary(lib.Id, {
                                MarkerDetection: value !== 'never',
                                MarkerDetectionOnScan: value === 'scanandtask',
                              })
                            }
                            options={[
                              { value: 'never', label: '关闭' },
                              { value: 'task', label: '仅计划任务' },
                              { value: 'scanandtask', label: '计划任务及入库时' },
                            ]}
                          />
                        </div>
                      </div>
                    )
                  })}
                </div>
              )}
            </SectionCard>
          )}

          {section === 'thumbnails' && (
            <SectionCard title="视频预览缩略图" icon={<Cpu className="h-4 w-4" />}>
              {libraries.length === 0 ? (
                <EmptyState compact icon={<Film className="h-5 w-5" />} title="暂无可用媒体库" />
              ) : (
                <div className="rounded-xl border border-line bg-canvas/40 divide-y divide-line">
                  {libraries.map(lib => {
                    const mode = !lib.ChapterImageExtraction
                      ? 'never'
                      : lib.ChapterImageExtractionOnScan
                        ? 'scanandtask'
                        : 'task'
                    return (
                      <div key={lib.Id} className="flex flex-wrap items-center justify-between gap-3 px-4 py-3">
                        <div className="flex items-center gap-2.5 min-w-0">
                          {lib.CollectionType === 'tvshows' ? (
                            <Tv className="h-4 w-4 shrink-0 text-ink-faint" />
                          ) : (
                            <Film className="h-4 w-4 shrink-0 text-ink-faint" />
                          )}
                          <span className="truncate text-[13.5px] font-medium text-ink">{lib.Name}</span>
                        </div>
                        <div className="flex items-center gap-2 shrink-0">
                          <div className="w-40">
                            <Select
                              value={mode}
                              onValueChange={value =>
                                updateLibrary(lib.Id, {
                                  ChapterImageExtraction: value !== 'never',
                                  ChapterImageExtractionOnScan: value === 'scanandtask',
                                })
                              }
                              options={[
                                { value: 'never', label: '关闭' },
                                { value: 'task', label: '仅计划任务' },
                                { value: 'scanandtask', label: '计划任务及入库时' },
                              ]}
                            />
                          </div>
                          {mode !== 'never' && (
                            <div className="w-28">
                              <Select
                                value={String(lib.ThumbnailIntervalSeconds === 10 ? 10 : -1)}
                                onValueChange={value =>
                                  updateLibrary(lib.Id, { ThumbnailIntervalSeconds: Number(value) })
                                }
                                options={[
                                  { value: '10', label: '每 10 秒' },
                                  { value: '-1', label: '章节标记' },
                                ]}
                              />
                            </div>
                          )}
                        </div>
                      </div>
                    )
                  })}
                </div>
              )}
            </SectionCard>
          )}

          </fieldset>

          <div className="sticky bottom-0 -mb-6 flex items-center justify-end gap-3 border-t border-line bg-canvas/95 pt-3 pb-6 backdrop-blur-sm">
            {isDirty && <span className="text-xs text-ink-muted">有未保存的更改</span>}
            <Button type="submit" variant="primary" disabled={saving || !isDirty}>
              {saving ? '保存中...' : '保存更改'}
            </Button>
          </div>
        </form>
      </div>
    </div>
  )
}
