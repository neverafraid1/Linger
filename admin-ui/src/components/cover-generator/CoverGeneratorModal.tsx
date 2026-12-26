import type { CoverGeneratorApiAdapter } from '../../api'
import { useCallback, useEffect, useMemo, useRef, useState } from 'react'
import {
  Image as ImageIcon,
  LoaderCircle,
  RectangleHorizontal,
  RectangleVertical,
  RefreshCw,
  Save,
  Shuffle,
  TriangleAlert,
  WandSparkles,
} from 'lucide-react'
import { formatDateTime } from '../../lib/format'
import { cn } from '../../lib/utils'
import {
  buildPreviewPayload,
  buildTargetConfigPatch,
  COVER_ASPECT_RATIOS,
  COVER_IMAGE_FORMATS,
  createCoverDraft,
  formatTargetBadge,
  getTemplateMeta,
  resolveCoverPreviewDebounceMs,
  validateHexColor,
  type CoverAspectRatio,
  type CoverDraft,
  type CoverGenerateResponse,
  type CoverGeneratorConfigResponse,
  type CoverImageFormat,
  type CoverTargetSummaryDto,
} from '../../pages/coverGeneratorLogic'
import { useFeedback } from '../Feedback'
import { Button } from '../ui/button'
import { Dialog, DialogContent, DialogFooter, DialogHeader, DialogTitle } from '../ui/dialog'
import { Field, Input } from '../ui/input'
import { AlertBanner, Badge, LoadingState } from '../ui/primitives'
import { SwitchRow } from '../ui/switch'
import ColorControls from './ColorControls'
import FontControls from './FontControls'
import TemplateSelectorGrid from './TemplateSelectorGrid'
import SelectionModeChoice from './SelectionModeChoice'
import { useCoverFonts } from './useCoverFonts'

export interface CoverGeneratorModalProps {
  /** Target key in format "library:<id>" or "collection:<id>" */
  targetKey: string
  /** Optional fallback display name while config loads */
  targetName?: string
  /** API adapter for cover generator backend endpoints */
  apiAdapter: CoverGeneratorApiAdapter
  onClose: () => void
  onApplied?: (result: CoverGenerateResponse) => void
  onSaved?: (config: CoverGeneratorConfigResponse) => void
}

function targetKindLabel(target: CoverTargetSummaryDto): string {
  if (target.Kind === 'collection') return '合集'
  return target.IsVirtual ? '虚拟媒体库' : '物理媒体库'
}

export default function CoverGeneratorModal({
  targetKey,
  targetName,
  apiAdapter,
  onClose,
  onApplied,
  onSaved,
}: CoverGeneratorModalProps) {
  const { toast } = useFeedback()

  const [config, setConfig] = useState<CoverGeneratorConfigResponse | null>(null)
  const [loadingConfig, setLoadingConfig] = useState(true)
  const [loadError, setLoadError] = useState('')

  const [draft, setDraft] = useState<CoverDraft | null>(null)

  const [randomSeed, setRandomSeed] = useState(1)
  const [previewUrl, setPreviewUrl] = useState<string | null>(null)
  const [previewing, setPreviewing] = useState(false)
  const [previewError, setPreviewError] = useState('')

  const [saving, setSaving] = useState(false)
  const [generating, setGenerating] = useState(false)
  const [actionError, setActionError] = useState('')

  const mountedRef = useRef(true)
  const previewSeqRef = useRef(0)
  const previewAbortRef = useRef<AbortController | null>(null)
  const previewUrlRef = useRef<string | null>(null)
  const lastDispatchedRef = useRef<{ draft: CoverDraft; seed: number } | null>(null)
  const prevObservedRef = useRef<{ draft: CoverDraft; seed: number } | null>(null)
  const debounceTimerRef = useRef<number | null>(null)

  const replacePreviewUrl = useCallback((nextUrl: string | null) => {
    if (previewUrlRef.current) {
      URL.revokeObjectURL(previewUrlRef.current)
    }
    previewUrlRef.current = nextUrl
    setPreviewUrl(nextUrl)
  }, [])

  useEffect(() => {
    mountedRef.current = true
    return () => {
      mountedRef.current = false
      if (debounceTimerRef.current !== null) {
        window.clearTimeout(debounceTimerRef.current)
        debounceTimerRef.current = null
      }
      previewAbortRef.current?.abort()
      previewAbortRef.current = null
      if (previewUrlRef.current) {
        URL.revokeObjectURL(previewUrlRef.current)
        previewUrlRef.current = null
      }
    }
  }, [])

  const target = useMemo(
    () => config?.Targets.find(item => item.TargetKey === targetKey) ?? null,
    [config, targetKey],
  )

  const loadConfig = useCallback(async () => {
    setLoadingConfig(true)
    setLoadError('')
    try {
      const fresh = await apiAdapter.getConfig()
      if (!mountedRef.current) return
      setConfig(fresh)
      const matched = fresh.Targets.find(item => item.TargetKey === targetKey)
      if (matched) {
        setDraft(createCoverDraft(matched, fresh))
      } else {
        setDraft(null)
        setLoadError('未在封面配置中找到目标媒体库或合集')
      }
    } catch (err) {
      if (!mountedRef.current) return
      setLoadError(err instanceof Error ? err.message : '加载封面生成器配置失败')
    } finally {
      if (mountedRef.current) {
        setLoadingConfig(false)
      }
    }
  }, [apiAdapter, targetKey])

  useEffect(() => {
    void loadConfig()
  }, [loadConfig])

  const runPreview = useCallback(
    async (nextDraft: CoverDraft, seed: number) => {
      if (nextDraft.colorMode === 'custom') {
        const checked = validateHexColor(nextDraft.bgColor)
        if (!checked.ok) {
          return
        }
      }

      previewAbortRef.current?.abort()
      const controller = new AbortController()
      previewAbortRef.current = controller
      const seq = ++previewSeqRef.current
      setPreviewing(true)
      setPreviewError('')
      try {
        const payload = buildPreviewPayload(nextDraft, seed)
        const blob = await apiAdapter.previewCover(payload, controller.signal)
        if (!mountedRef.current || seq !== previewSeqRef.current) {
          return
        }
        const nextUrl = URL.createObjectURL(blob)
        replacePreviewUrl(nextUrl)
      } catch (err) {
        if (!mountedRef.current || seq !== previewSeqRef.current || controller.signal.aborted) {
          return
        }
        setPreviewError(err instanceof Error ? err.message : '渲染封面预览失败')
      } finally {
        if (mountedRef.current && seq === previewSeqRef.current) {
          setPreviewing(false)
        }
      }
    },
    [apiAdapter, replacePreviewUrl],
  )

  useEffect(() => {
    if (!draft) return
    const next = { draft, seed: randomSeed }
    const delayMs = resolveCoverPreviewDebounceMs(
      lastDispatchedRef.current,
      prevObservedRef.current,
      next,
    )
    prevObservedRef.current = next

    if (debounceTimerRef.current !== null) {
      window.clearTimeout(debounceTimerRef.current)
      debounceTimerRef.current = null
    }

    if (delayMs === null) {
      return
    }

    previewAbortRef.current?.abort()

    if (delayMs === 0) {
      lastDispatchedRef.current = next
      void runPreview(draft, randomSeed)
      return
    }

    debounceTimerRef.current = window.setTimeout(() => {
      debounceTimerRef.current = null
      lastDispatchedRef.current = next
      void runPreview(draft, randomSeed)
    }, delayMs)

    return () => {
      if (debounceTimerRef.current !== null) {
        window.clearTimeout(debounceTimerRef.current)
        debounceTimerRef.current = null
      }
    }
  }, [draft, randomSeed, runPreview])

  function updateDraft(patch: Partial<CoverDraft>) {
    setActionError('')
    setDraft(current => (current ? { ...current, ...patch } : current))
  }

  function handleShufflePosters() {
    if (!draft) return
    setActionError('')
    setRandomSeed(current => current + 1)
    setDraft(current => (current ? { ...current, selectionMode: 'random' } : current))
  }

  function handleRetryPreview() {
    if (!draft) return
    if (debounceTimerRef.current !== null) {
      window.clearTimeout(debounceTimerRef.current)
      debounceTimerRef.current = null
    }
    lastDispatchedRef.current = { draft, seed: randomSeed }
    void runPreview(draft, randomSeed)
  }

  const fontActions = useCoverFonts({
    apiAdapter, mountedRef, setConfig,
    onUploaded: uploaded => updateDraft(uploaded.IsLatinOnly ? { englishFont: uploaded.Id } : { font: uploaded.Id }),
    onDeleted: (id, fresh) => setDraft(current => current && ({
      ...current,
      font: current.font === id ? fresh.DefaultFont : current.font,
      englishFont: current.englishFont === id ? fresh.DefaultEnglishFont : current.englishFont,
    })),
  })

  async function persistConfig(currentDraft: CoverDraft) {
    if (!config || !target) {
      throw new Error('封面配置尚未就绪')
    }
    if (currentDraft.colorMode === 'custom') {
      const checked = validateHexColor(currentDraft.bgColor)
      if (!checked.ok) {
        throw new Error(checked.error)
      }
    }
    const targetPatch = buildTargetConfigPatch(currentDraft, target, config)
    const updated = await apiAdapter.saveConfig({
      Targets: {
        [currentDraft.targetKey]: targetPatch,
      },
    })
    if (mountedRef.current) {
      setConfig(updated)
    }
    return updated
  }

  async function handleSaveOnly() {
    if (!draft || !config) return
    setSaving(true)
    setActionError('')
    try {
      const updated = await persistConfig(draft)
      if (!mountedRef.current) return
      toast.success('封面配置已保存')
      onSaved?.(updated)
    } catch (err) {
      if (!mountedRef.current) return
      setActionError(err instanceof Error ? err.message : '保存封面配置失败')
    } finally {
      if (mountedRef.current) {
        setSaving(false)
      }
    }
  }

  async function handleGenerateAndApply() {
    if (!draft || !config) return
    setGenerating(true)
    setActionError('')
    try {
      const updatedConfig = await persistConfig(draft)
      const payload = buildPreviewPayload(draft, randomSeed)
      const result = await apiAdapter.generateCover({ ...payload, SaveConfig: false })
      if (!mountedRef.current) return
      toast.success(`已生成并应用封面（${result.Width} × ${result.Height}）`)
      onSaved?.(updatedConfig)
      onApplied?.(result)
      onClose()
    } catch (err) {
      if (!mountedRef.current) return
      setActionError(err instanceof Error ? err.message : '生成并应用封面失败')
    } finally {
      if (mountedRef.current) {
        setGenerating(false)
      }
    }
  }

  const busy = saving || generating
  const badge = target ? formatTargetBadge(target) : null
  const activeAspectMeta = COVER_ASPECT_RATIOS.find(item => item.value === draft?.aspectRatio)
  const displayName = target?.Name ?? targetName ?? targetKey

  return (
    <Dialog open onOpenChange={open => { if (!open && !busy) onClose() }}>
      <DialogContent className="w-[min(1040px,calc(100vw-32px))] h-[min(780px,90vh)] p-0 flex flex-col overflow-hidden">
        <div className="px-6 pt-5 pb-4 border-b border-line shrink-0">
          <DialogHeader className="mb-0">
            <DialogTitle className="flex flex-wrap items-center gap-2">
              <WandSparkles className="h-4 w-4 text-accent shrink-0" />
              <span className="truncate">封面生成器 · {displayName}</span>
              {target && <Badge tone="accent">{targetKindLabel(target)}</Badge>}
              {badge && <Badge tone={badge.tone}>{badge.label}</Badge>}
            </DialogTitle>
          </DialogHeader>
        </div>

        {loadingConfig ? (
          <div className="flex-1 flex items-center justify-center">
            <LoadingState label="正在加载封面配置..." />
          </div>
        ) : loadError || !draft || !config || !target ? (
          <div className="flex-1 p-6 space-y-4">
            <AlertBanner tone="error">{loadError || '无法加载目标封面配置'}</AlertBanner>
            <div className="flex justify-end gap-2">
              <Button variant="secondary" onClick={() => void loadConfig()}>
                <RefreshCw className="h-3.5 w-3.5" />
                重试
              </Button>
              <Button variant="ghost" onClick={onClose}>
                关闭
              </Button>
            </div>
          </div>
        ) : (
          <>
            <div className="flex-1 min-h-0 overflow-y-auto lg:overflow-hidden grid grid-cols-1 lg:grid-cols-[minmax(0,390px)_minmax(0,1fr)]">
              {/* 左侧 / 顶部：实时预览区 */}
              <div className="border-b lg:border-b-0 lg:border-r border-line bg-canvas/50 p-5 flex flex-col gap-4 lg:overflow-y-auto">
                <div className="flex items-center justify-between gap-2">
                  <div className="text-[13px] font-semibold text-ink">实时预览</div>
                  <div className="flex items-center gap-1.5 text-[11.5px] text-ink-faint tabular-nums">
                    <span>{activeAspectMeta?.dimensions}</span>
                    <span>·</span>
                    <span className="uppercase">{draft.outputFormat}</span>
                  </div>
                </div>

                <div className="rounded-xl border border-line bg-surface p-3 shadow-2xs">
                  <div
                    className={cn(
                      'relative w-full overflow-hidden rounded-lg bg-subtle flex items-center justify-center',
                      draft.aspectRatio === 'portrait_2x3'
                        ? 'aspect-[2/3] max-w-[235px] mx-auto'
                        : 'aspect-[16/9]',
                    )}
                  >
                    {previewUrl ? (
                      <img
                        src={previewUrl}
                        alt={`${target.Name} 封面预览`}
                        className="h-full w-full object-cover"
                      />
                    ) : (
                      <div className="flex flex-col items-center justify-center gap-2 p-6 text-center text-ink-faint">
                        {previewing ? (
                          <>
                            <LoaderCircle className="h-6 w-6 animate-spin text-accent" />
                            <span className="text-xs">正在生成预览画面…</span>
                          </>
                        ) : (
                          <>
                            <ImageIcon className="h-8 w-8 opacity-60" />
                            <span className="text-xs">切换任意选项自动生成实时预览</span>
                          </>
                        )}
                      </div>
                    )}

                    {previewUrl && previewing && (
                      <div className="pointer-events-none absolute right-2.5 top-2.5 z-10 inline-flex items-center gap-1.5 rounded-full border border-white/15 bg-slate-950/75 px-2.5 py-1 text-[11px] font-medium text-white shadow-md backdrop-blur-md">
                        <LoaderCircle className="h-3 w-3 animate-spin text-sky-400" />
                        <span>实时渲染中…</span>
                      </div>
                    )}
                  </div>

                  <div className="mt-3 flex flex-wrap items-center justify-between gap-2">
                    <Button
                      variant="secondary"
                      size="sm"
                      disabled={busy}
                      onClick={handleShufflePosters}
                    >
                      <Shuffle className="h-3.5 w-3.5" />
                      换一批海报
                    </Button>

                    {previewError ? (
                      <Button
                        variant="ghost"
                        size="sm"
                        disabled={previewing || busy}
                        onClick={handleRetryPreview}
                      >
                        <RefreshCw className={cn('h-3.5 w-3.5', previewing && 'animate-spin')} />
                        重试预览
                      </Button>
                    ) : draft.colorMode === 'custom' && !validateHexColor(draft.bgColor).ok ? (
                      <span className="text-[11.5px] text-ink-faint">
                        输入完整色值后自动预览
                      </span>
                    ) : (
                      <span className="text-[11px] text-ink-faint">
                        切换选项自动实时更新
                      </span>
                    )}
                  </div>
                </div>

                {previewError && (
                  <AlertBanner
                    tone="error"
                    className="mb-0"
                    action={
                      <Button size="sm" variant="secondary" disabled={previewing || busy} onClick={handleRetryPreview}>
                        重试预览
                      </Button>
                    }
                  >
                    {previewError}
                  </AlertBanner>
                )}

                {target.HasManualCover && (
                  <div className="flex items-start gap-2.5 rounded-xl border border-warning/30 bg-warning-soft px-3.5 py-3 text-xs text-warning">
                    <TriangleAlert className="mt-0.5 h-4 w-4 shrink-0" />
                    <div className="space-y-0.5 leading-relaxed">
                      <div className="font-semibold">当前存在手动上传的封面</div>
                      <div className="text-warning/90">
                        点击「生成并应用封面」会覆盖现有手动封面；如仅想调整规则而不覆盖封面，请点击「仅保存配置」。
                      </div>
                    </div>
                  </div>
                )}

                <div className="rounded-xl border border-line bg-surface px-3.5 py-3 text-xs text-ink-muted space-y-1.5">
                  <div className="flex items-center justify-between gap-2">
                    <span className="text-ink-faint">当前模板</span>
                    <span className="font-medium text-ink">{getTemplateMeta(draft.template).name}</span>
                  </div>
                  <div className="flex items-center justify-between gap-2">
                    <span className="text-ink-faint">上次生成</span>
                    <span className="tabular-nums">
                      {target.Config.LastGeneratedAt
                        ? formatDateTime(target.Config.LastGeneratedAt)
                        : '尚未自动生成'}
                    </span>
                  </div>
                </div>
              </div>

              {/* 右侧 / 底部：配置面板 */}
              <div className="p-5 space-y-5 lg:overflow-y-auto">
                {actionError && (
                  <AlertBanner tone="error" className="mb-0">
                    {actionError}
                  </AlertBanner>
                )}

                <div className="rounded-xl border border-line bg-canvas/40 p-4 space-y-3">
                  <div className="text-[13px] font-semibold text-ink">封面模板</div>
                  <TemplateSelectorGrid
                    value={draft.template}
                    onChange={template => updateDraft({ template })}
                    disabled={busy}
                  />
                </div>

                <div className="rounded-xl border border-line bg-canvas/40 p-4 space-y-3.5">
                  <div className="text-[13px] font-semibold text-ink">标题文字</div>
                  <div className="grid grid-cols-1 sm:grid-cols-2 gap-3">
                    <Field
                      label="主标题（中文）"
                      hint={`留空默认使用「${target.Name}」`}
                    >
                      <Input
                        value={draft.title}
                        onChange={event => updateDraft({ title: event.target.value })}
                        placeholder={target.Name}
                        disabled={busy}
                      />
                    </Field>
                    <Field
                      label="副标题（英文）"
                      hint={
                        target.DefaultSubtitle
                          ? `留空默认使用「${target.DefaultSubtitle}」`
                          : '可选，用于装饰英文副标题'
                      }
                    >
                      <Input
                        value={draft.subtitle}
                        onChange={event => updateDraft({ subtitle: event.target.value })}
                        placeholder={target.DefaultSubtitle || 'MOVIES / COLLECTION'}
                        disabled={busy}
                      />
                    </Field>
                  </div>
                </div>

                <div className="rounded-xl border border-line bg-canvas/40 p-4 space-y-3">
                  <div className="text-[13px] font-semibold text-ink">字体设置</div>
                  <FontControls
                    fonts={config.Fonts}
                    chineseFont={draft.font}
                    englishFont={draft.englishFont}
                    fontScale={draft.fontScale}
                    onChineseFontChange={font => updateDraft({ font })}
                    onEnglishFontChange={englishFont => updateDraft({ englishFont })}
                    onFontScaleChange={fontScale => updateDraft({ fontScale })}
                    {...fontActions}
                    disabled={busy}
                  />
                </div>

                <div className="rounded-xl border border-line bg-canvas/40 p-4 space-y-4">
                  <div className="text-[13px] font-semibold text-ink">选图策略与背景色调</div>

                  <Field label="选图策略">
                    <SelectionModeChoice
                      value={draft.selectionMode}
                      disabled={busy}
                      onChange={selectionMode => updateDraft({ selectionMode })}
                    />
                  </Field>

                  <Field label="背景色调">
                    <ColorControls
                      colorMode={draft.colorMode}
                      bgColor={draft.bgColor}
                      onColorModeChange={colorMode => updateDraft({ colorMode })}
                      onBgColorChange={bgColor => updateDraft({ bgColor })}
                      disabled={busy}
                    />
                  </Field>
                </div>

                <div className="rounded-xl border border-line bg-canvas/40 p-4 space-y-4">
                  <div className="text-[13px] font-semibold text-ink">画面比例与输出格式</div>

                  <Field label="画面比例">
                    <div className="grid grid-cols-1 sm:grid-cols-2 gap-2">
                      {COVER_ASPECT_RATIOS.map(ratio => {
                        const active = draft.aspectRatio === ratio.value
                        const Icon =
                          ratio.value === 'landscape_16x9'
                            ? RectangleHorizontal
                            : RectangleVertical
                        return (
                          <button
                            key={ratio.value}
                            type="button"
                            disabled={busy}
                            onClick={() => updateDraft({ aspectRatio: ratio.value as CoverAspectRatio })}
                            className={cn(
                              'flex items-center gap-2.5 rounded-lg border px-3 py-2.5 text-left transition-colors',
                              active
                                ? 'border-accent bg-accent-soft/80 text-ink'
                                : 'border-line bg-surface text-ink-muted hover:border-line-strong hover:text-ink',
                            )}
                          >
                            <Icon
                              className={cn(
                                'h-4 w-4 shrink-0',
                                active ? 'text-accent' : 'text-ink-faint',
                              )}
                            />
                            <div className="min-w-0">
                              <div className="text-[12.5px] font-semibold text-ink truncate">
                                {ratio.label}
                              </div>
                              <div className="text-[11px] text-ink-faint tabular-nums">
                                {ratio.dimensions}
                              </div>
                            </div>
                          </button>
                        )
                      })}
                    </div>
                  </Field>

                  <Field
                    label="输出格式"
                    hint="本次预览与立即生成使用（定时/批量刷新跟随全局默认格式）"
                  >
                    <div className="grid grid-cols-2 gap-2">
                      {COVER_IMAGE_FORMATS.map(fmt => {
                        const active = draft.outputFormat === fmt.value
                        return (
                          <button
                            key={fmt.value}
                            type="button"
                            disabled={busy}
                            onClick={() => updateDraft({ outputFormat: fmt.value as CoverImageFormat })}
                            className={cn(
                              'flex items-center justify-between gap-2 rounded-lg border px-3 py-2 text-left transition-colors',
                              active
                                ? 'border-accent bg-accent-soft/80 text-ink'
                                : 'border-line bg-surface text-ink-muted hover:border-line-strong hover:text-ink',
                            )}
                          >
                            <span className="text-xs font-semibold text-ink">{fmt.label}</span>
                            <span className="text-[11px] text-ink-faint truncate">
                              {fmt.description}
                            </span>
                          </button>
                        )
                      })}
                    </div>
                  </Field>
                </div>

                <div className="rounded-xl border border-line bg-surface px-4 py-3">
                  <SwitchRow
                    label="自动刷新时排除此项"
                    hint="开启后，定时刷新与批量生成封面将自动跳过该目标，保持现有封面不变"
                    checked={draft.excluded}
                    onCheckedChange={excluded => updateDraft({ excluded })}
                    disabled={busy}
                  />
                </div>
              </div>
            </div>

            <DialogFooter className="mt-0 border-t border-line bg-surface px-6 py-3.5 shrink-0 flex-wrap justify-between gap-2">
              <Button variant="ghost" disabled={busy} onClick={onClose}>
                取消
              </Button>
              <div className="flex flex-wrap items-center gap-2">
                <Button
                  variant="secondary"
                  disabled={busy}
                  onClick={() => void handleSaveOnly()}
                >
                  {saving ? (
                    <LoaderCircle className="h-4 w-4 animate-spin" />
                  ) : (
                    <Save className="h-4 w-4" />
                  )}
                  {saving ? '保存中...' : '仅保存配置'}
                </Button>
                <Button
                  variant="primary"
                  disabled={busy}
                  onClick={() => void handleGenerateAndApply()}
                >
                  {generating ? (
                    <LoaderCircle className="h-4 w-4 animate-spin" />
                  ) : (
                    <WandSparkles className="h-4 w-4" />
                  )}
                  {generating ? '生成应用中...' : '生成并应用封面'}
                </Button>
              </div>
            </DialogFooter>
          </>
        )}
      </DialogContent>
    </Dialog>
  )
}
