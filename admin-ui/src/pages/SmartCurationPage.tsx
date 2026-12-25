import { useCallback, useEffect, useMemo, useRef, useState, type FormEvent } from 'react'
import { useSearchParams } from 'react-router-dom'
import {
  Check,
  ChevronDown,
  ChevronUp,
  Clock,
  Eye,
  Film,
  Filter,
  Globe,
  ImagePlus,
  Layers,
  LoaderCircle,
  MoreHorizontal,
  Pencil,
  RefreshCw,
  SlidersHorizontal,
  Sparkles,
  Star,
  Trash2,
  Tv,
  WandSparkles,
} from 'lucide-react'
import {
  api,
  type ExternalList,
  type Library,
  type UpsertVirtualLibraryRequest,
  type VirtualHdrFilter,
  type VirtualLibrary,
  type VirtualLibraryPreviewResponse,
  type VirtualLibraryTemplate,
  type VirtualOutputMode,
  type VirtualRandomPickEvery,
  type VirtualResolutionFilter,
  type VirtualWatchedFilter,
} from '../api'
import CoverGeneratorModal, { BatchCoverGeneratorModal } from '../components/CoverGeneratorModal'
import ExternalListModal from '../components/ExternalListModal'
import { useFeedback } from '../components/Feedback'
import SafeImage from '../components/SafeImage'
import { Button } from '../components/ui/button'
import { Dialog, DialogContent, DialogFooter, DialogHeader, DialogTitle } from '../components/ui/dialog'
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from '../components/ui/dropdown-menu'
import { Field, Input } from '../components/ui/input'
import { AlertBanner, Badge, Card, EmptyState, LoadingState, PageHeader } from '../components/ui/primitives'
import { Select } from '../components/ui/select'
import { formatDateTime, formatRelativeTime, itemImageUrl } from '../lib/format'
import { cn } from '../lib/utils'
import {
  deleteCachedView,
  getCachedView,
  invalidateCoverTargetCaches,
  invalidateLibraryRelatedCaches,
  invalidateViewCache,
  setCachedView,
} from '../lib/viewCache'
import {
  externalListOutputModeLabel,
  externalListProviderLabel,
  externalListStatusBadge,
  formatAutoRefreshLabel,
  formatExternalListProgress,
  formatExternalListSource,
} from './externalListLogic'
import {
  applyVirtualOutputModeConstraints,
  buildVirtualLibraryConfig,
  createVirtualLibraryDraft,
  FALLBACK_VIRTUAL_LIBRARY_TEMPLATES,
  formatVirtualLibrarySummary,
  normalizeVirtualCollectionType,
  SMART_COLLECTION_TASTE_DISABLED_HINT,
  SMART_COLLECTION_WATCHED_DISABLED_HINT,
  VIRTUAL_HDR_OPTIONS,
  VIRTUAL_RANDOM_PICK_OPTIONS,
  VIRTUAL_RESOLUTION_OPTIONS,
  VIRTUAL_SORT_BY_OPTIONS,
  VIRTUAL_SORT_ORDER_OPTIONS,
  VIRTUAL_WATCHED_OPTIONS,
  virtualCollectionTypeLabel,
  virtualOutputModeLabel,
  type VirtualCollectionType,
  type VirtualLibraryFormDraft,
} from './virtualLibraryLogic'

const SMART_CURATION_RULES_CACHE_KEY = 'page:smart-curation:rules'
const EXTERNAL_LISTS_CACHE_KEY = 'page:external-lists'
const LIBRARIES_CACHE_KEY = 'page:libraries'

type SmartCurationTab = 'rules' | 'external_lists'

type SmartRuleModalState =
  | { mode: 'create'; initialOutputMode: VirtualOutputMode }
  | { mode: 'edit'; rule: VirtualLibrary }

type ExternalListModalState =
  | { mode: 'create' }
  | { mode: 'edit'; list: ExternalList }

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

function SmartRuleModal({
  rule,
  initialOutputMode = 'virtual_library',
  physicalLibraries,
  onClose,
  onSaved,
}: {
  rule?: VirtualLibrary
  initialOutputMode?: VirtualOutputMode
  physicalLibraries: Library[]
  onClose: () => void
  onSaved: () => void
}) {
  const { toast } = useFeedback()
  const isEditing = Boolean(rule)

  const [draft, setDraft] = useState<VirtualLibraryFormDraft>(() =>
    createVirtualLibraryDraft(
      rule
        ? {
            Name: rule.Name,
            CollectionType: rule.CollectionType,
            OutputMode: rule.OutputMode,
            Config: rule.Config,
          }
        : {
            OutputMode: initialOutputMode,
          },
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

  const isSmartCollection = draft.outputMode === 'collection'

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

  function updateDraft(patch: Partial<VirtualLibraryFormDraft>) {
    setDraft(current => applyVirtualOutputModeConstraints({ ...current, ...patch }))
  }

  function handleSelectOutputMode(nextOutputMode: VirtualOutputMode) {
    if (isEditing) return
    setError('')
    setPreviewError('')
    setPreview(null)
    setDraft(current => applyVirtualOutputModeConstraints(current, nextOutputMode))
  }

  function applyTemplate(template: VirtualLibraryTemplate) {
    if (isSmartCollection && template.Config.Mode === 'taste_recommend') {
      return
    }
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
        OutputMode: draft.outputMode,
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
      setError(isSmartCollection ? '请输入智能合集名称' : '请输入虚拟媒体库名称')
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
      const payload: UpsertVirtualLibraryRequest = {
        Name: trimmedName,
        CollectionType: draft.collectionType,
        OutputMode: draft.outputMode,
        Config: built.config,
      }
      if (rule) {
        await api.updateVirtualLibrary(rule.Id, payload)
        toast.success(isSmartCollection ? '智能合集规则已保存并同步' : '虚拟媒体库规则已保存')
      } else {
        await api.createVirtualLibrary(payload)
        toast.success(isSmartCollection ? '智能合集已创建' : '虚拟媒体库已创建')
      }
      onSaved()
      onClose()
    } catch (err) {
      setError(err instanceof Error ? err.message : rule ? '保存失败' : '创建失败')
    } finally {
      setSaving(false)
    }
  }

  const previewBuilt = buildVirtualLibraryConfig(draft)
  const libraryNameById = Object.fromEntries(physicalLibraries.map(item => [item.Id, item.Name]))
  const liveSummaryCount = previewBuilt.config
    ? formatVirtualLibrarySummary(previewBuilt.config, libraryNameById).length
    : 0

  const watchedOptions = useMemo(
    () =>
      VIRTUAL_WATCHED_OPTIONS.map(option => ({
        ...option,
        disabled: isSmartCollection && option.value !== 'any',
      })),
    [isSmartCollection],
  )

  return (
    <Dialog open onOpenChange={open => { if (!open && !saving) onClose() }}>
      <DialogContent className="w-[min(860px,calc(100vw-32px))] h-[min(780px,90vh)] p-0 flex flex-col overflow-hidden">
        <div className="px-6 pt-5 pb-4 border-b border-line shrink-0">
          <DialogHeader className="mb-0">
            <DialogTitle className="flex items-center gap-2">
              {isSmartCollection ? (
                <Layers className="h-4 w-4 text-accent shrink-0" />
              ) : (
                <Sparkles className="h-4 w-4 text-accent shrink-0" />
              )}
              <span className="truncate">
                {rule
                  ? `编辑${isSmartCollection ? '智能合集' : '虚拟媒体库'} · ${rule.Name}`
                  : isSmartCollection
                    ? '新建智能合集（按条件自动维护 BoxSet）'
                    : '新建条件规则（虚拟媒体库 / 智能合集）'}
              </span>
            </DialogTitle>
          </DialogHeader>
        </div>

        <form onSubmit={handleSubmit} className="flex-1 min-h-0 flex flex-col overflow-hidden">
          <div className="flex-1 min-h-0 overflow-y-auto px-6 py-5 space-y-5">
            {error && <AlertBanner tone="error">{error}</AlertBanner>}

            {/* 输出形式选择 */}
            <div className="rounded-xl border border-line bg-canvas/40 p-4 space-y-3">
              <div className="flex items-center justify-between gap-2">
                <div className="text-[13px] font-semibold text-ink">输出形式</div>
                {isEditing && (
                  <span className="text-xs text-ink-faint">
                    输出形式在创建后固定，如需切换请新建规则
                  </span>
                )}
              </div>

              <div className="grid grid-cols-1 sm:grid-cols-2 gap-2.5">
                <button
                  type="button"
                  disabled={saving || isEditing}
                  onClick={() => handleSelectOutputMode('virtual_library')}
                  className={cn(
                    'flex items-start gap-3 rounded-xl border p-3.5 text-left transition-colors',
                    draft.outputMode === 'virtual_library'
                      ? 'border-accent bg-accent-soft/80 text-ink'
                      : 'border-line bg-surface text-ink-muted hover:border-line-strong hover:text-ink',
                    isEditing && draft.outputMode !== 'virtual_library' && 'opacity-50 cursor-not-allowed',
                  )}
                >
                  <Sparkles
                    className={cn(
                      'mt-0.5 h-4 w-4 shrink-0',
                      draft.outputMode === 'virtual_library' ? 'text-accent' : 'text-ink-faint',
                    )}
                  />
                  <div className="min-w-0">
                    <div className="text-[13px] font-semibold text-ink">虚拟媒体库</div>
                    <div className="mt-0.5 text-xs text-ink-muted leading-snug">
                      作为客户端首页顶层的一级动态媒体库栏目展示（支持每用户独立未看过滤与「猜你喜欢」推荐）
                    </div>
                  </div>
                </button>

                <button
                  type="button"
                  disabled={saving || isEditing}
                  onClick={() => handleSelectOutputMode('collection')}
                  className={cn(
                    'flex items-start gap-3 rounded-xl border p-3.5 text-left transition-colors',
                    draft.outputMode === 'collection'
                      ? 'border-accent bg-accent-soft/80 text-ink'
                      : 'border-line bg-surface text-ink-muted hover:border-line-strong hover:text-ink',
                    isEditing && draft.outputMode !== 'collection' && 'opacity-50 cursor-not-allowed',
                  )}
                >
                  <Layers
                    className={cn(
                      'mt-0.5 h-4 w-4 shrink-0',
                      draft.outputMode === 'collection' ? 'text-accent' : 'text-ink-faint',
                    )}
                  />
                  <div className="min-w-0">
                    <div className="text-[13px] font-semibold text-ink">智能合集（BoxSet）</div>
                    <div className="mt-0.5 text-xs text-ink-muted leading-snug">
                      按筛选条件自动生成并维护全局 BoxSet 合集（出现在「合集」页与电影/剧集库合集中）
                    </div>
                  </div>
                </button>
              </div>
            </div>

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
                    const tasteDisabled = isSmartCollection && template.Config.Mode === 'taste_recommend'
                    return (
                      <button
                        key={template.Id}
                        type="button"
                        disabled={saving || tasteDisabled}
                        title={tasteDisabled ? SMART_COLLECTION_TASTE_DISABLED_HINT : undefined}
                        onClick={() => applyTemplate(template)}
                        className={cn(
                          'rounded-lg border p-3 text-left transition-colors',
                          selected
                            ? 'border-accent bg-accent-soft/80 text-ink'
                            : 'border-line bg-surface hover:border-line-strong hover:bg-subtle/60',
                          tasteDisabled && 'opacity-50 cursor-not-allowed hover:border-line hover:bg-surface',
                        )}
                      >
                        <div className="flex items-center justify-between gap-2">
                          <span className="text-[13px] font-semibold text-ink truncate">{template.Name}</span>
                          {template.Config.Mode === 'taste_recommend' && (
                            <Badge tone={tasteDisabled ? 'neutral' : 'accent'} className="shrink-0">
                              {tasteDisabled ? '仅虚拟库' : '个性'}
                            </Badge>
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
                    placeholder={isSmartCollection ? '例如：4K 杜比视界精选合集' : '例如：两小时内的高分电影'}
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

              <Field
                label="筛选模式"
                hint={isSmartCollection ? SMART_COLLECTION_TASTE_DISABLED_HINT : undefined}
              >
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
                        按类型、评分、年份、画质与时长等条件自动匹配
                      </div>
                    </div>
                  </button>

                  <button
                    type="button"
                    disabled={saving || isSmartCollection}
                    onClick={() => {
                      if (!isSmartCollection) updateDraft({ mode: 'taste_recommend' })
                    }}
                    className={cn(
                      'flex items-start gap-3 rounded-xl border p-3.5 text-left transition-colors',
                      draft.mode === 'taste_recommend'
                        ? 'border-accent bg-accent-soft/80 text-ink'
                        : 'border-line bg-surface text-ink-muted hover:border-line-strong hover:text-ink',
                      isSmartCollection && 'opacity-50 cursor-not-allowed hover:border-line hover:text-ink-muted',
                    )}
                  >
                    <Sparkles className={cn('mt-0.5 h-4 w-4 shrink-0', draft.mode === 'taste_recommend' ? 'text-accent' : 'text-ink-faint')} />
                    <div className="min-w-0">
                      <div className="text-[13px] font-semibold text-ink">猜你喜欢（个性化推荐）</div>
                      <div className="mt-0.5 text-xs text-ink-muted">
                        {isSmartCollection
                          ? SMART_COLLECTION_TASTE_DISABLED_HINT
                          : '根据每位用户近期的观看与收藏记录实时生成千人千面片单'}
                      </div>
                    </div>
                  </button>
                </div>
              </Field>

              <Field
                label="来源物理媒体库"
                hint={
                  draft.sourceLibraryIds.length === 0
                    ? isSmartCollection
                      ? '未限定来源：将从全部物理媒体库中匹配合集成员'
                      : '未限定来源：将从当前用户有权限访问的全部物理媒体库中匹配'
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
                      全部物理媒体库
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
            {draft.mode === 'taste_recommend' && !isSmartCollection && (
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
                {draft.mode === 'taste_recommend' && !isSmartCollection && (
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

                <Field
                  label="观看状态"
                  hint={
                    isSmartCollection
                      ? SMART_COLLECTION_WATCHED_DISABLED_HINT
                      : '按当前用户实时过滤'
                  }
                >
                  <Select
                    aria-label="观看状态"
                    value={isSmartCollection ? 'any' : draft.watchedFilter}
                    onValueChange={value => updateDraft({ watchedFilter: value as VirtualWatchedFilter })}
                    options={watchedOptions}
                    disabled={saving || isSmartCollection}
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
                hint="逗号分隔的媒体 ID；置顶条目优先排在最前"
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
                {saving ? (
                  <LoaderCircle className="h-4 w-4 animate-spin" />
                ) : isSmartCollection ? (
                  <Layers className="h-4 w-4" />
                ) : (
                  <Sparkles className="h-4 w-4" />
                )}
                {saving
                  ? '保存中...'
                  : isEditing
                    ? '保存规则'
                    : isSmartCollection
                      ? '创建智能合集'
                      : '创建虚拟媒体库'}
              </Button>
            </div>
          </DialogFooter>
        </form>
      </DialogContent>
    </Dialog>
  )
}

export default function SmartCurationPage() {
  const { toast, confirm, confirmDelete } = useFeedback()
  const [searchParams, setSearchParams] = useSearchParams()

  const cachedRules = getCachedView<VirtualLibrary[]>(SMART_CURATION_RULES_CACHE_KEY)
  const cachedExternalLists = getCachedView<ExternalList[]>(EXTERNAL_LISTS_CACHE_KEY)
  const cachedLibraries = getCachedView<Library[]>(LIBRARIES_CACHE_KEY)

  const [rules, setRules] = useState<VirtualLibrary[]>(() => cachedRules || [])
  const [externalLists, setExternalLists] = useState<ExternalList[]>(() => cachedExternalLists || [])
  const [libraries, setLibraries] = useState<Library[]>(() => cachedLibraries || [])

  const [loadingRules, setLoadingRules] = useState(true)
  const [hasLoadedRules, setHasLoadedRules] = useState(false)
  const [rulesError, setRulesError] = useState('')

  const [loadingLists, setLoadingLists] = useState(true)
  const [hasLoadedLists, setHasLoadedLists] = useState(false)
  const [listsError, setListsError] = useState('')

  const rulesSeqRef = useRef(0)
  const listsSeqRef = useRef(0)
  const librariesSeqRef = useRef(0)

  const [activeTab, setActiveTab] = useState<SmartCurationTab>(() =>
    searchParams.get('tab') === 'external_lists' ? 'external_lists' : 'rules',
  )

  const [ruleModal, setRuleModal] = useState<SmartRuleModalState | null>(null)
  const [externalListModal, setExternalListModal] = useState<ExternalListModalState | null>(null)
  const [coverModalTarget, setCoverModalTarget] = useState<{ key: string; name?: string } | null>(null)
  const [showBatchCovers, setShowBatchCovers] = useState(false)

  const [syncingRuleIds, setSyncingRuleIds] = useState<Record<string, boolean>>({})
  const [syncingListIds, setSyncingListIds] = useState<Record<string, boolean>>({})

  const coverInputs = useRef<Record<string, HTMLInputElement | null>>({})

  const physicalLibraries = useMemo(() => libraries.filter(lib => !lib.IsVirtual), [libraries])
  const physicalNameById = useMemo(
    () => Object.fromEntries(physicalLibraries.map(lib => [lib.Id, lib.Name])),
    [physicalLibraries],
  )

  const invalidateAllCurationCaches = useCallback(() => {
    invalidateLibraryRelatedCaches()
    invalidateCoverTargetCaches()
    invalidateViewCache([
      'page:collections',
      'page:smart-curation',
      'page:libraries',
      'page:external-lists',
    ])
  }, [])

  const loadPhysicalLibraries = useCallback(async () => {
    const seq = ++librariesSeqRef.current
    try {
      const { Items } = await api.getLibraries()
      if (seq !== librariesSeqRef.current) return
      setLibraries(Items)
      setCachedView(LIBRARIES_CACHE_KEY, Items)
    } catch {
      // Non-fatal: source library names fall back to #ID if libraries query fails.
    }
  }, [])

  const loadRules = useCallback(async () => {
    const seq = ++rulesSeqRef.current
    setLoadingRules(true)
    setRulesError('')
    try {
      const { Items } = await api.getVirtualLibraries()
      if (seq !== rulesSeqRef.current) return
      const localRules = Items.filter(item => item.Config?.Mode !== 'external_list')
      setRules(localRules)
      setCachedView(SMART_CURATION_RULES_CACHE_KEY, localRules)
      setHasLoadedRules(true)
    } catch (err) {
      if (seq === rulesSeqRef.current) {
        setRulesError(err instanceof Error ? err.message : '条件规则加载失败')
      }
    } finally {
      if (seq === rulesSeqRef.current) setLoadingRules(false)
    }
  }, [])

  const loadExternalLists = useCallback(async () => {
    const seq = ++listsSeqRef.current
    setLoadingLists(true)
    setListsError('')
    try {
      const { Items } = await api.getExternalLists()
      if (seq !== listsSeqRef.current) return
      setExternalLists(Items)
      setCachedView(EXTERNAL_LISTS_CACHE_KEY, Items)
      setHasLoadedLists(true)
    } catch (err) {
      if (seq === listsSeqRef.current) {
        setListsError(err instanceof Error ? err.message : '外部榜单加载失败')
      }
    } finally {
      if (seq === listsSeqRef.current) setLoadingLists(false)
    }
  }, [])

  useEffect(() => {
    void loadPhysicalLibraries()
    void loadRules()
    void loadExternalLists()
    return () => {
      rulesSeqRef.current++
      listsSeqRef.current++
      librariesSeqRef.current++
    }
  }, [loadExternalLists, loadPhysicalLibraries, loadRules])

  useEffect(() => {
    const tabParam = searchParams.get('tab')
    const createParam = searchParams.get('create')

    if (tabParam === 'external_lists') {
      setActiveTab('external_lists')
    } else if (tabParam === 'rules') {
      setActiveTab('rules')
    }

    if (createParam === 'collection' || createParam === 'virtual_library') {
      setActiveTab('rules')
      setRuleModal({
        mode: 'create',
        initialOutputMode: createParam === 'collection' ? 'collection' : 'virtual_library',
      })
      const next = new URLSearchParams(searchParams)
      next.delete('create')
      if (next.get('tab') === 'external_lists') {
        next.delete('tab')
      }
      setSearchParams(next, { replace: true })
    }
  }, [searchParams, setSearchParams])

  function handleSwitchTab(nextTab: SmartCurationTab) {
    setActiveTab(nextTab)
    const next = new URLSearchParams(searchParams)
    if (nextTab === 'external_lists') {
      next.set('tab', 'external_lists')
    } else {
      next.delete('tab')
    }
    next.delete('create')
    setSearchParams(next, { replace: true })
  }

  async function handleSyncSmartCollection(item: VirtualLibrary) {
    if (syncingRuleIds[item.Id]) return
    setSyncingRuleIds(current => ({ ...current, [item.Id]: true }))
    try {
      const res = await api.syncSmartCollection(item.Id)
      invalidateAllCurationCaches()
      setRules(current => {
        const next = current.map(entry => (entry.Id === item.Id ? res.Item : entry))
        setCachedView(SMART_CURATION_RULES_CACHE_KEY, next)
        return next
      })
      toast.success(`「${item.Name}」成员已同步（共 ${res.SyncedItems} 项）`)
    } catch (err) {
      toast.error(err instanceof Error ? err.message : '同步智能合集失败')
      void loadRules()
    } finally {
      setSyncingRuleIds(current => {
        const next = { ...current }
        delete next[item.Id]
        return next
      })
    }
  }

  function handleDeleteRule(item: VirtualLibrary) {
    const isCollection = item.OutputMode === 'collection'
    return confirmDelete({
      title: isCollection
        ? `删除智能合集「${item.Name}」`
        : `删除虚拟媒体库「${item.Name}」`,
      description: isCollection
        ? '将删除该智能合集规则及关联的 BoxSet 合集，不会删除任何物理媒体文件。'
        : '仅删除该虚拟媒体库与规则配置，不影响任何物理媒体库与磁盘文件。',
      remove: () => api.deleteVirtualLibrary(item.Id),
      onSuccess: () => {
        invalidateAllCurationCaches()
        deleteCachedView(SMART_CURATION_RULES_CACHE_KEY)
        toast.success(isCollection ? '已删除智能合集' : '已删除虚拟媒体库')
        void loadRules()
        void loadPhysicalLibraries()
      },
    })
  }

  async function handleUploadRuleCover(item: VirtualLibrary, file: File) {
    try {
      await api.uploadItemImage(item.Id, 'Primary', file)
      invalidateAllCurationCaches()
      toast.success('封面已更新')
      void loadRules()
    } catch (err) {
      toast.error(err instanceof Error ? err.message : '上传封面失败')
    }
  }

  async function handleDeleteRuleCover(item: VirtualLibrary) {
    const ok = await confirm({
      title: `删除「${item.Name}」封面`,
      confirmLabel: '删除',
      danger: true,
    })
    if (!ok) return
    try {
      await api.deleteItemImage(item.Id, 'Primary')
      invalidateAllCurationCaches()
      toast.success('封面已删除')
      void loadRules()
    } catch (err) {
      toast.error(err instanceof Error ? err.message : '删除封面失败')
    }
  }

  async function handleSyncExternalList(list: ExternalList) {
    if (syncingListIds[list.Id]) return
    setSyncingListIds(current => ({ ...current, [list.Id]: true }))
    try {
      const res = await api.syncExternalList(list.Id)
      invalidateAllCurationCaches()
      setExternalLists(current => {
        const next = current.map(item => (item.Id === list.Id ? res.List : item))
        setCachedView(EXTERNAL_LISTS_CACHE_KEY, next)
        return next
      })
      if (res.SyncedCollectionItems != null) {
        toast.success(
          `「${list.Name}」同步完成：已入库 ${res.MatchedEntries} / ${res.TotalEntries} 条，合集更新 ${res.SyncedCollectionItems} 条`,
        )
      } else {
        toast.success(`「${list.Name}」同步完成：已入库 ${res.MatchedEntries} / ${res.TotalEntries} 条`)
      }
      void loadPhysicalLibraries()
    } catch (err) {
      toast.error(err instanceof Error ? err.message : '同步外部榜单失败')
      void loadExternalLists()
    } finally {
      setSyncingListIds(current => {
        const next = { ...current }
        delete next[list.Id]
        return next
      })
    }
  }

  function handleDeleteExternalList(list: ExternalList) {
    const targetDesc =
      list.OutputMode === 'collection'
        ? '将同时删除关联的智能合集，不会删除磁盘上的任何媒体文件。'
        : '将同时删除关联的虚拟媒体库，不会删除磁盘上的任何媒体文件。'
    return confirmDelete({
      title: `删除外部榜单「${list.Name}」`,
      description: targetDesc,
      remove: () => api.deleteExternalList(list.Id, true),
      onSuccess: () => {
        invalidateAllCurationCaches()
        deleteCachedView(EXTERNAL_LISTS_CACHE_KEY)
        toast.success('已删除外部榜单')
        void loadExternalLists()
        void loadPhysicalLibraries()
      },
    })
  }

  return (
    <div>
      <PageHeader
        title="智能编排"
        count={activeTab === 'rules' ? rules.length : externalLists.length}
        actions={
          activeTab === 'rules' ? (
            <>
              <Button variant="secondary" onClick={() => void loadRules()} disabled={loadingRules}>
                <RefreshCw className={cn('h-4 w-4', loadingRules && 'animate-spin')} />
                刷新
              </Button>
              <Button variant="secondary" onClick={() => setShowBatchCovers(true)}>
                <WandSparkles className="h-4 w-4" />
                批量生成封面
              </Button>
              <Button
                variant="secondary"
                onClick={() => setRuleModal({ mode: 'create', initialOutputMode: 'collection' })}
              >
                <Layers className="h-4 w-4" />
                新建智能合集
              </Button>
              <Button
                variant="primary"
                onClick={() => setRuleModal({ mode: 'create', initialOutputMode: 'virtual_library' })}
              >
                <Sparkles className="h-4 w-4" />
                新建虚拟库
              </Button>
            </>
          ) : (
            <>
              <Button variant="secondary" onClick={() => void loadExternalLists()} disabled={loadingLists}>
                <RefreshCw className={cn('h-4 w-4', loadingLists && 'animate-spin')} />
                刷新
              </Button>
              <Button variant="secondary" onClick={() => setShowBatchCovers(true)}>
                <WandSparkles className="h-4 w-4" />
                批量生成封面
              </Button>
              <Button variant="primary" onClick={() => setExternalListModal({ mode: 'create' })}>
                <Globe className="h-4 w-4" />
                新建外部榜单
              </Button>
            </>
          )
        }
      />

      <div className="mb-5 inline-flex flex-wrap items-center gap-1 rounded-xl border border-line bg-subtle/60 p-1">
        <button
          type="button"
          onClick={() => handleSwitchTab('rules')}
          className={cn(
            'inline-flex h-8 items-center gap-1.5 rounded-lg px-3 text-[13px] font-medium transition-colors',
            activeTab === 'rules'
              ? 'bg-surface text-ink shadow-2xs font-semibold'
              : 'text-ink-muted hover:text-ink',
          )}
        >
          <Sparkles className="h-3.5 w-3.5" />
          <span>条件规则（虚拟库 / 智能合集） ({rules.length})</span>
        </button>
        <button
          type="button"
          onClick={() => handleSwitchTab('external_lists')}
          className={cn(
            'inline-flex h-8 items-center gap-1.5 rounded-lg px-3 text-[13px] font-medium transition-colors',
            activeTab === 'external_lists'
              ? 'bg-surface text-ink shadow-2xs font-semibold'
              : 'text-ink-muted hover:text-ink',
          )}
        >
          <Globe className="h-3.5 w-3.5" />
          <span>外部榜单（MDBList / TMDB） ({externalLists.length})</span>
        </button>
      </div>

      {activeTab === 'rules' ? (
        <>
          {rulesError && (
            <AlertBanner
              tone="error"
              action={!hasLoadedRules && <Button size="sm" onClick={() => void loadRules()}>重试</Button>}
            >
              {rulesError}
            </AlertBanner>
          )}

          {loadingRules && !hasLoadedRules && !cachedRules ? (
            <LoadingState />
          ) : rules.length === 0 ? (
            <Card>
              <EmptyState
                icon={<Sparkles className="h-5 w-5" />}
                title="暂无条件编排规则"
                action={
                  <div className="flex flex-wrap items-center justify-center gap-2">
                    <Button
                      variant="secondary"
                      onClick={() => setRuleModal({ mode: 'create', initialOutputMode: 'collection' })}
                    >
                      <Layers className="h-4 w-4" />
                      新建智能合集
                    </Button>
                    <Button
                      variant="primary"
                      onClick={() => setRuleModal({ mode: 'create', initialOutputMode: 'virtual_library' })}
                    >
                      <Sparkles className="h-4 w-4" />
                      新建虚拟库
                    </Button>
                  </div>
                }
              />
            </Card>
          ) : (
            <div className="grid grid-cols-1 gap-3">
              {rules.map(item => {
                const isCollection = item.OutputMode === 'collection'
                const isSyncing = Boolean(syncingRuleIds[item.Id])
                const summaryTags = formatVirtualLibrarySummary(item.Config, physicalNameById)
                const coverTargetKey = isCollection ? `collection:${item.Id}` : `library:${item.Id}`

                return (
                  <Card key={`${item.OutputMode}:${item.Id}`} className="p-4">
                    <div className="flex flex-col sm:flex-row sm:items-center justify-between gap-4">
                      <div className="flex items-center gap-4 min-w-0 flex-1">
                        <div
                          className={cn(
                            'relative shrink-0 overflow-hidden rounded-lg border flex items-center justify-center',
                            isCollection ? 'h-16 w-11' : 'h-16 w-28',
                            !item.PrimaryImageTag
                              ? 'border-accent/25 bg-accent-soft/60'
                              : 'border-line bg-subtle',
                          )}
                        >
                          <SafeImage
                            src={
                              item.PrimaryImageTag
                                ? itemImageUrl(item.Id, 'Primary', { tag: item.PrimaryImageTag })
                                : null
                            }
                            alt={item.Name}
                            className="h-full w-full object-cover"
                            fallback={
                              isCollection ? (
                                <Layers className="h-5 w-5 text-accent" />
                              ) : (
                                <Sparkles className="h-5 w-5 text-accent" />
                              )
                            }
                          />
                        </div>

                        <div className="min-w-0 flex-1">
                          <div className="flex items-center gap-2 flex-wrap">
                            <span className="text-[15px] font-semibold text-ink truncate">{item.Name}</span>
                            <Badge tone="accent">
                              {isCollection ? (
                                <Layers className="h-3 w-3" />
                              ) : (
                                <Sparkles className="h-3 w-3" />
                              )}
                              {virtualOutputModeLabel(item.OutputMode)}
                            </Badge>
                            <Badge tone="neutral">{virtualCollectionTypeLabel(item.CollectionType)}</Badge>
                            {typeof item.MatchedCount === 'number' && (
                              <Badge tone="neutral" className="tabular-nums">
                                {isCollection ? `成员 ${item.MatchedCount} 项` : `命中 ${item.MatchedCount} 项`}
                              </Badge>
                            )}
                            {item.LastSyncedAt && (
                              <span
                                className="text-xs text-ink-faint tabular-nums"
                                title={formatDateTime(item.LastSyncedAt)}
                              >
                                上次同步：{formatRelativeTime(item.LastSyncedAt, {
                                  justNow: true,
                                  includeTimeOnFallback: true,
                                })}
                              </span>
                            )}
                          </div>

                          <div className="mt-1.5 flex flex-wrap gap-1.5">
                            {summaryTags.length > 0 ? (
                              summaryTags.map(tag => (
                                <span
                                  key={tag}
                                  className="inline-flex items-center rounded-md border border-line bg-subtle/80 px-2 py-0.5 text-[11.5px] text-ink-muted"
                                >
                                  {tag}
                                </span>
                              ))
                            ) : (
                              <span className="text-xs text-ink-faint">
                                {isCollection
                                  ? '按范围自动聚合全部匹配媒体并维护 BoxSet 合集成员'
                                  : '匹配全部有权限的媒体内容'}
                              </span>
                            )}
                          </div>
                        </div>
                      </div>

                      <div className="flex items-center gap-1.5 flex-wrap sm:justify-end shrink-0">
                        <input
                          ref={el => { coverInputs.current[`${item.OutputMode}:${item.Id}`] = el }}
                          type="file"
                          accept="image/*"
                          hidden
                          onChange={e => {
                            const file = e.target.files?.[0]
                            if (file) void handleUploadRuleCover(item, file)
                            e.currentTarget.value = ''
                          }}
                        />

                        {isCollection && (
                          <Button
                            variant="secondary"
                            size="sm"
                            disabled={isSyncing}
                            onClick={() => void handleSyncSmartCollection(item)}
                          >
                            <RefreshCw className={cn('h-3.5 w-3.5', isSyncing && 'animate-spin')} />
                            {isSyncing ? '同步中...' : '同步成员'}
                          </Button>
                        )}

                        <Button
                          variant="secondary"
                          size="sm"
                          disabled={isSyncing}
                          onClick={() => setRuleModal({ mode: 'edit', rule: item })}
                        >
                          <SlidersHorizontal className="h-3.5 w-3.5" />
                          编辑规则
                        </Button>

                        <Button
                          variant="secondary"
                          size="sm"
                          disabled={isSyncing}
                          onClick={() => setCoverModalTarget({ key: coverTargetKey, name: item.Name })}
                        >
                          <WandSparkles className="h-3.5 w-3.5" />
                          设计封面
                        </Button>

                        <DropdownMenu>
                          <DropdownMenuTrigger asChild>
                            <Button variant="ghost" size="icon-sm" aria-label="更多操作" disabled={isSyncing}>
                              <MoreHorizontal className="h-4 w-4" />
                            </Button>
                          </DropdownMenuTrigger>
                          <DropdownMenuContent align="end">
                            <DropdownMenuItem
                              onSelect={() => coverInputs.current[`${item.OutputMode}:${item.Id}`]?.click()}
                            >
                              <ImagePlus className="h-3.5 w-3.5 text-ink-muted" />
                              上传封面
                            </DropdownMenuItem>
                            {item.PrimaryImageTag && (
                              <DropdownMenuItem onSelect={() => void handleDeleteRuleCover(item)}>
                                <Trash2 className="h-3.5 w-3.5 text-ink-muted" />
                                删除封面
                              </DropdownMenuItem>
                            )}
                            <DropdownMenuSeparator />
                            <DropdownMenuItem danger onSelect={() => void handleDeleteRule(item)}>
                              <Trash2 className="h-3.5 w-3.5" />
                              {isCollection ? '删除智能合集' : '删除虚拟库'}
                            </DropdownMenuItem>
                          </DropdownMenuContent>
                        </DropdownMenu>
                      </div>
                    </div>
                  </Card>
                )
              })}
            </div>
          )}
        </>
      ) : (
        <>
          {listsError && (
            <AlertBanner
              tone="error"
              action={!hasLoadedLists && <Button size="sm" onClick={() => void loadExternalLists()}>重试</Button>}
            >
              {listsError}
            </AlertBanner>
          )}

          {loadingLists && !hasLoadedLists && !cachedExternalLists ? (
            <LoadingState />
          ) : externalLists.length === 0 ? (
            <Card>
              <EmptyState
                icon={<Globe className="h-5 w-5" />}
                title="暂无外部榜单"
                action={
                  <Button variant="primary" onClick={() => setExternalListModal({ mode: 'create' })}>
                    <Globe className="h-4 w-4" />
                    新建外部榜单
                  </Button>
                }
              />
            </Card>
          ) : (
            <div className="grid grid-cols-1 gap-3">
              {externalLists.map(list => {
                const status = externalListStatusBadge(list)
                const isSyncing = Boolean(syncingListIds[list.Id])
                const sourceText = formatExternalListSource(list)
                const scopeNames = list.SourceLibraryIds.map(id => physicalNameById[id] || `#${id}`)
                const coverTargetKey =
                  list.OutputMode === 'collection'
                    ? list.TargetCollectionId
                      ? `collection:${list.TargetCollectionId}`
                      : null
                    : list.TargetLibraryId
                      ? `library:${list.TargetLibraryId}`
                      : null

                return (
                  <Card key={list.Id} className="p-4">
                    <div className="flex flex-col sm:flex-row sm:items-start justify-between gap-4">
                      <div className="flex items-start gap-3.5 min-w-0 flex-1">
                        <div className="flex h-11 w-11 shrink-0 items-center justify-center rounded-xl border border-accent/25 bg-accent-soft/60 text-accent">
                          {list.OutputMode === 'collection' ? (
                            <Layers className="h-5 w-5" />
                          ) : (
                            <Globe className="h-5 w-5" />
                          )}
                        </div>
                        <div className="min-w-0 flex-1">
                          <div className="flex items-center gap-2 flex-wrap">
                            <span className="text-[15px] font-semibold text-ink truncate">{list.Name}</span>
                            <Badge tone="accent">{externalListProviderLabel(list.Provider)}</Badge>
                            <Badge tone="neutral">{externalListOutputModeLabel(list.OutputMode)}</Badge>
                            <Badge tone="neutral">{virtualCollectionTypeLabel(list.CollectionType)}</Badge>
                            {list.ShowMissingItems && <Badge tone="accent">完整榜单</Badge>}
                            <Badge tone={status.tone}>{status.label}</Badge>
                            {!list.Enabled && <Badge tone="neutral">已停用</Badge>}
                          </div>

                          <div className="mt-1.5 flex flex-wrap items-center gap-x-3 gap-y-1 text-xs text-ink-muted tabular-nums">
                            <span className="font-medium text-ink">{formatExternalListProgress(list)}</span>
                            {sourceText && (
                              <span
                                className="font-mono text-ink-muted truncate max-w-[360px]"
                                title={sourceText}
                              >
                                {sourceText}
                              </span>
                            )}
                            <span>{formatAutoRefreshLabel(list.AutoRefreshHours)}</span>
                            {list.LastSyncedAt && (
                              <span title={formatDateTime(list.LastSyncedAt)}>
                                上次同步：{formatRelativeTime(list.LastSyncedAt, {
                                  justNow: true,
                                  includeTimeOnFallback: true,
                                })}
                              </span>
                            )}
                          </div>

                          {(scopeNames.length > 0 || list.MaxItems != null || list.PinnedItemIds.length > 0) && (
                            <div className="mt-2 flex flex-wrap gap-1.5">
                              {scopeNames.length > 0 && (
                                <span className="inline-flex items-center rounded-md border border-line bg-subtle/80 px-2 py-0.5 text-[11.5px] text-ink-muted">
                                  来源：{scopeNames.join('、')}
                                </span>
                              )}
                              {list.MaxItems != null && (
                                <span className="inline-flex items-center rounded-md border border-line bg-subtle/80 px-2 py-0.5 text-[11.5px] text-ink-muted tabular-nums">
                                  上限 {list.MaxItems} 条
                                </span>
                              )}
                              {list.PinnedItemIds.length > 0 && (
                                <span className="inline-flex items-center rounded-md border border-line bg-subtle/80 px-2 py-0.5 text-[11.5px] text-ink-muted tabular-nums">
                                  置顶 {list.PinnedItemIds.length} 条
                                </span>
                              )}
                            </div>
                          )}
                        </div>
                      </div>

                      <div className="flex items-center gap-1.5 flex-wrap sm:justify-end shrink-0">
                        <Button
                          variant="secondary"
                          size="sm"
                          disabled={isSyncing}
                          onClick={() => void handleSyncExternalList(list)}
                        >
                          <RefreshCw className={cn('h-3.5 w-3.5', isSyncing && 'animate-spin')} />
                          {isSyncing ? '同步中...' : '立即同步'}
                        </Button>
                        {coverTargetKey && (
                          <Button
                            variant="secondary"
                            size="sm"
                            disabled={isSyncing}
                            onClick={() => setCoverModalTarget({ key: coverTargetKey, name: list.Name })}
                          >
                            <WandSparkles className="h-3.5 w-3.5" />
                            设计封面
                          </Button>
                        )}
                        <Button
                          variant="secondary"
                          size="sm"
                          disabled={isSyncing}
                          onClick={() => setExternalListModal({ mode: 'edit', list })}
                        >
                          <Pencil className="h-3.5 w-3.5" />
                          编辑
                        </Button>
                        <Button
                          variant="ghost"
                          size="sm"
                          className="text-danger hover:bg-danger-soft hover:text-danger"
                          disabled={isSyncing}
                          onClick={() => void handleDeleteExternalList(list)}
                        >
                          <Trash2 className="h-3.5 w-3.5" />
                          删除
                        </Button>
                      </div>
                    </div>

                    {list.LastError && (
                      <AlertBanner tone="error" className="mt-3 mb-0">
                        {list.LastError}
                      </AlertBanner>
                    )}
                  </Card>
                )
              })}
            </div>
          )}
        </>
      )}

      {ruleModal && (
        <SmartRuleModal
          key={
            ruleModal.mode === 'edit'
              ? `${ruleModal.rule.OutputMode}:${ruleModal.rule.Id}`
              : `create:${ruleModal.initialOutputMode}`
          }
          rule={ruleModal.mode === 'edit' ? ruleModal.rule : undefined}
          initialOutputMode={ruleModal.mode === 'create' ? ruleModal.initialOutputMode : undefined}
          physicalLibraries={physicalLibraries}
          onClose={() => setRuleModal(null)}
          onSaved={() => {
            invalidateAllCurationCaches()
            void loadRules()
            void loadPhysicalLibraries()
          }}
        />
      )}

      {externalListModal && (
        <ExternalListModal
          key={externalListModal.mode === 'edit' ? externalListModal.list.Id : 'create'}
          list={externalListModal.mode === 'edit' ? externalListModal.list : undefined}
          physicalLibraries={physicalLibraries}
          onClose={() => setExternalListModal(null)}
          onSaved={() => {
            invalidateAllCurationCaches()
            void loadExternalLists()
            void loadPhysicalLibraries()
          }}
        />
      )}

      {coverModalTarget && (
        <CoverGeneratorModal
          key={coverModalTarget.key}
          targetKey={coverModalTarget.key}
          targetName={coverModalTarget.name}
          apiAdapter={api.coverGenerator}
          onClose={() => setCoverModalTarget(null)}
          onSaved={() => {
            invalidateAllCurationCaches()
          }}
          onApplied={() => {
            invalidateAllCurationCaches()
            void loadRules()
            void loadExternalLists()
            void loadPhysicalLibraries()
          }}
        />
      )}

      {showBatchCovers && (
        <BatchCoverGeneratorModal
          apiAdapter={api.coverGenerator}
          onClose={() => setShowBatchCovers(false)}
          onSaved={() => {
            invalidateAllCurationCaches()
          }}
          onCompleted={() => {
            invalidateAllCurationCaches()
            void loadRules()
            void loadExternalLists()
            void loadPhysicalLibraries()
          }}
          onCustomizeTarget={targetKey => {
            setShowBatchCovers(false)
            setCoverModalTarget({ key: targetKey })
          }}
        />
      )}
    </div>
  )
}
