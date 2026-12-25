import { useCallback, useEffect, useMemo, useRef, useState, type ChangeEvent } from 'react'
import {
  Check,
  CheckCircle2,
  Clock,
  Folder,
  Image as ImageIcon,
  Layers,
  LoaderCircle,
  Palette,
  RectangleHorizontal,
  RectangleVertical,
  RefreshCw,
  Save,
  Shuffle,
  SkipForward,
  SlidersHorizontal,
  Sparkles,
  Star,
  Trash2,
  TriangleAlert,
  Type,
  Upload,
  WandSparkles,
  XCircle,
} from 'lucide-react'
import { formatDateTime, itemImageUrl } from '../lib/format'
import { cn } from '../lib/utils'
import {
  buildPreviewPayload,
  buildTargetConfigPatch,
  countEligibleBatchTargets,
  COVER_ASPECT_RATIOS,
  COVER_COLOR_PRESETS,
  COVER_FONT_SCALES,
  COVER_IMAGE_FORMATS,
  COVER_SELECTION_MODES,
  COVER_TEMPLATES,
  createCoverDraft,
  DEFAULT_COVER_BG_COLOR,
  formatBatchResultSummary,
  formatFontOptionLabel,
  formatTargetBadge,
  getChineseFontOptions,
  getEnglishFontOptions,
  getTemplateMeta,
  groupCoverTargets,
  normalizeHexColor,
  resolveCoverPreviewDebounceMs,
  validateFontFile,
  validateHexColor,
  type CoverAspectRatio,
  type CoverBatchGenerateResponse,
  type CoverColorMode,
  type CoverDraft,
  type CoverFontInfo,
  type CoverFontScale,
  type CoverGenerateResponse,
  type CoverGeneratorApiAdapter,
  type CoverGeneratorConfigResponse,
  type CoverImageFormat,
  type CoverSelectionMode,
  type CoverTargetSummaryDto,
  type CoverTemplate,
} from '../pages/coverGeneratorLogic'
import { useFeedback } from './Feedback'
import SafeImage from './SafeImage'
import { Button } from './ui/button'
import { Dialog, DialogContent, DialogFooter, DialogHeader, DialogTitle } from './ui/dialog'
import { Field, Input } from './ui/input'
import { AlertBanner, Badge, LoadingState } from './ui/primitives'
import { Select } from './ui/select'
import { SwitchRow } from './ui/switch'

export interface CoverGeneratorModalProps {
  /** Target key in format "library:<id>" or "collection:<id>" */
  targetKey: string
  /** Optional fallback display name while config loads */
  targetName?: string
  /** Optional pre-loaded config to skip initial loading state */
  initialConfig?: CoverGeneratorConfigResponse
  /** API adapter for cover generator backend endpoints */
  apiAdapter: CoverGeneratorApiAdapter
  onClose: () => void
  onApplied?: (result: CoverGenerateResponse) => void
  onSaved?: (config?: CoverGeneratorConfigResponse) => void
}

export interface BatchCoverGeneratorModalProps {
  /** Optional pre-loaded config to skip initial loading state */
  initialConfig?: CoverGeneratorConfigResponse
  /** API adapter for cover generator backend endpoints */
  apiAdapter: CoverGeneratorApiAdapter
  onClose: () => void
  onCompleted?: (result: CoverBatchGenerateResponse) => void
  onSaved?: (config?: CoverGeneratorConfigResponse) => void
  /** Optional callback to open single-target customization for a row */
  onCustomizeTarget?: (targetKey: string) => void
}

const SELECTION_MODE_ICONS: Record<CoverSelectionMode, typeof Star> = {
  top_rated: Star,
  recently_added: Clock,
  random: Shuffle,
}

function targetKindLabel(target: CoverTargetSummaryDto): string {
  if (target.Kind === 'collection') return '合集'
  return target.IsVirtual ? '虚拟媒体库' : '物理媒体库'
}

function TemplateSchematic({ template, active }: { template: CoverTemplate; active: boolean }) {
  const accentFill = active ? 'bg-accent/35 border-accent/60' : 'bg-ink/10 border-line-strong'
  const cardFill = active ? 'bg-accent/20 border-accent/45' : 'bg-subtle border-line-strong'
  const titleBar = active ? 'bg-accent/70' : 'bg-ink/35'
  const subBar = active ? 'bg-accent/40' : 'bg-ink/20'

  if (template === 'diagonal_collage') {
    return (
      <div className="relative h-12 w-full overflow-hidden rounded-md border border-line bg-canvas/90">
        <div className="absolute -right-2 -top-2 flex gap-1 rotate-[-14deg] opacity-90">
          <div className="flex flex-col gap-1">
            <div className={cn('h-7 w-5 rounded-[3px] border', cardFill)} />
            <div className={cn('h-7 w-5 rounded-[3px] border', accentFill)} />
          </div>
          <div className="flex flex-col gap-1 translate-y-2">
            <div className={cn('h-7 w-5 rounded-[3px] border', accentFill)} />
            <div className={cn('h-7 w-5 rounded-[3px] border', cardFill)} />
          </div>
          <div className="flex flex-col gap-1 -translate-y-1">
            <div className={cn('h-7 w-5 rounded-[3px] border', cardFill)} />
            <div className={cn('h-7 w-5 rounded-[3px] border', accentFill)} />
          </div>
        </div>
        <div className="relative z-10 flex h-full w-3/5 flex-col justify-center gap-1 bg-gradient-to-r from-surface via-surface/90 to-transparent pl-2.5">
          <div className={cn('h-2 w-12 rounded-full', titleBar)} />
          <div className={cn('h-1.5 w-8 rounded-full', subBar)} />
        </div>
      </div>
    )
  }

  if (template === 'layered_fan') {
    return (
      <div className="relative h-12 w-full overflow-hidden rounded-md border border-line bg-canvas/90">
        <div className="absolute right-3 top-1.5 flex items-center">
          <div className={cn('h-9 w-6 -rotate-12 rounded-[3px] border shadow-2xs', cardFill)} />
          <div className={cn('h-9 w-6 -ml-3 z-10 rounded-[3px] border shadow-xs', accentFill)} />
          <div className={cn('h-9 w-6 -ml-3 rotate-12 rounded-[3px] border shadow-2xs', cardFill)} />
        </div>
        <div className="relative z-10 flex h-full w-1/2 flex-col justify-center gap-1 pl-2.5">
          <div className={cn('h-2 w-11 rounded-full', titleBar)} />
          <div className={cn('h-1.5 w-7 rounded-full', subBar)} />
        </div>
      </div>
    )
  }

  if (template === 'hero_backdrop') {
    return (
      <div className="relative h-12 w-full overflow-hidden rounded-md border border-line bg-canvas/90">
        <div className={cn('absolute inset-0 opacity-60', active ? 'bg-gradient-to-tr from-accent/25 via-transparent to-accent/10' : 'bg-gradient-to-tr from-ink/15 via-transparent to-ink/5')} />
        <div className={cn('absolute right-2.5 top-2 h-6 w-10 rounded-[3px] border opacity-70', cardFill)} />
        <div className="relative z-10 flex h-full flex-col justify-end gap-1 p-2">
          <div className={cn('h-2 w-14 rounded-full', titleBar)} />
          <div className={cn('h-1.5 w-9 rounded-full', subBar)} />
        </div>
      </div>
    )
  }

  return (
    <div className="relative h-12 w-full overflow-hidden rounded-md border border-line bg-canvas/90 p-1.5">
      <div className="grid h-full grid-cols-4 gap-1">
        <div className={cn('rounded-[3px] border', accentFill)} />
        <div className={cn('rounded-[3px] border', cardFill)} />
        <div className={cn('rounded-[3px] border', cardFill)} />
        <div className={cn('rounded-[3px] border', accentFill)} />
      </div>
      <div className="pointer-events-none absolute inset-x-0 bottom-0 flex flex-col items-center justify-end gap-0.5 bg-gradient-to-t from-surface/95 via-surface/65 to-transparent pb-1 pt-2">
        <div className={cn('h-1.5 w-11 rounded-full', titleBar)} />
        <div className={cn('h-1 w-7 rounded-full', subBar)} />
      </div>
    </div>
  )
}

function TemplateSelectorGrid({
  value,
  onChange,
  disabled,
  compact = false,
}: {
  value: CoverTemplate
  onChange: (next: CoverTemplate) => void
  disabled?: boolean
  compact?: boolean
}) {
  return (
    <div className={cn('grid gap-2.5', compact ? 'grid-cols-2 lg:grid-cols-4' : 'grid-cols-1 sm:grid-cols-2')}>
      {COVER_TEMPLATES.map(template => {
        const active = value === template.id
        return (
          <button
            key={template.id}
            type="button"
            disabled={disabled}
            onClick={() => onChange(template.id)}
            className={cn(
              'group flex flex-col gap-2 rounded-xl border p-2.5 text-left transition-colors',
              active
                ? 'border-accent bg-accent-soft/75 text-ink'
                : 'border-line bg-surface hover:border-line-strong hover:bg-subtle/60',
            )}
          >
            <TemplateSchematic template={template.id} active={active} />
            <div className="min-w-0 space-y-0.5">
              <div className="flex items-center justify-between gap-1.5">
                <span className="text-[13px] font-semibold text-ink truncate">{template.name}</span>
                <span
                  className={cn(
                    'shrink-0 rounded-full px-1.5 py-0.5 text-[10px] font-medium',
                    active ? 'bg-accent/15 text-accent' : 'bg-subtle text-ink-faint',
                  )}
                >
                  {template.recommendedAspectLabel}
                </span>
              </div>
              <p className="text-[11.5px] leading-snug text-ink-muted line-clamp-2">
                {template.description}
              </p>
            </div>
          </button>
        )
      })}
    </div>
  )
}

function FontControls({
  fonts,
  chineseFont,
  englishFont,
  fontScale,
  onChineseFontChange,
  onEnglishFontChange,
  onFontScaleChange,
  onUploadFont,
  onDeleteFont,
  disabled,
  uploading,
  deletingFontId,
  uploadError,
}: {
  fonts: CoverFontInfo[]
  chineseFont: string
  englishFont: string
  fontScale: CoverFontScale
  onChineseFontChange: (next: string) => void
  onEnglishFontChange: (next: string) => void
  onFontScaleChange: (next: CoverFontScale) => void
  onUploadFont: (file: File) => void
  onDeleteFont: (font: CoverFontInfo) => void
  disabled?: boolean
  uploading?: boolean
  deletingFontId?: string | null
  uploadError?: string
}) {
  const fileInputRef = useRef<HTMLInputElement | null>(null)
  const chineseFonts = useMemo(() => getChineseFontOptions(fonts), [fonts])
  const englishFonts = useMemo(() => getEnglishFontOptions(fonts), [fonts])
  const customFonts = useMemo(() => fonts.filter(font => font.IsCustom), [fonts])

  const chineseOptions = useMemo(
    () =>
      chineseFonts.map(font => ({
        value: font.Id,
        label: formatFontOptionLabel(font),
        disabled: !font.Available,
      })),
    [chineseFonts],
  )

  const englishOptions = useMemo(
    () =>
      englishFonts.map(font => ({
        value: font.Id,
        label: formatFontOptionLabel(font),
        disabled: !font.Available,
      })),
    [englishFonts],
  )

  function handleFileChange(event: ChangeEvent<HTMLInputElement>) {
    const file = event.target.files?.[0]
    event.target.value = ''
    if (!file) return
    onUploadFont(file)
  }

  return (
    <div className="space-y-3">
      <div className="grid grid-cols-1 sm:grid-cols-2 gap-3">
        <Field label="中文字体">
          <Select
            aria-label="中文字体"
            value={chineseFont}
            onValueChange={onChineseFontChange}
            options={chineseOptions}
            placeholder="选择中文字体"
            disabled={disabled}
          />
        </Field>
        <Field label="英文副标题字体">
          <Select
            aria-label="英文副标题字体"
            value={englishFont}
            onValueChange={onEnglishFontChange}
            options={englishOptions}
            placeholder="选择英文字体"
            disabled={disabled}
          />
        </Field>
      </div>

      <Field
        label="字号大小"
        hint={COVER_FONT_SCALES.find(item => item.value === fontScale)?.hint}
      >
        <div className="grid grid-cols-3 gap-2" role="radiogroup" aria-label="字号大小">
          {COVER_FONT_SCALES.map(scale => {
            const active = fontScale === scale.value
            return (
              <button
                key={scale.value}
                type="button"
                role="radio"
                aria-checked={active}
                disabled={disabled}
                onClick={() => onFontScaleChange(scale.value)}
                className={cn(
                  'flex flex-col items-start rounded-lg border px-3 py-2 text-left transition-colors',
                  active
                    ? 'border-accent bg-accent-soft/80 text-ink'
                    : 'border-line bg-surface text-ink-muted hover:border-line-strong hover:text-ink',
                )}
              >
                <span className={cn('text-xs font-semibold', active ? 'text-accent' : 'text-ink')}>
                  {scale.label}
                </span>
                <span className="mt-0.5 text-[11px] leading-snug text-ink-muted line-clamp-1">
                  {scale.hint}
                </span>
              </button>
            )
          })}
        </div>
      </Field>

      <div className="flex flex-wrap items-center justify-between gap-2 rounded-lg border border-dashed border-line-strong bg-surface px-3 py-2.5">
        <div className="min-w-0">
          <div className="text-xs font-medium text-ink">自定义字体管理</div>
          <div className="text-[11.5px] text-ink-faint">
            支持 .ttf / .otf / .ttc 字体文件，单个不超过 25 MB
          </div>
        </div>
        <div>
          <input
            ref={fileInputRef}
            type="file"
            accept=".ttf,.otf,.ttc"
            className="hidden"
            onChange={handleFileChange}
            disabled={disabled || uploading}
          />
          <Button
            variant="secondary"
            size="sm"
            disabled={disabled || uploading}
            onClick={() => fileInputRef.current?.click()}
          >
            {uploading ? (
              <LoaderCircle className="h-3.5 w-3.5 animate-spin" />
            ) : (
              <Upload className="h-3.5 w-3.5" />
            )}
            {uploading ? '上传中...' : '上传字体 (.ttf/.otf)'}
          </Button>
        </div>
      </div>

      {uploadError && (
        <AlertBanner tone="error" className="mb-0">
          {uploadError}
        </AlertBanner>
      )}

      {customFonts.length > 0 && (
        <div className="flex flex-wrap gap-2">
          {customFonts.map(font => {
            const isDeleting = deletingFontId === font.Id
            return (
              <div
                key={font.Id}
                className="inline-flex items-center gap-1.5 rounded-full border border-line-strong bg-surface pl-2.5 pr-1 py-1 text-xs text-ink"
              >
                <Type className="h-3 w-3 text-accent shrink-0" />
                <span className="max-w-[160px] truncate font-medium">{font.Name}</span>
                {font.FileName && (
                  <span className="max-w-[110px] truncate font-mono text-[10.5px] text-ink-faint">
                    {font.FileName}
                  </span>
                )}
                <button
                  type="button"
                  title={`删除自定义字体「${font.Name}」`}
                  disabled={disabled || isDeleting}
                  onClick={() => onDeleteFont(font)}
                  className="inline-flex h-5 w-5 items-center justify-center rounded-full text-ink-faint transition-colors hover:bg-danger-soft hover:text-danger disabled:opacity-40"
                >
                  {isDeleting ? (
                    <LoaderCircle className="h-3 w-3 animate-spin" />
                  ) : (
                    <Trash2 className="h-3 w-3" />
                  )}
                </button>
              </div>
            )
          })}
        </div>
      )}
    </div>
  )
}

function ColorControls({
  colorMode,
  bgColor,
  onColorModeChange,
  onBgColorChange,
  disabled,
}: {
  colorMode: CoverColorMode
  bgColor: string
  onColorModeChange: (next: CoverColorMode) => void
  onBgColorChange: (next: string) => void
  disabled?: boolean
}) {
  const hexValidation = validateHexColor(bgColor)
  const pickerValue = hexValidation.ok ? hexValidation.value : DEFAULT_COVER_BG_COLOR

  return (
    <div className="space-y-3">
      <div className="grid grid-cols-1 sm:grid-cols-2 gap-2">
        <button
          type="button"
          disabled={disabled}
          onClick={() => onColorModeChange('auto_palette')}
          className={cn(
            'flex items-center gap-2.5 rounded-lg border px-3 py-2.5 text-left transition-colors',
            colorMode === 'auto_palette'
              ? 'border-accent bg-accent-soft/80 text-ink'
              : 'border-line bg-surface text-ink-muted hover:border-line-strong hover:text-ink',
          )}
        >
          <Sparkles
            className={cn(
              'h-4 w-4 shrink-0',
              colorMode === 'auto_palette' ? 'text-accent' : 'text-ink-faint',
            )}
          />
          <div className="min-w-0">
            <div className="text-[13px] font-semibold text-ink">自动从海报提色</div>
            <div className="text-[11.5px] text-ink-muted">按所选海报主色调自动配平氛围背景</div>
          </div>
        </button>

        <button
          type="button"
          disabled={disabled}
          onClick={() => onColorModeChange('custom')}
          className={cn(
            'flex items-center gap-2.5 rounded-lg border px-3 py-2.5 text-left transition-colors',
            colorMode === 'custom'
              ? 'border-accent bg-accent-soft/80 text-ink'
              : 'border-line bg-surface text-ink-muted hover:border-line-strong hover:text-ink',
          )}
        >
          <Palette
            className={cn(
              'h-4 w-4 shrink-0',
              colorMode === 'custom' ? 'text-accent' : 'text-ink-faint',
            )}
          />
          <div className="min-w-0">
            <div className="text-[13px] font-semibold text-ink">自定义颜色</div>
            <div className="text-[11.5px] text-ink-muted">选择电影感预设或指定精确色值</div>
          </div>
        </button>
      </div>

      {colorMode === 'custom' && (
        <div className="rounded-lg border border-line bg-surface p-3 space-y-3">
          <div className="grid grid-cols-2 sm:grid-cols-3 gap-2">
            {COVER_COLOR_PRESETS.map(preset => {
              const selected = normalizeHexColor(bgColor) === preset.hex
              return (
                <button
                  key={preset.hex}
                  type="button"
                  disabled={disabled}
                  onClick={() => onBgColorChange(preset.hex)}
                  className={cn(
                    'flex items-center gap-2 rounded-lg border px-2.5 py-2 text-left transition-colors',
                    selected
                      ? 'border-accent bg-accent-soft/75 text-ink'
                      : 'border-line bg-canvas/50 hover:border-line-strong',
                  )}
                >
                  <span
                    className="flex h-5 w-5 shrink-0 items-center justify-center rounded-full border border-white/25 shadow-xs"
                    style={{ backgroundColor: preset.hex }}
                  >
                    {selected && <Check className="h-3 w-3 text-white" />}
                  </span>
                  <span className="min-w-0">
                    <span className="block truncate text-xs font-medium text-ink">{preset.name}</span>
                    <span className="block font-mono text-[10.5px] text-ink-faint">{preset.hex}</span>
                  </span>
                </button>
              )
            })}
          </div>

          <div className="flex items-center gap-2.5">
            <label className="relative flex h-9 w-11 shrink-0 cursor-pointer items-center justify-center overflow-hidden rounded-lg border border-line-strong bg-subtle">
              <input
                type="color"
                aria-label="自定义背景颜色选择器"
                value={pickerValue}
                disabled={disabled}
                onChange={event => onBgColorChange(event.target.value)}
                className="absolute inset-0 h-full w-full cursor-pointer opacity-0"
              />
              <span
                className="h-full w-full"
                style={{ backgroundColor: pickerValue }}
              />
            </label>
            <Input
              aria-label="背景十六进制色值"
              value={bgColor}
              disabled={disabled}
              onChange={event => onBgColorChange(event.target.value)}
              placeholder="#182235"
              className="font-mono text-xs max-w-[160px]"
            />
            {!hexValidation.ok && (
              <span className="text-xs text-danger">{hexValidation.error}</span>
            )}
          </div>
        </div>
      )}
    </div>
  )
}

export function CoverGeneratorModal({
  targetKey,
  targetName,
  initialConfig,
  apiAdapter,
  onClose,
  onApplied,
  onSaved,
}: CoverGeneratorModalProps) {
  const { toast, confirm } = useFeedback()

  const [config, setConfig] = useState<CoverGeneratorConfigResponse | null>(initialConfig ?? null)
  const [loadingConfig, setLoadingConfig] = useState(!initialConfig)
  const [loadError, setLoadError] = useState('')

  const [draft, setDraft] = useState<CoverDraft | null>(() => {
    if (!initialConfig) return null
    const found = initialConfig.Targets.find(item => item.TargetKey === targetKey)
    return found ? createCoverDraft(found, initialConfig) : null
  })

  const [randomSeed, setRandomSeed] = useState(1)
  const [previewUrl, setPreviewUrl] = useState<string | null>(null)
  const [previewing, setPreviewing] = useState(false)
  const [previewError, setPreviewError] = useState('')

  const [saving, setSaving] = useState(false)
  const [generating, setGenerating] = useState(false)
  const [actionError, setActionError] = useState('')

  const [uploadingFont, setUploadingFont] = useState(false)
  const [deletingFontId, setDeletingFontId] = useState<string | null>(null)
  const [fontError, setFontError] = useState('')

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
    if (initialConfig) {
      const matched = initialConfig.Targets.find(item => item.TargetKey === targetKey)
      if (!matched) {
        void loadConfig()
      }
      return
    }
    void loadConfig()
  }, [initialConfig, targetKey, loadConfig])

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

  async function handleUploadFont(file: File) {
    const validation = validateFontFile(file)
    if (!validation.ok) {
      setFontError(validation.error)
      return
    }
    setFontError('')
    setUploadingFont(true)
    try {
      const uploaded = await apiAdapter.uploadFont(file)
      if (!mountedRef.current) return
      setConfig(current =>
        current
          ? {
              ...current,
              Fonts: [...current.Fonts.filter(item => item.Id !== uploaded.Id), uploaded],
            }
          : current,
      )
      setDraft(current => {
        if (!current) return current
        return uploaded.IsLatinOnly
          ? { ...current, englishFont: uploaded.Id }
          : { ...current, font: uploaded.Id }
      })
      toast.success(`已上传自定义字体「${uploaded.Name}」`)
    } catch (err) {
      if (!mountedRef.current) return
      setFontError(err instanceof Error ? err.message : '字体上传失败')
    } finally {
      if (mountedRef.current) {
        setUploadingFont(false)
      }
    }
  }

  async function handleDeleteFont(font: CoverFontInfo) {
    const ok = await confirm({
      title: `删除自定义字体「${font.Name}」`,
      description: '删除后，正在使用该字体的配置将自动回退到默认字体。',
      confirmLabel: '删除字体',
      danger: true,
    })
    if (!ok) return

    setFontError('')
    setDeletingFontId(font.Id)
    try {
      await apiAdapter.deleteFont(font.Id)
      const refreshed = await apiAdapter.getConfig()
      if (!mountedRef.current) return
      setConfig(refreshed)
      setDraft(prevDraft => {
        if (!prevDraft) return prevDraft
        return {
          ...prevDraft,
          font: prevDraft.font === font.Id ? refreshed.DefaultFont : prevDraft.font,
          englishFont:
            prevDraft.englishFont === font.Id ? refreshed.DefaultEnglishFont : prevDraft.englishFont,
        }
      })
      toast.success(`已删除自定义字体「${font.Name}」`)
    } catch (err) {
      if (!mountedRef.current) return
      setFontError(err instanceof Error ? err.message : '删除字体失败')
    } finally {
      if (mountedRef.current) {
        setDeletingFontId(null)
      }
    }
  }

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
    if (updated && mountedRef.current) {
      setConfig(updated)
    }
    return updated ?? undefined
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
                    onUploadFont={file => void handleUploadFont(file)}
                    onDeleteFont={font => void handleDeleteFont(font)}
                    disabled={busy}
                    uploading={uploadingFont}
                    deletingFontId={deletingFontId}
                    uploadError={fontError}
                  />
                </div>

                <div className="rounded-xl border border-line bg-canvas/40 p-4 space-y-4">
                  <div className="text-[13px] font-semibold text-ink">选图策略与背景色调</div>

                  <Field label="选图策略">
                    <div className="grid grid-cols-3 gap-2">
                      {COVER_SELECTION_MODES.map(mode => {
                        const Icon = SELECTION_MODE_ICONS[mode.value]
                        const active = draft.selectionMode === mode.value
                        return (
                          <button
                            key={mode.value}
                            type="button"
                            disabled={busy}
                            onClick={() => updateDraft({ selectionMode: mode.value })}
                            className={cn(
                              'flex h-9 items-center justify-center gap-1.5 rounded-lg border px-2 text-xs font-medium transition-colors',
                              active
                                ? 'border-accent bg-accent-soft text-accent font-semibold'
                                : 'border-line bg-surface text-ink-muted hover:border-line-strong hover:text-ink',
                            )}
                          >
                            <Icon className="h-3.5 w-3.5 shrink-0" />
                            <span className="truncate">{mode.label}</span>
                          </button>
                        )
                      })}
                    </div>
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

export function BatchCoverGeneratorModal({
  initialConfig,
  apiAdapter,
  onClose,
  onCompleted,
  onSaved,
  onCustomizeTarget,
}: BatchCoverGeneratorModalProps) {
  const { toast, confirm } = useFeedback()

  const [config, setConfig] = useState<CoverGeneratorConfigResponse | null>(initialConfig ?? null)
  const [loading, setLoading] = useState(!initialConfig)
  const [error, setError] = useState('')

  const [defaultTemplate, setDefaultTemplate] = useState<CoverTemplate>(
    initialConfig?.DefaultTemplate ?? 'diagonal_collage',
  )
  const [defaultFont, setDefaultFont] = useState(initialConfig?.DefaultFont ?? '')
  const [defaultEnglishFont, setDefaultEnglishFont] = useState(
    initialConfig?.DefaultEnglishFont ?? '',
  )
  const [defaultFontScale, setDefaultFontScale] = useState<CoverFontScale>(
    initialConfig?.DefaultFontScale ?? 'standard',
  )
  const [defaultSelectionMode, setDefaultSelectionMode] = useState<CoverSelectionMode>(
    initialConfig?.DefaultSelectionMode ?? 'top_rated',
  )
  const [defaultColorMode, setDefaultColorMode] = useState<CoverColorMode>(
    initialConfig?.DefaultColorMode ?? 'auto_palette',
  )
  const [defaultBgColor, setDefaultBgColor] = useState(
    initialConfig?.DefaultBgColor ?? DEFAULT_COVER_BG_COLOR,
  )
  const [defaultOutputFormat, setDefaultOutputFormat] = useState<CoverImageFormat>(
    initialConfig?.DefaultOutputFormat ?? 'jpeg',
  )
  const [respectManualCovers, setRespectManualCovers] = useState(
    initialConfig?.RespectManualCovers ?? true,
  )
  const [forceOverwriteManual, setForceOverwriteManual] = useState(false)

  const [selectedKeys, setSelectedKeys] = useState<string[]>(() =>
    (initialConfig?.Targets ?? [])
      .filter(target => !target.Config.Excluded)
      .map(target => target.TargetKey),
  )

  const [savingDefaults, setSavingDefaults] = useState(false)
  const [runningBatch, setRunningBatch] = useState(false)
  const [batchResult, setBatchResult] = useState<CoverBatchGenerateResponse | null>(null)

  const [uploadingFont, setUploadingFont] = useState(false)
  const [deletingFontId, setDeletingFontId] = useState<string | null>(null)
  const [fontError, setFontError] = useState('')

  const mountedRef = useRef(true)

  useEffect(() => {
    mountedRef.current = true
    return () => {
      mountedRef.current = false
    }
  }, [])

  const applyLoadedConfig = useCallback((fresh: CoverGeneratorConfigResponse, resetSelection: boolean) => {
    setConfig(fresh)
    setDefaultTemplate(fresh.DefaultTemplate)
    setDefaultFont(fresh.DefaultFont)
    setDefaultEnglishFont(fresh.DefaultEnglishFont)
    setDefaultFontScale(fresh.DefaultFontScale ?? 'standard')
    setDefaultSelectionMode(fresh.DefaultSelectionMode)
    setDefaultColorMode(fresh.DefaultColorMode)
    setDefaultBgColor(fresh.DefaultBgColor || DEFAULT_COVER_BG_COLOR)
    setDefaultOutputFormat(fresh.DefaultOutputFormat)
    setRespectManualCovers(fresh.RespectManualCovers)
    if (resetSelection) {
      setSelectedKeys(
        fresh.Targets.filter(target => !target.Config.Excluded).map(target => target.TargetKey),
      )
    } else {
      const validKeys = new Set(fresh.Targets.map(target => target.TargetKey))
      setSelectedKeys(current => current.filter(key => validKeys.has(key)))
    }
  }, [])

  const loadConfig = useCallback(
    async (resetSelection: boolean) => {
      setLoading(true)
      setError('')
      try {
        const fresh = await apiAdapter.getConfig()
        if (!mountedRef.current) return
        applyLoadedConfig(fresh, resetSelection)
      } catch (err) {
        if (!mountedRef.current) return
        setError(err instanceof Error ? err.message : '加载批量封面配置失败')
      } finally {
        if (mountedRef.current) {
          setLoading(false)
        }
      }
    },
    [apiAdapter, applyLoadedConfig],
  )

  useEffect(() => {
    if (initialConfig) return
    void loadConfig(true)
  }, [initialConfig, loadConfig])

  const targets = useMemo(() => config?.Targets ?? [], [config])
  const grouped = useMemo(() => groupCoverTargets(targets), [targets])
  const selectedKeySet = useMemo(() => new Set(selectedKeys), [selectedKeys])
  const selectedTargets = useMemo(
    () => targets.filter(target => selectedKeySet.has(target.TargetKey)),
    [targets, selectedKeySet],
  )

  const eligibility = useMemo(
    () => countEligibleBatchTargets(selectedTargets, respectManualCovers, forceOverwriteManual),
    [selectedTargets, respectManualCovers, forceOverwriteManual],
  )

  const defaultsDirty = useMemo(() => {
    if (!config) return false
    return (
      defaultTemplate !== config.DefaultTemplate ||
      defaultFont !== config.DefaultFont ||
      defaultEnglishFont !== config.DefaultEnglishFont ||
      defaultFontScale !== (config.DefaultFontScale ?? 'standard') ||
      defaultSelectionMode !== config.DefaultSelectionMode ||
      defaultColorMode !== config.DefaultColorMode ||
      (normalizeHexColor(defaultBgColor) ?? defaultBgColor) !==
        (normalizeHexColor(config.DefaultBgColor) ?? config.DefaultBgColor) ||
      defaultOutputFormat !== config.DefaultOutputFormat ||
      respectManualCovers !== config.RespectManualCovers
    )
  }, [
    config,
    defaultTemplate,
    defaultFont,
    defaultEnglishFont,
    defaultFontScale,
    defaultSelectionMode,
    defaultColorMode,
    defaultBgColor,
    defaultOutputFormat,
    respectManualCovers,
  ])

  function toggleTarget(targetKey: string) {
    setSelectedKeys(current =>
      current.includes(targetKey)
        ? current.filter(key => key !== targetKey)
        : [...current, targetKey],
    )
  }

  function selectEligibleOnly() {
    const summary = countEligibleBatchTargets(targets, respectManualCovers, forceOverwriteManual)
    setSelectedKeys(summary.eligibleTargetKeys)
  }

  function selectAllNonExcluded() {
    setSelectedKeys(targets.filter(item => !item.Config.Excluded).map(item => item.TargetKey))
  }

  function clearSelection() {
    setSelectedKeys([])
  }

  async function saveGlobalDefaults(): Promise<CoverGeneratorConfigResponse | undefined> {
    let normalizedColor = normalizeHexColor(defaultBgColor) ?? DEFAULT_COVER_BG_COLOR
    if (defaultColorMode === 'custom') {
      const checked = validateHexColor(defaultBgColor)
      if (!checked.ok) {
        throw new Error(checked.error)
      }
      normalizedColor = checked.value
    }

    const updated = await apiAdapter.saveConfig({
      DefaultTemplate: defaultTemplate,
      DefaultFont: defaultFont,
      DefaultEnglishFont: defaultEnglishFont,
      DefaultFontScale: defaultFontScale,
      DefaultSelectionMode: defaultSelectionMode,
      DefaultColorMode: defaultColorMode,
      DefaultBgColor: normalizedColor,
      DefaultOutputFormat: defaultOutputFormat,
      RespectManualCovers: respectManualCovers,
    })
    if (updated && mountedRef.current) {
      applyLoadedConfig(updated, false)
    }
    return updated ?? undefined
  }

  async function handleSaveDefaults() {
    setSavingDefaults(true)
    setError('')
    try {
      const updated = await saveGlobalDefaults()
      if (!mountedRef.current) return
      toast.success('全局封面默认配置已保存')
      onSaved?.(updated)
    } catch (err) {
      if (!mountedRef.current) return
      setError(err instanceof Error ? err.message : '保存全局默认配置失败')
    } finally {
      if (mountedRef.current) {
        setSavingDefaults(false)
      }
    }
  }

  async function handleRunBatch() {
    if (selectedKeys.length === 0) {
      setError('请至少选择一个媒体库或合集')
      return
    }
    setRunningBatch(true)
    setError('')
    setBatchResult(null)
    try {
      if (defaultsDirty) {
        const updated = await saveGlobalDefaults()
        onSaved?.(updated)
      }
      const result = await apiAdapter.generateBatch({
        TargetKeys: selectedKeys,
        Force: forceOverwriteManual,
      })
      if (!mountedRef.current) return
      setBatchResult(result)
      const summary = formatBatchResultSummary(result)
      if (result.Failed > 0) {
        toast.info(`批量封面生成完成：${summary}`)
      } else {
        toast.success(`批量封面生成完成：${summary}`)
      }
      onCompleted?.(result)
      // Reload config so thumbnails and status pills reflect the newly generated covers.
      const fresh = await apiAdapter.getConfig().catch(() => null)
      if (fresh && mountedRef.current) {
        applyLoadedConfig(fresh, false)
      }
    } catch (err) {
      if (!mountedRef.current) return
      setError(err instanceof Error ? err.message : '批量生成封面失败')
    } finally {
      if (mountedRef.current) {
        setRunningBatch(false)
      }
    }
  }

  async function handleUploadFont(file: File) {
    const validation = validateFontFile(file)
    if (!validation.ok) {
      setFontError(validation.error)
      return
    }
    setFontError('')
    setUploadingFont(true)
    try {
      const uploaded = await apiAdapter.uploadFont(file)
      if (!mountedRef.current) return
      setConfig(current =>
        current
          ? {
              ...current,
              Fonts: [...current.Fonts.filter(item => item.Id !== uploaded.Id), uploaded],
            }
          : current,
      )
      if (uploaded.IsLatinOnly) {
        setDefaultEnglishFont(uploaded.Id)
      } else {
        setDefaultFont(uploaded.Id)
      }
      toast.success(`已上传自定义字体「${uploaded.Name}」`)
    } catch (err) {
      if (!mountedRef.current) return
      setFontError(err instanceof Error ? err.message : '字体上传失败')
    } finally {
      if (mountedRef.current) {
        setUploadingFont(false)
      }
    }
  }

  async function handleDeleteFont(font: CoverFontInfo) {
    const ok = await confirm({
      title: `删除自定义字体「${font.Name}」`,
      description: '删除后，正在使用该字体的配置将自动回退到默认字体。',
      confirmLabel: '删除字体',
      danger: true,
    })
    if (!ok) return

    setFontError('')
    setDeletingFontId(font.Id)
    try {
      await apiAdapter.deleteFont(font.Id)
      const refreshed = await apiAdapter.getConfig()
      if (!mountedRef.current) return
      setConfig(refreshed)
      if (defaultFont === font.Id) setDefaultFont(refreshed.DefaultFont)
      if (defaultEnglishFont === font.Id) setDefaultEnglishFont(refreshed.DefaultEnglishFont)
      toast.success(`已删除自定义字体「${font.Name}」`)
    } catch (err) {
      if (!mountedRef.current) return
      setFontError(err instanceof Error ? err.message : '删除字体失败')
    } finally {
      if (mountedRef.current) {
        setDeletingFontId(null)
      }
    }
  }

  const busy = savingDefaults || runningBatch

  const targetGroups: Array<{
    id: string
    title: string
    icon: typeof Folder
    items: CoverTargetSummaryDto[]
  }> = [
    { id: 'physical', title: '物理媒体库', icon: Folder, items: grouped.physicalLibraries },
    { id: 'virtual', title: '虚拟媒体库', icon: Sparkles, items: grouped.virtualLibraries },
    { id: 'collections', title: '合集', icon: Layers, items: grouped.collections },
  ]

  return (
    <Dialog open onOpenChange={open => { if (!open && !busy) onClose() }}>
      <DialogContent className="w-[min(980px,calc(100vw-32px))] h-[min(780px,90vh)] p-0 flex flex-col overflow-hidden">
        <div className="px-6 pt-5 pb-4 border-b border-line shrink-0 flex items-center justify-between gap-3 pr-14">
          <DialogHeader className="mb-0 pr-0">
            <DialogTitle className="flex items-center gap-2">
              <WandSparkles className="h-4 w-4 text-accent shrink-0" />
              <span>批量封面管理</span>
              {config && <Badge>{targets.length} 个目标</Badge>}
            </DialogTitle>
          </DialogHeader>
          <Button
            variant="ghost"
            size="sm"
            disabled={loading || busy}
            onClick={() => void loadConfig(false)}
          >
            <RefreshCw className={cn('h-3.5 w-3.5', loading && 'animate-spin')} />
            刷新
          </Button>
        </div>

        {loading && !config ? (
          <div className="flex-1 flex items-center justify-center">
            <LoadingState label="正在加载封面配置与目标列表..." />
          </div>
        ) : !config ? (
          <div className="flex-1 p-6 space-y-4">
            <AlertBanner tone="error">{error || '无法加载批量封面配置'}</AlertBanner>
            <div className="flex justify-end gap-2">
              <Button variant="secondary" onClick={() => void loadConfig(true)}>
                重试
              </Button>
              <Button variant="ghost" onClick={onClose}>
                关闭
              </Button>
            </div>
          </div>
        ) : (
          <>
            <div className="flex-1 min-h-0 overflow-y-auto px-6 py-5 space-y-5">
              {error && (
                <AlertBanner tone="error" className="mb-0">
                  {error}
                </AlertBanner>
              )}

              {batchResult && (
                <div className="rounded-xl border border-accent/25 bg-accent-soft/45 p-4 space-y-3">
                  <div className="flex flex-wrap items-center justify-between gap-2">
                    <div className="flex items-center gap-2 text-[13px] font-semibold text-ink">
                      <CheckCircle2 className="h-4 w-4 text-success shrink-0" />
                      <span>批量生成结果</span>
                    </div>
                    <div className="text-xs font-semibold text-ink tabular-nums">
                      {formatBatchResultSummary(batchResult)}
                    </div>
                  </div>

                  {batchResult.Results.length > 0 && (
                    <div className="max-h-44 overflow-y-auto divide-y divide-line rounded-lg border border-line bg-surface">
                      {batchResult.Results.map(item => (
                        <div
                          key={item.TargetKey}
                          className="flex items-center justify-between gap-3 px-3 py-2 text-xs"
                        >
                          <div className="flex items-center gap-2 min-w-0">
                            {item.Status === 'generated' ? (
                              <CheckCircle2 className="h-3.5 w-3.5 text-success shrink-0" />
                            ) : item.Status === 'failed' ? (
                              <XCircle className="h-3.5 w-3.5 text-danger shrink-0" />
                            ) : (
                              <SkipForward className="h-3.5 w-3.5 text-ink-faint shrink-0" />
                            )}
                            <span className="font-medium text-ink truncate">{item.Name}</span>
                            {item.Error && (
                              <span className="text-danger truncate">{item.Error}</span>
                            )}
                          </div>
                          <Badge
                            tone={
                              item.Status === 'generated'
                                ? 'success'
                                : item.Status === 'failed'
                                  ? 'danger'
                                  : item.Status === 'skipped_manual'
                                    ? 'warning'
                                    : 'neutral'
                            }
                            className="shrink-0"
                          >
                            {item.Status === 'generated'
                              ? '已生成'
                              : item.Status === 'skipped_manual'
                                ? '跳过手动'
                                : item.Status === 'skipped_excluded'
                                  ? '已排除'
                                  : '失败'}
                          </Badge>
                        </div>
                      ))}
                    </div>
                  )}
                </div>
              )}

              {/* 全局默认策略 */}
              <div className="rounded-xl border border-line bg-canvas/40 p-4 space-y-4">
                <div className="flex flex-wrap items-center justify-between gap-2">
                  <div className="flex items-center gap-2 text-[13px] font-semibold text-ink">
                    <SlidersHorizontal className="h-4 w-4 text-accent" />
                    <span>全局默认样式与策略</span>
                  </div>
                  {defaultsDirty && (
                    <Badge tone="warning">有未保存的默认更改</Badge>
                  )}
                </div>

                <Field label="默认封面模板">
                  <TemplateSelectorGrid
                    value={defaultTemplate}
                    onChange={setDefaultTemplate}
                    disabled={busy}
                    compact
                  />
                </Field>

                <FontControls
                  fonts={config.Fonts}
                  chineseFont={defaultFont}
                  englishFont={defaultEnglishFont}
                  fontScale={defaultFontScale}
                  onChineseFontChange={setDefaultFont}
                  onEnglishFontChange={setDefaultEnglishFont}
                  onFontScaleChange={setDefaultFontScale}
                  onUploadFont={file => void handleUploadFont(file)}
                  onDeleteFont={font => void handleDeleteFont(font)}
                  disabled={busy}
                  uploading={uploadingFont}
                  deletingFontId={deletingFontId}
                  uploadError={fontError}
                />

                <div className="grid grid-cols-1 md:grid-cols-2 gap-4">
                  <Field label="默认选图策略">
                    <div className="grid grid-cols-3 gap-2">
                      {COVER_SELECTION_MODES.map(mode => {
                        const Icon = SELECTION_MODE_ICONS[mode.value]
                        const active = defaultSelectionMode === mode.value
                        return (
                          <button
                            key={mode.value}
                            type="button"
                            disabled={busy}
                            onClick={() => setDefaultSelectionMode(mode.value)}
                            className={cn(
                              'flex h-9 items-center justify-center gap-1.5 rounded-lg border px-2 text-xs font-medium transition-colors',
                              active
                                ? 'border-accent bg-accent-soft text-accent font-semibold'
                                : 'border-line bg-surface text-ink-muted hover:border-line-strong hover:text-ink',
                            )}
                          >
                            <Icon className="h-3.5 w-3.5 shrink-0" />
                            <span className="truncate">{mode.label}</span>
                          </button>
                        )
                      })}
                    </div>
                  </Field>

                  <Field label="默认输出格式">
                    <div className="grid grid-cols-2 gap-2">
                      {COVER_IMAGE_FORMATS.map(fmt => {
                        const active = defaultOutputFormat === fmt.value
                        return (
                          <button
                            key={fmt.value}
                            type="button"
                            disabled={busy}
                            onClick={() => setDefaultOutputFormat(fmt.value)}
                            className={cn(
                              'flex h-9 items-center justify-center gap-1.5 rounded-lg border px-2.5 text-xs font-medium transition-colors',
                              active
                                ? 'border-accent bg-accent-soft text-accent font-semibold'
                                : 'border-line bg-surface text-ink-muted hover:border-line-strong hover:text-ink',
                            )}
                          >
                            <span>{fmt.label}</span>
                          </button>
                        )
                      })}
                    </div>
                  </Field>
                </div>

                <Field label="默认背景色调">
                  <ColorControls
                    colorMode={defaultColorMode}
                    bgColor={defaultBgColor}
                    onColorModeChange={setDefaultColorMode}
                    onBgColorChange={setDefaultBgColor}
                    disabled={busy}
                  />
                </Field>

                <div className="rounded-lg border border-line bg-surface px-3.5 py-2.5">
                  <SwitchRow
                    label="保护手动上传的封面"
                    hint="开启后，定时任务与常规批量生成将跳过已手动设置封面的媒体库和合集"
                    checked={respectManualCovers}
                    onCheckedChange={setRespectManualCovers}
                    disabled={busy}
                  />
                </div>
              </div>

              {/* 目标列表（物理媒体库 / 虚拟媒体库 / 合集） */}
              <div className="rounded-xl border border-line bg-canvas/40 p-4 space-y-4">
                <div className="flex flex-wrap items-center justify-between gap-2">
                  <div>
                    <div className="text-[13px] font-semibold text-ink">选择生成目标</div>
                    <div className="text-xs text-ink-muted tabular-nums">
                      已选 <span className="font-semibold text-ink">{eligibility.total}</span> 项 · 预计生成{' '}
                      <span className="font-semibold text-success">{eligibility.eligible}</span>
                      {eligibility.skippedManual > 0 && (
                        <>
                          {' '}· 跳过手动 <span className="font-semibold text-warning">{eligibility.skippedManual}</span>
                        </>
                      )}
                      {eligibility.skippedExcluded > 0 && (
                        <>
                          {' '}· 跳过排除 <span className="font-semibold text-ink-faint">{eligibility.skippedExcluded}</span>
                        </>
                      )}
                    </div>
                  </div>
                  <div className="flex flex-wrap items-center gap-1.5">
                    <Button variant="ghost" size="sm" disabled={busy} onClick={selectEligibleOnly}>
                      全选可生成
                    </Button>
                    <Button variant="ghost" size="sm" disabled={busy} onClick={selectAllNonExcluded}>
                      全选未排除
                    </Button>
                    <Button variant="ghost" size="sm" disabled={busy} onClick={clearSelection}>
                      清空
                    </Button>
                  </div>
                </div>

                {respectManualCovers && (
                  <label className="flex items-center gap-2.5 rounded-lg border border-line bg-surface px-3 py-2 text-xs text-ink-muted cursor-pointer select-none">
                    <input
                      type="checkbox"
                      checked={forceOverwriteManual}
                      disabled={busy}
                      onChange={event => setForceOverwriteManual(event.target.checked)}
                      className="h-3.5 w-3.5 rounded accent-sky-600"
                    />
                    <span>
                      本次强制覆盖手动封面（仅影响本次批量执行，不修改全局保护开关；已排除项目仍会跳过）
                    </span>
                  </label>
                )}

                {targets.length === 0 ? (
                  <div className="rounded-lg border border-line bg-surface py-10 text-center text-xs text-ink-faint">
                    暂无可生成封面的媒体库或合集
                  </div>
                ) : (
                  <div className="space-y-4">
                    {targetGroups.map(group => {
                      if (group.items.length === 0) return null
                      const GroupIcon = group.icon
                      return (
                        <div key={group.id} className="space-y-2">
                          <div className="flex items-center gap-1.5 text-xs font-semibold text-ink-muted">
                            <GroupIcon className="h-3.5 w-3.5 text-accent" />
                            <span>{group.title}</span>
                            <span className="text-ink-faint tabular-nums">({group.items.length})</span>
                          </div>
                          <div className="divide-y divide-line overflow-hidden rounded-xl border border-line bg-surface">
                            {group.items.map(target => {
                              const checked = selectedKeySet.has(target.TargetKey)
                              const badge = formatTargetBadge(target)
                              const effectiveAspect =
                                target.Config.AspectRatio ?? target.DefaultAspectRatio
                              const effectiveTemplate =
                                target.Config.Template ?? defaultTemplate
                              const thumbSrc = target.HasPrimaryImage
                                ? itemImageUrl(target.Id, 'Primary', {
                                    tag: target.CurrentImageTag,
                                    maxWidth: 160,
                                    quality: 80,
                                  })
                                : null

                              return (
                                <div
                                  key={target.TargetKey}
                                  className={cn(
                                    'flex items-center gap-3 px-3.5 py-2.5 transition-colors',
                                    checked ? 'bg-accent-soft/25' : 'hover:bg-subtle/45',
                                  )}
                                >
                                  <input
                                    type="checkbox"
                                    aria-label={`选择 ${target.Name}`}
                                    checked={checked}
                                    disabled={busy}
                                    onChange={() => toggleTarget(target.TargetKey)}
                                    className="h-4 w-4 shrink-0 rounded accent-sky-600 cursor-pointer"
                                  />

                                  <div
                                    className={cn(
                                      'shrink-0 overflow-hidden rounded-md border border-line bg-subtle flex items-center justify-center',
                                      effectiveAspect === 'portrait_2x3' ? 'h-12 w-8' : 'h-10 w-[72px]',
                                    )}
                                  >
                                    <SafeImage
                                      src={thumbSrc}
                                      alt={target.Name}
                                      className="h-full w-full object-cover"
                                      fallback={<GroupIcon className="h-4 w-4 text-ink-faint" />}
                                    />
                                  </div>

                                  <div
                                    className="min-w-0 flex-1 cursor-pointer"
                                    onClick={() => {
                                      if (!busy) toggleTarget(target.TargetKey)
                                    }}
                                  >
                                    <div className="flex items-center gap-2 min-w-0">
                                      <span className="text-[13px] font-medium text-ink truncate">
                                        {target.Name}
                                      </span>
                                      <Badge tone={badge.tone} className="shrink-0">
                                        {badge.label}
                                      </Badge>
                                    </div>
                                    <div className="mt-0.5 flex flex-wrap items-center gap-x-2 gap-y-0.5 text-[11.5px] text-ink-faint">
                                      <span>{getTemplateMeta(effectiveTemplate).name}</span>
                                      <span>·</span>
                                      <span>
                                        {effectiveAspect === 'portrait_2x3' ? '2:3 竖版' : '16:9 横版'}
                                      </span>
                                      {target.Config.LastGeneratedAt && (
                                        <>
                                          <span>·</span>
                                          <span className="tabular-nums">
                                            更新于 {formatDateTime(target.Config.LastGeneratedAt)}
                                          </span>
                                        </>
                                      )}
                                    </div>
                                  </div>

                                  {onCustomizeTarget && (
                                    <Button
                                      variant="ghost"
                                      size="sm"
                                      disabled={busy}
                                      onClick={() => onCustomizeTarget(target.TargetKey)}
                                    >
                                      自定义
                                    </Button>
                                  )}
                                </div>
                              )
                            })}
                          </div>
                        </div>
                      )
                    })}
                  </div>
                )}
              </div>
            </div>

            <DialogFooter className="mt-0 border-t border-line bg-surface px-6 py-3.5 shrink-0 flex-wrap justify-between gap-2">
              <Button variant="ghost" disabled={busy} onClick={onClose}>
                关闭
              </Button>
              <div className="flex flex-wrap items-center gap-2">
                <Button
                  variant="secondary"
                  disabled={busy}
                  onClick={() => void handleSaveDefaults()}
                >
                  {savingDefaults ? (
                    <LoaderCircle className="h-4 w-4 animate-spin" />
                  ) : (
                    <Save className="h-4 w-4" />
                  )}
                  {savingDefaults ? '保存中...' : '保存全局默认'}
                </Button>
                <Button
                  variant="primary"
                  disabled={busy || selectedKeys.length === 0}
                  onClick={() => void handleRunBatch()}
                >
                  {runningBatch ? (
                    <LoaderCircle className="h-4 w-4 animate-spin" />
                  ) : (
                    <WandSparkles className="h-4 w-4" />
                  )}
                  {runningBatch
                    ? '正在批量生成...'
                    : eligibility.eligible > 0
                      ? `一键批量生成封面（${eligibility.eligible}）`
                      : '一键批量生成封面'}
                </Button>
              </div>
            </DialogFooter>
          </>
        )}
      </DialogContent>
    </Dialog>
  )
}

export default CoverGeneratorModal
