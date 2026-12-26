import { useEffect, useMemo, useRef, useState, type FormEvent } from 'react'
import {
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
  type UpsertVirtualLibraryRequest,
  type VirtualHdrFilter,
  type VirtualLibrary,
  type VirtualLibraryPreviewResponse,
  type VirtualLibraryTemplate,
  type VirtualOutputMode,
  type VirtualRandomPickEvery,
  type VirtualResolutionFilter,
  type VirtualWatchedFilter,
} from '../../api'
import { useFeedback } from '../../components/Feedback'
import SafeImage from '../../components/SafeImage'
import { Button } from '../../components/ui/button'
import { Dialog, DialogContent, DialogFooter, DialogHeader, DialogTitle } from '../../components/ui/dialog'
import { Field, Input, Textarea } from '../../components/ui/input'
import { AlertBanner, Badge } from '../../components/ui/primitives'
import { Select } from '../../components/ui/select'
import { itemImageUrl } from '../../lib/format'
import { cn } from '../../lib/utils'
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
  type VirtualLibraryFormDraft,
} from '../virtualLibraryLogic'
import type { ExternalListAdoptTarget } from '../externalListLogic'
import { CollectionTypeChoice, SourceLibraryPicker } from './CurationFields'
import RuleFilters from './RuleFilters'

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

export default function SmartRuleModal({
  rule,
  adoptTarget,
  initialOutputMode = 'virtual_library',
  physicalLibraries,
  onClose,
  onSaved,
}: {
  rule?: VirtualLibrary
  adoptTarget?: ExternalListAdoptTarget
  initialOutputMode?: VirtualOutputMode
  physicalLibraries: Library[]
  onClose: () => void
  onSaved: () => void
}) {
  const { toast } = useFeedback()
  const isEditing = Boolean(rule)
  const isAdopting = !isEditing && Boolean(adoptTarget)
  const outputModeLocked = isEditing || isAdopting

  const [draft, setDraft] = useState<VirtualLibraryFormDraft>(() =>
    createVirtualLibraryDraft(
      rule ?? {
        Name: adoptTarget?.name ?? '',
        Overview: adoptTarget?.overview ?? '',
        OutputMode: adoptTarget ? 'collection' : initialOutputMode,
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

  function invalidatePreview() {
    previewSeqRef.current++
    setPreviewing(false)
    setPreview(null)
    setPreviewError('')
  }

  function updateDraft(patch: Partial<VirtualLibraryFormDraft>) {
    const hasFilterChange = (Object.keys(patch) as Array<keyof VirtualLibraryFormDraft>).some(
      key => key !== 'name' && key !== 'overview',
    )
    if (hasFilterChange) {
      invalidatePreview()
    }
    setDraft(current => applyVirtualOutputModeConstraints({ ...current, ...patch }))
  }

  function handleSelectOutputMode(nextOutputMode: VirtualOutputMode) {
    if (outputModeLocked) return
    setError('')
    invalidatePreview()
    setDraft(current => applyVirtualOutputModeConstraints(current, nextOutputMode))
  }

  function applyTemplate(template: VirtualLibraryTemplate) {
    if (isSmartCollection && template.Config.Mode === 'taste_recommend') {
      return
    }
    const trimmedCurrentName = draft.name.trim()
    const shouldReplaceName =
      !isAdopting &&
      (!trimmedCurrentName ||
        (appliedTemplateNameRef.current !== null && trimmedCurrentName === appliedTemplateNameRef.current))
    const nextName = shouldReplaceName ? template.Name : draft.name
    if (shouldReplaceName) {
      appliedTemplateNameRef.current = template.Name
    }
    setActiveTemplateId(template.Id)
    setError('')
    invalidatePreview()
    setDraft(
      createVirtualLibraryDraft({
        Name: nextName,
        Overview: draft.overview,
        CollectionType: normalizeVirtualCollectionType(template.CollectionType),
        OutputMode: draft.outputMode,
        Config: template.Config,
      }),
    )
  }

  const built = useMemo(() => buildVirtualLibraryConfig(draft), [draft])

  async function handlePreview() {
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
        ...(isSmartCollection ? { Overview: draft.overview.trim() } : {}),
        ...(adoptTarget && !rule ? { AdoptCollectionId: adoptTarget.id } : {}),
        Config: built.config,
      }
      if (rule) {
        await api.updateVirtualLibrary(rule.Id, payload)
        toast.success(isSmartCollection ? '智能合集规则已保存并同步' : '虚拟媒体库规则已保存')
      } else {
        await api.createVirtualLibrary(payload)
        toast.success(
          adoptTarget
            ? `已接管合集「${trimmedName}」并按条件规则同步成员`
            : isSmartCollection
              ? '智能合集已创建'
              : '虚拟媒体库已创建',
        )
      }
      onSaved()
      onClose()
    } catch (err) {
      setError(err instanceof Error ? err.message : rule ? '保存失败' : '创建失败')
    } finally {
      setSaving(false)
    }
  }

  const libraryNameById = Object.fromEntries(physicalLibraries.map(item => [item.Id, item.Name]))
  const liveSummaryCount = built.config
    ? formatVirtualLibrarySummary(built.config, libraryNameById).length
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
                  : adoptTarget
                    ? `接管合集并转为条件规则 · ${adoptTarget.name}`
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

            {adoptTarget && !isEditing && (
              <AlertBanner tone="info">
                {`正在原地接管已有合集「${adoptTarget.name}」(#${adoptTarget.id})，保存后将保留原合集 ID 与已有封面并自动按规则同步成员`}
              </AlertBanner>
            )}

            {/* 输出形式选择 */}
            <div className="rounded-xl border border-line bg-canvas/40 p-4 space-y-3">
              <div className="flex items-center justify-between gap-2">
                <div className="text-[13px] font-semibold text-ink">输出形式</div>
                {outputModeLocked && (
                  <span className="text-xs text-ink-faint">
                    {isAdopting
                      ? '原地接管已有合集时固定为智能合集（BoxSet）'
                      : '输出形式在创建后固定，如需切换请新建规则'}
                  </span>
                )}
              </div>

              <div className="grid grid-cols-1 sm:grid-cols-2 gap-2.5">
                <button
                  type="button"
                  disabled={saving || outputModeLocked}
                  onClick={() => handleSelectOutputMode('virtual_library')}
                  className={cn(
                    'flex items-start gap-3 rounded-xl border p-3.5 text-left transition-colors',
                    draft.outputMode === 'virtual_library'
                      ? 'border-accent bg-accent-soft/80 text-ink'
                      : 'border-line bg-surface text-ink-muted hover:border-line-strong hover:text-ink',
                    outputModeLocked && draft.outputMode !== 'virtual_library' && 'opacity-50 cursor-not-allowed',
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
                  disabled={saving || outputModeLocked}
                  onClick={() => handleSelectOutputMode('collection')}
                  className={cn(
                    'flex items-start gap-3 rounded-xl border p-3.5 text-left transition-colors',
                    draft.outputMode === 'collection'
                      ? 'border-accent bg-accent-soft/80 text-ink'
                      : 'border-line bg-surface text-ink-muted hover:border-line-strong hover:text-ink',
                    outputModeLocked && draft.outputMode !== 'collection' && 'opacity-50 cursor-not-allowed',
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

                <CollectionTypeChoice
                  value={draft.collectionType}
                  disabled={saving}
                  onChange={collectionType => updateDraft({ collectionType })}
                />
              </div>

              {isSmartCollection && (
                <Field label="合集简介（可选）">
                  <Textarea
                    value={draft.overview}
                    onChange={e => updateDraft({ overview: e.target.value })}
                    placeholder="显示在客户端合集详情页的简介说明"
                    disabled={saving}
                  />
                </Field>
              )}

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
                <SourceLibraryPicker
                  libraries={physicalLibraries}
                  allLabel="全部物理媒体库"
                  value={draft.sourceLibraryIds}
                  disabled={saving}
                  onChange={sourceLibraryIds => updateDraft({ sourceLibraryIds })}
                />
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

              <RuleFilters draft={draft} saving={saving} updateDraft={updateDraft} />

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

                <Field
                  label="数量上限"
                  hint={isSmartCollection ? '留空默认最多 200 条（上限 500）' : undefined}
                >
                  <Input
                    type="number"
                    min={1}
                    max={500}
                    value={draft.maxItems}
                    onChange={e => updateDraft({ maxItems: e.target.value })}
                    placeholder={
                      isSmartCollection
                        ? '留空默认最多 200 条（上限 500）'
                        : '留空不限，最大 500'
                    }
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
                    : isAdopting
                      ? '接管并同步合集'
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
