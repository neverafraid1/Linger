import { useEffect, useRef, useState, type FormEvent } from 'react'
import {
  Check,
  ChevronDown,
  ChevronUp,
  Clock,
  Eye,
  Film,
  Filter,
  Layers,
  LoaderCircle,
  Sparkles,
  Star,
  Tv,
  WandSparkles,
} from 'lucide-react'
import {
  api,
  type Library,
  type VirtualHdrFilter,
  type VirtualLibraryPreviewResponse,
  type VirtualLibraryTemplate,
  type VirtualRandomPickEvery,
  type VirtualResolutionFilter,
  type VirtualWatchedFilter,
} from '../api'
import { itemImageUrl } from '../lib/format'
import { cn } from '../lib/utils'
import {
  buildVirtualLibraryConfig,
  createVirtualLibraryDraft,
  FALLBACK_VIRTUAL_LIBRARY_TEMPLATES,
  formatVirtualLibrarySummary,
  normalizeVirtualCollectionType,
  VIRTUAL_HDR_OPTIONS,
  VIRTUAL_RANDOM_PICK_OPTIONS,
  VIRTUAL_RESOLUTION_OPTIONS,
  VIRTUAL_SORT_BY_OPTIONS,
  VIRTUAL_SORT_ORDER_OPTIONS,
  VIRTUAL_WATCHED_OPTIONS,
  type VirtualCollectionType,
  type VirtualLibraryFormDraft,
} from '../pages/virtualLibraryLogic'
import { useFeedback } from './Feedback'
import SafeImage from './SafeImage'
import { Button } from './ui/button'
import { Dialog, DialogContent, DialogFooter, DialogHeader, DialogTitle } from './ui/dialog'
import { Field, Input } from './ui/input'
import { AlertBanner, Badge } from './ui/primitives'
import { Select } from './ui/select'

interface VirtualLibraryModalProps {
  library?: Library
  physicalLibraries: Library[]
  onClose: () => void
  onSaved: () => void
}

const COLLECTION_OPTIONS: Array<{
  value: VirtualCollectionType
  label: string
  icon: typeof Film
}> = [
  { value: 'movies', label: '电影', icon: Film },
  { value: 'tvshows', label: '电视剧', icon: Tv },
  { value: 'mixed', label: '电影与剧集', icon: Layers },
]

function previewItemTypeLabel(type: string): string {
  switch (type) {
    case 'Movie':
      return '电影'
    case 'Series':
      return '剧集'
    default:
      return type
  }
}

export default function VirtualLibraryModal({
  library,
  physicalLibraries,
  onClose,
  onSaved,
}: VirtualLibraryModalProps) {
  const { toast } = useFeedback()
  const isEditing = Boolean(library)

  const [draft, setDraft] = useState<VirtualLibraryFormDraft>(() =>
    createVirtualLibraryDraft(
      library
        ? {
            Name: library.Name,
            CollectionType: library.CollectionType,
            Config: library.VirtualLibraryConfig,
          }
        : undefined,
    ),
  )
  const [templates, setTemplates] = useState<VirtualLibraryTemplate[]>(FALLBACK_VIRTUAL_LIBRARY_TEMPLATES)
  const [showTemplates, setShowTemplates] = useState(!isEditing)
  const [activeTemplateId, setActiveTemplateId] = useState<string | null>(null)
  const appliedTemplateNameRef = useRef<string | null>(null)

  const [saving, setSaving] = useState(false)
  const [error, setError] = useState('')

  const [previewing, setPreviewing] = useState(false)
  const [previewError, setPreviewError] = useState('')
  const [preview, setPreview] = useState<VirtualLibraryPreviewResponse | null>(null)
  const previewSeqRef = useRef(0)

  useEffect(() => {
    let active = true
    api.getVirtualLibraryTemplates()
      .then(result => {
        if (active && result.Items?.length) {
          setTemplates(result.Items)
        }
      })
      .catch(() => {
        // Keep local fallback templates when template endpoint is unavailable.
      })
    return () => {
      active = false
    }
  }, [])

  useEffect(() => {
    if (!library || library.VirtualLibraryConfig) return
    let active = true
    api.getVirtualLibraries()
      .then(result => {
        if (!active) return
        const matched = result.Items?.find(item => item.Id === library.Id)
        if (!matched) return
        setDraft(
          createVirtualLibraryDraft({
            Name: matched.Name,
            CollectionType: matched.CollectionType,
            Config: matched.Config,
          }),
        )
      })
      .catch(() => {
        // Keep default draft if hydration fails.
      })
    return () => {
      active = false
    }
  }, [library])

  function updateDraft(patch: Partial<VirtualLibraryFormDraft>) {
    setDraft(current => ({ ...current, ...patch }))
  }

  function applyTemplate(template: VirtualLibraryTemplate) {
    const trimmedCurrentName = draft.name.trim()
    const shouldReplaceName =
      !trimmedCurrentName ||
      (appliedTemplateNameRef.current !== null && trimmedCurrentName === appliedTemplateNameRef.current)
    const nextName = shouldReplaceName ? template.Name : draft.name
    if (shouldReplaceName) {
      appliedTemplateNameRef.current = template.Name
    }
    setActiveTemplateId(template.Id)
    setError('')
    setPreviewError('')
    setPreview(null)
    setDraft(
      createVirtualLibraryDraft({
        Name: nextName,
        CollectionType: normalizeVirtualCollectionType(template.CollectionType),
        Config: template.Config,
      }),
    )
  }

  function toggleSourceLibrary(libraryId: string) {
    setDraft(current => {
      const exists = current.sourceLibraryIds.includes(libraryId)
      return {
        ...current,
        sourceLibraryIds: exists
          ? current.sourceLibraryIds.filter(id => id !== libraryId)
          : [...current.sourceLibraryIds, libraryId],
      }
    })
  }

  async function handlePreview() {
    const built = buildVirtualLibraryConfig(draft)
    if (!built.config) {
      setPreviewError(built.error || '请检查筛选条件格式')
      return
    }
    const seq = ++previewSeqRef.current
    setPreviewing(true)
    setPreviewError('')
    try {
      const result = await api.previewVirtualLibrary({
        CollectionType: draft.collectionType,
        Config: built.config,
        Limit: 12,
      })
      if (seq === previewSeqRef.current) {
        setPreview(result)
      }
    } catch (err) {
      if (seq === previewSeqRef.current) {
        setPreviewError(err instanceof Error ? err.message : '预览失败')
      }
    } finally {
      if (seq === previewSeqRef.current) {
        setPreviewing(false)
      }
    }
  }

  async function handleSubmit(event: FormEvent) {
    event.preventDefault()
    const trimmedName = draft.name.trim()
    if (!trimmedName) {
      setError('请输入虚拟媒体库名称')
      return
    }
    const built = buildVirtualLibraryConfig(draft)
    if (!built.config) {
      setError(built.error || '请检查规则配置')
      return
    }
    setSaving(true)
    setError('')
    try {
      const payload = {
        Name: trimmedName,
        CollectionType: draft.collectionType,
        Config: built.config,
      }
      if (library) {
        await api.updateVirtualLibrary(library.Id, payload)
        toast.success('虚拟媒体库规则已保存')
      } else {
        await api.createVirtualLibrary(payload)
        toast.success('虚拟媒体库已创建')
      }
      onSaved()
      onClose()
    } catch (err) {
      setError(err instanceof Error ? err.message : library ? '保存失败' : '创建失败')
    } finally {
      setSaving(false)
    }
  }

  const previewBuilt = buildVirtualLibraryConfig(draft)
  const libraryNameById = Object.fromEntries(physicalLibraries.map(item => [item.Id, item.Name]))
  const liveSummaryCount = previewBuilt.config
    ? formatVirtualLibrarySummary(previewBuilt.config, libraryNameById).length
    : 0

  return (
    <Dialog open onOpenChange={open => { if (!open && !saving) onClose() }}>
      <DialogContent className="w-[min(860px,calc(100vw-32px))] h-[min(760px,90vh)] p-0 flex flex-col overflow-hidden">
        <div className="px-6 pt-5 pb-4 border-b border-line shrink-0">
          <DialogHeader className="mb-0">
            <DialogTitle className="flex items-center gap-2">
              <Sparkles className="h-4 w-4 text-accent shrink-0" />
              <span className="truncate">
                {library ? `编辑虚拟媒体库 · ${library.Name}` : '新建虚拟媒体库'}
              </span>
            </DialogTitle>
          </DialogHeader>
        </div>

        <form onSubmit={handleSubmit} className="flex-1 min-h-0 flex flex-col overflow-hidden">
          <div className="flex-1 min-h-0 overflow-y-auto px-6 py-5 space-y-5">
            {error && <AlertBanner tone="error">{error}</AlertBanner>}

            {/* 一键预设模板 */}
            <div className="rounded-xl border border-line bg-canvas/40 p-4 space-y-3">
              <div className="flex items-center justify-between gap-2">
                <div className="flex items-center gap-2 text-[13px] font-semibold text-ink">
                  <WandSparkles className="h-4 w-4 text-accent" />
                  <span>套用预设模板</span>
                  <span className="text-xs font-normal text-ink-faint">点击一键填充规则，可继续微调</span>
                </div>
                {isEditing && (
                  <Button
                    variant="ghost"
                    size="sm"
                    onClick={() => setShowTemplates(open => !open)}
                  >
                    {showTemplates ? '收起' : '展开'}
                    {showTemplates ? <ChevronUp className="h-3.5 w-3.5" /> : <ChevronDown className="h-3.5 w-3.5" />}
                  </Button>
                )}
              </div>

              {showTemplates && (
                <div className="grid grid-cols-1 sm:grid-cols-2 lg:grid-cols-3 gap-2">
                  {templates.map(template => {
                    const selected = activeTemplateId === template.Id
                    return (
                      <button
                        key={template.Id}
                        type="button"
                        disabled={saving}
                        onClick={() => applyTemplate(template)}
                        className={cn(
                          'rounded-lg border p-3 text-left transition-colors',
                          selected
                            ? 'border-accent bg-accent-soft/80 text-ink'
                            : 'border-line bg-surface hover:border-line-strong hover:bg-subtle/60',
                        )}
                      >
                        <div className="flex items-center justify-between gap-2">
                          <span className="text-[13px] font-semibold text-ink truncate">{template.Name}</span>
                          {template.Config.Mode === 'taste_recommend' && (
                            <Badge tone="accent" className="shrink-0">个性</Badge>
                          )}
                        </div>
                        <p className="mt-1 text-[11.5px] leading-snug text-ink-muted line-clamp-2">
                          {template.Description}
                        </p>
                      </button>
                    )
                  })}
                </div>
              )}
            </div>

            {/* 基础信息与筛选模式 */}
            <div className="rounded-xl border border-line bg-canvas/40 p-4 space-y-4">
              <div className="text-[13px] font-semibold text-ink">基础设置</div>

              <div className="grid grid-cols-1 md:grid-cols-2 gap-4">
                <Field label="名称">
                  <Input
                    value={draft.name}
                    onChange={e => updateDraft({ name: e.target.value })}
                    placeholder="例如：两小时内的高分电影"
                    disabled={saving}
                    autoFocus={!isEditing}
                    required
                  />
                </Field>

                <Field label="内容类型">
                  <div className="grid grid-cols-3 gap-2">
                    {COLLECTION_OPTIONS.map(option => {
                      const Icon = option.icon
                      const active = draft.collectionType === option.value
                      return (
                        <button
                          key={option.value}
                          type="button"
                          disabled={saving}
                          onClick={() => updateDraft({ collectionType: option.value })}
                          className={cn(
                            'flex h-9 items-center justify-center gap-1.5 rounded-lg border px-2 text-xs font-medium transition-colors',
                            active
                              ? 'border-accent bg-accent-soft text-accent font-semibold'
                              : 'border-line bg-surface text-ink-muted hover:border-line-strong hover:text-ink',
                          )}
                        >
                          <Icon className="h-3.5 w-3.5 shrink-0" />
                          <span className="truncate">{option.label}</span>
                        </button>
                      )
                    })}
                  </div>
                </Field>
              </div>

              <Field label="筛选模式">
                <div className="grid grid-cols-1 sm:grid-cols-2 gap-2.5">
                  <button
                    type="button"
                    disabled={saving}
                    onClick={() => updateDraft({ mode: 'rules' })}
                    className={cn(
                      'flex items-start gap-3 rounded-xl border p-3.5 text-left transition-colors',
                      draft.mode === 'rules'
                        ? 'border-accent bg-accent-soft/80 text-ink'
                        : 'border-line bg-surface text-ink-muted hover:border-line-strong hover:text-ink',
                    )}
                  >
                    <Filter className={cn('mt-0.5 h-4 w-4 shrink-0', draft.mode === 'rules' ? 'text-accent' : 'text-ink-faint')} />
                    <div className="min-w-0">
                      <div className="text-[13px] font-semibold text-ink">规则筛选</div>
                      <div className="mt-0.5 text-xs text-ink-muted">
                        按类型、评分、年份、画质与时长等条件实时动态匹配
                      </div>
                    </div>
                  </button>

                  <button
                    type="button"
                    disabled={saving}
                    onClick={() => updateDraft({ mode: 'taste_recommend' })}
                    className={cn(
                      'flex items-start gap-3 rounded-xl border p-3.5 text-left transition-colors',
                      draft.mode === 'taste_recommend'
                        ? 'border-accent bg-accent-soft/80 text-ink'
                        : 'border-line bg-surface text-ink-muted hover:border-line-strong hover:text-ink',
                    )}
                  >
                    <Sparkles className={cn('mt-0.5 h-4 w-4 shrink-0', draft.mode === 'taste_recommend' ? 'text-accent' : 'text-ink-faint')} />
                    <div className="min-w-0">
                      <div className="text-[13px] font-semibold text-ink">猜你喜欢（个性化推荐）</div>
                      <div className="mt-0.5 text-xs text-ink-muted">
                        根据每位用户近期的观看与收藏记录实时生成千人千面片单
                      </div>
                    </div>
                  </button>
                </div>
              </Field>

              <Field
                label="来源物理媒体库"
                hint={
                  draft.sourceLibraryIds.length === 0
                    ? '未限定来源：将从当前用户有权限访问的全部物理媒体库中匹配'
                    : `已限定 ${draft.sourceLibraryIds.length} 个物理媒体库作为候选范围`
                }
              >
                {physicalLibraries.length === 0 ? (
                  <div className="text-xs text-ink-faint">暂无物理媒体库</div>
                ) : (
                  <div className="flex flex-wrap gap-2">
                    <button
                      type="button"
                      disabled={saving}
                      onClick={() => updateDraft({ sourceLibraryIds: [] })}
                      className={cn(
                        'inline-flex h-8 items-center gap-1.5 rounded-full border px-3 text-xs font-medium transition-colors',
                        draft.sourceLibraryIds.length === 0
                          ? 'border-accent bg-accent-soft text-accent font-semibold'
                          : 'border-line bg-surface text-ink-muted hover:border-line-strong hover:text-ink',
                      )}
                    >
                      {draft.sourceLibraryIds.length === 0 && <Check className="h-3 w-3" />}
                      全部有权限的物理媒体库
                    </button>
                    {physicalLibraries.map(item => {
                      const selected = draft.sourceLibraryIds.includes(item.Id)
                      return (
                        <button
                          key={item.Id}
                          type="button"
                          disabled={saving}
                          onClick={() => toggleSourceLibrary(item.Id)}
                          className={cn(
                            'inline-flex h-8 items-center gap-1.5 rounded-full border px-3 text-xs font-medium transition-colors',
                            selected
                              ? 'border-accent bg-accent-soft text-accent font-semibold'
                              : 'border-line bg-surface text-ink-muted hover:border-line-strong hover:text-ink',
                          )}
                        >
                          {selected && <Check className="h-3 w-3" />}
                          <span>{item.Name}</span>
                        </button>
                      )
                    })}
                  </div>
                )}
              </Field>
            </div>

            {/* 猜你喜欢偏好设置 */}
            {draft.mode === 'taste_recommend' && (
              <div className="rounded-xl border border-accent/25 bg-accent-soft/35 p-4 space-y-3">
                <div className="flex items-center gap-2 text-[13px] font-semibold text-ink">
                  <Sparkles className="h-4 w-4 text-accent" />
                  <span>个性化推荐偏好</span>
                </div>
                <Field
                  label="偏好参考窗口（天）"
                  hint="实时统计当前登录用户近 N 天内的观看与收藏偏好（类型、制作方、标签等）；对尚无观看历史的新用户自动回退为高分精选。"
                >
                  <Input
                    type="number"
                    min={1}
                    max={365}
                    value={draft.tasteSeedDays}
                    onChange={e => updateDraft({ tasteSeedDays: e.target.value })}
                    disabled={saving}
                    className="max-w-44"
                  />
                </Field>
              </div>
            )}

            {/* 规则筛选条件 */}
            <div className="rounded-xl border border-line bg-canvas/40 p-4 space-y-4">
              <div className="flex items-baseline justify-between gap-2">
                <div className="text-[13px] font-semibold text-ink">筛选条件</div>
                {draft.mode === 'taste_recommend' && (
                  <span className="text-xs text-ink-faint">可选：用于进一步约束推荐候选范围</span>
                )}
              </div>

              <div className="grid grid-cols-1 sm:grid-cols-2 gap-3.5">
                <Field label="类型包含">
                  <Input
                    value={draft.genresText}
                    onChange={e => updateDraft({ genresText: e.target.value })}
                    placeholder="逗号分隔，如 科幻, 悬疑"
                    disabled={saving}
                  />
                </Field>
                <Field label="排除类型">
                  <Input
                    value={draft.excludeGenresText}
                    onChange={e => updateDraft({ excludeGenresText: e.target.value })}
                    placeholder="逗号分隔，如 恐怖, 惊悚"
                    disabled={saving}
                  />
                </Field>
                <Field label="标签包含">
                  <Input
                    value={draft.tagsText}
                    onChange={e => updateDraft({ tagsText: e.target.value })}
                    placeholder="逗号分隔，如 IMAX, 高分"
                    disabled={saving}
                  />
                </Field>
                <Field label="排除标签">
                  <Input
                    value={draft.excludeTagsText}
                    onChange={e => updateDraft({ excludeTagsText: e.target.value })}
                    placeholder="逗号分隔，如 归档"
                    disabled={saving}
                  />
                </Field>
                <Field label="制片国家 / 地区">
                  <Input
                    value={draft.productionLocationsText}
                    onChange={e => updateDraft({ productionLocationsText: e.target.value })}
                    placeholder="逗号分隔，如 中国, 日本, 美国"
                    disabled={saving}
                  />
                </Field>
                <Field label="出品方 / 工作室">
                  <Input
                    value={draft.studiosText}
                    onChange={e => updateDraft({ studiosText: e.target.value })}
                    placeholder="逗号分隔，如 A24, HBO"
                    disabled={saving}
                  />
                </Field>
              </div>

              <Field label="演职员 / 导演">
                <Input
                  value={draft.peopleText}
                  onChange={e => updateDraft({ peopleText: e.target.value })}
                  placeholder="逗号分隔，如 Christopher Nolan, 宫崎骏（命中任意演职员即匹配）"
                  disabled={saving}
                />
              </Field>

              <div className="grid grid-cols-1 md:grid-cols-3 gap-3.5">
                <Field label="年份范围">
                  <div className="flex items-center gap-2">
                    <Input
                      type="number"
                      min={1870}
                      max={2150}
                      value={draft.minYear}
                      onChange={e => updateDraft({ minYear: e.target.value })}
                      placeholder="起始年"
                      disabled={saving}
                    />
                    <span className="text-xs text-ink-faint shrink-0">~</span>
                    <Input
                      type="number"
                      min={1870}
                      max={2150}
                      value={draft.maxYear}
                      onChange={e => updateDraft({ maxYear: e.target.value })}
                      placeholder="结束年"
                      disabled={saving}
                    />
                  </div>
                </Field>

                <Field label="评分范围（0–10）">
                  <div className="flex items-center gap-2">
                    <Input
                      type="number"
                      min={0}
                      max={10}
                      step="0.1"
                      value={draft.minCommunityRating}
                      onChange={e => updateDraft({ minCommunityRating: e.target.value })}
                      placeholder="最低"
                      disabled={saving}
                    />
                    <span className="text-xs text-ink-faint shrink-0">~</span>
                    <Input
                      type="number"
                      min={0}
                      max={10}
                      step="0.1"
                      value={draft.maxCommunityRating}
                      onChange={e => updateDraft({ maxCommunityRating: e.target.value })}
                      placeholder="最高"
                      disabled={saving}
                    />
                  </div>
                </Field>

                <Field label="时长范围（分钟）">
                  <div className="flex items-center gap-2">
                    <Input
                      type="number"
                      min={1}
                      max={1440}
                      value={draft.minRuntimeMinutes}
                      onChange={e => updateDraft({ minRuntimeMinutes: e.target.value })}
                      placeholder="如 75"
                      disabled={saving}
                    />
                    <span className="text-xs text-ink-faint shrink-0">~</span>
                    <Input
                      type="number"
                      min={1}
                      max={1440}
                      value={draft.maxRuntimeMinutes}
                      onChange={e => updateDraft({ maxRuntimeMinutes: e.target.value })}
                      placeholder="如 120"
                      disabled={saving}
                    />
                  </div>
                </Field>
              </div>

              <div className="grid grid-cols-1 sm:grid-cols-2 lg:grid-cols-4 gap-3.5">
                <Field label="画质规格">
                  <Select
                    aria-label="画质规格"
                    value={draft.resolution}
                    onValueChange={value => updateDraft({ resolution: value as VirtualResolutionFilter })}
                    options={VIRTUAL_RESOLUTION_OPTIONS}
                    disabled={saving}
                  />
                </Field>

                <Field label="动态范围 (HDR)">
                  <Select
                    aria-label="动态范围"
                    value={draft.hdrMode}
                    onValueChange={value => updateDraft({ hdrMode: value as VirtualHdrFilter })}
                    options={VIRTUAL_HDR_OPTIONS}
                    disabled={saving}
                  />
                </Field>

                <Field label="入库时间（近 N 天）">
                  <Input
                    type="number"
                    min={1}
                    value={draft.addedWithinDays}
                    onChange={e => updateDraft({ addedWithinDays: e.target.value })}
                    placeholder="留空不限"
                    disabled={saving}
                  />
                </Field>

                <Field label="观看状态" hint="按当前用户实时过滤">
                  <Select
                    aria-label="观看状态"
                    value={draft.watchedFilter}
                    onValueChange={value => updateDraft({ watchedFilter: value as VirtualWatchedFilter })}
                    options={VIRTUAL_WATCHED_OPTIONS}
                    disabled={saving}
                  />
                </Field>
              </div>
            </div>

            {/* 排序、抽样与置顶 */}
            <div className="rounded-xl border border-line bg-canvas/40 p-4 space-y-4">
              <div className="text-[13px] font-semibold text-ink">排序、随机抽样与置顶</div>

              <div className="grid grid-cols-1 sm:grid-cols-2 lg:grid-cols-4 gap-3.5">
                <Field label="默认排序">
                  <Select
                    aria-label="默认排序"
                    value={draft.defaultSortBy}
                    onValueChange={value => updateDraft({ defaultSortBy: value })}
                    options={VIRTUAL_SORT_BY_OPTIONS}
                    disabled={saving}
                  />
                </Field>

                <Field label="排序方向">
                  <Select
                    aria-label="排序方向"
                    value={draft.defaultSortOrder}
                    onValueChange={value => updateDraft({ defaultSortOrder: value })}
                    options={VIRTUAL_SORT_ORDER_OPTIONS}
                    disabled={saving}
                  />
                </Field>

                <Field label="定期随机抽样">
                  <Select
                    aria-label="定期随机抽样"
                    value={draft.randomPickEvery}
                    onValueChange={value => updateDraft({ randomPickEvery: value as VirtualRandomPickEvery })}
                    options={VIRTUAL_RANDOM_PICK_OPTIONS}
                    disabled={saving}
                  />
                </Field>

                <Field label="数量上限">
                  <Input
                    type="number"
                    min={1}
                    max={500}
                    value={draft.maxItems}
                    onChange={e => updateDraft({ maxItems: e.target.value })}
                    placeholder="留空不限，最大 500"
                    disabled={saving}
                  />
                </Field>
              </div>

              <Field
                label="置顶条目 ID"
                hint="逗号分隔的媒体 ID；置顶条目优先排在最前，仍受各用户的权限与分级约束"
              >
                <Input
                  value={draft.pinnedItemIdsText}
                  onChange={e => updateDraft({ pinnedItemIdsText: e.target.value })}
                  placeholder="例如：1024, 2048"
                  className="font-mono text-xs"
                  disabled={saving}
                />
              </Field>
            </div>

            {/* 实时预览面板 */}
            <div className="rounded-xl border border-line bg-canvas/40 p-4 space-y-3">
              <div className="flex flex-wrap items-center justify-between gap-2">
                <div>
                  <div className="text-[13px] font-semibold text-ink">命中结果预览</div>
                  <div className="text-xs text-ink-faint">
                    按当前规则以管理员视角抽样预览前 12 条结果
                  </div>
                </div>
                <Button
                  variant="secondary"
                  size="sm"
                  disabled={previewing || saving}
                  onClick={() => void handlePreview()}
                >
                  {previewing ? (
                    <LoaderCircle className="h-3.5 w-3.5 animate-spin" />
                  ) : (
                    <Eye className="h-3.5 w-3.5" />
                  )}
                  {previewing ? '预览中...' : '预览命中结果'}
                </Button>
              </div>

              {previewError && <AlertBanner tone="error" className="mb-0">{previewError}</AlertBanner>}

              {preview && (
                <div className="space-y-3">
                  <div className="text-xs text-ink-muted tabular-nums">
                    共命中 <span className="font-semibold text-ink">{preview.TotalRecordCount}</span> 条（当前展示前{' '}
                    <span className="font-semibold text-ink">{preview.Items.length}</span> 条）
                  </div>

                  {preview.Items.length === 0 ? (
                    <div className="rounded-lg border border-line bg-surface px-4 py-6 text-center text-xs text-ink-faint">
                      当前规则暂无命中内容，可尝试放宽筛选条件后再预览
                    </div>
                  ) : (
                    <div className="grid grid-cols-2 sm:grid-cols-3 md:grid-cols-4 gap-3">
                      {preview.Items.map(item => (
                        <div
                          key={item.Id}
                          className="overflow-hidden rounded-lg border border-line bg-surface flex flex-col"
                        >
                          <div className="relative aspect-[2/3] w-full bg-subtle flex items-center justify-center overflow-hidden">
                            <SafeImage
                              src={
                                item.PrimaryImageTag
                                  ? itemImageUrl(item.Id, 'Primary', {
                                      tag: item.PrimaryImageTag,
                                      maxWidth: 260,
                                      quality: 85,
                                    })
                                  : null
                              }
                              alt={item.Name}
                              className="h-full w-full object-cover"
                              fallback={
                                item.Type === 'Series' ? (
                                  <Tv className="h-6 w-6 text-ink-faint" />
                                ) : (
                                  <Film className="h-6 w-6 text-ink-faint" />
                                )
                              }
                            />
                            {item.CommunityRating != null && (
                              <span className="absolute right-1.5 top-1.5 inline-flex items-center gap-0.5 rounded-md bg-slate-950/75 px-1.5 py-0.5 text-[11px] font-semibold text-amber-300 tabular-nums">
                                <Star className="h-2.5 w-2.5 fill-amber-300" />
                                {item.CommunityRating.toFixed(1)}
                              </span>
                            )}
                          </div>
                          <div className="p-2 space-y-0.5">
                            <div className="truncate text-xs font-medium text-ink" title={item.Name}>
                              {item.Name}
                            </div>
                            <div className="flex items-center gap-1.5 text-[11px] text-ink-muted tabular-nums flex-wrap">
                              <span>{previewItemTypeLabel(item.Type)}</span>
                              {item.ProductionYear != null && <span>· {item.ProductionYear}</span>}
                              {item.RunTimeMinutes != null && item.RunTimeMinutes > 0 && (
                                <span className="inline-flex items-center gap-0.5">
                                  · <Clock className="h-2.5 w-2.5" />
                                  {item.RunTimeMinutes}分
                                </span>
                              )}
                            </div>
                          </div>
                        </div>
                      ))}
                    </div>
                  )}
                </div>
              )}
            </div>
          </div>

          <DialogFooter className="mt-0 justify-between border-t border-line bg-surface px-6 py-3.5 shrink-0">
            <span className="text-xs text-ink-muted tabular-nums">
              {liveSummaryCount > 0 ? `已启用 ${liveSummaryCount} 项规则条件` : '未设置附加筛选条件'}
            </span>
            <div className="flex items-center gap-2">
              <Button variant="ghost" disabled={saving} onClick={onClose}>取消</Button>
              <Button type="submit" variant="primary" disabled={saving}>
                {saving ? <LoaderCircle className="h-4 w-4 animate-spin" /> : <Sparkles className="h-4 w-4" />}
                {saving ? '保存中...' : isEditing ? '保存规则' : '创建虚拟库'}
              </Button>
            </div>
          </DialogFooter>
        </form>
      </DialogContent>
    </Dialog>
  )
}
