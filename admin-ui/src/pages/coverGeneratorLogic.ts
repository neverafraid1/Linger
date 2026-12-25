export type CoverTemplate = 'diagonal_collage' | 'layered_fan' | 'hero_backdrop' | 'grid_collage'
export type CoverAspectRatio = 'landscape_16x9' | 'portrait_2x3'
export type CoverSelectionMode = 'top_rated' | 'recently_added' | 'random'
export type CoverColorMode = 'auto_palette' | 'custom'
export type CoverImageFormat = 'jpeg' | 'webp'
export type CoverTargetKind = 'library' | 'collection'

export type CoverFontInfo = {
  Id: string
  Name: string
  IsCustom: boolean
  IsLatinOnly: boolean
  Available: boolean
  FileName?: string | null
}

export type CoverTargetConfigDto = {
  Template?: CoverTemplate | null
  AspectRatio?: CoverAspectRatio | null
  Title?: string | null
  Subtitle?: string | null
  Font?: string | null
  EnglishFont?: string | null
  SelectionMode?: CoverSelectionMode | null
  ColorMode?: CoverColorMode | null
  BgColor?: string | null
  PinnedItemIds: string[]
  ExcludedItemIds: string[]
  LastGeneratedTag?: string | null
  LastGeneratedAt?: string | null
  Excluded: boolean
}

export type CoverTargetSummaryDto = {
  TargetKey: string // "library:12" | "collection:45"
  Kind: CoverTargetKind
  Id: string
  Name: string
  CollectionType?: string | null
  IsVirtual: boolean
  DefaultAspectRatio: CoverAspectRatio
  DefaultSubtitle: string
  HasPrimaryImage: boolean
  IsGeneratedCover: boolean
  HasManualCover: boolean
  CurrentImageTag?: string | null
  Config: CoverTargetConfigDto
}

export type CoverGeneratorConfigResponse = {
  DefaultTemplate: CoverTemplate
  DefaultFont: string
  DefaultEnglishFont: string
  DefaultSelectionMode: CoverSelectionMode
  DefaultColorMode: CoverColorMode
  DefaultBgColor: string
  DefaultOutputFormat: CoverImageFormat
  RespectManualCovers: boolean
  ExcludedTargetKeys: string[]
  Fonts: CoverFontInfo[]
  Targets: CoverTargetSummaryDto[]
}

export type CoverPreviewPayload = {
  TargetKey: string
  Template?: CoverTemplate
  AspectRatio?: CoverAspectRatio
  Title?: string
  Subtitle?: string
  Font?: string
  EnglishFont?: string
  SelectionMode?: CoverSelectionMode
  ColorMode?: CoverColorMode
  BgColor?: string
  OutputFormat?: CoverImageFormat
  PinnedItemIds?: string[]
  ExcludedItemIds?: string[]
  RandomSeed?: number
}

export type CoverGenerateResponse = {
  TargetKey: string
  ImageTag: string
  Width: number
  Height: number
  PaletteHex: string
}

export type CoverBatchGenerateRequest = {
  TargetKeys?: string[]
  Force?: boolean
}

export type CoverBatchGenerateResultItem = {
  TargetKey: string
  Name: string
  Status: 'generated' | 'skipped_manual' | 'skipped_excluded' | 'failed'
  ImageTag?: string | null
  Error?: string | null
}

export type CoverBatchGenerateResponse = {
  Generated: number
  SkippedManual: number
  SkippedExcluded: number
  Failed: number
  Results: CoverBatchGenerateResultItem[]
}

export type CoverTargetConfigPatch = {
  Template: CoverTemplate
  AspectRatio: CoverAspectRatio
  Title: string | null
  Subtitle: string | null
  Font: string | null
  EnglishFont: string | null
  SelectionMode: CoverSelectionMode
  ColorMode: CoverColorMode
  BgColor: string | null
  PinnedItemIds: string[]
  ExcludedItemIds: string[]
  Excluded: boolean
}

export type CoverGeneratorConfigUpdateRequest = {
  DefaultTemplate?: CoverTemplate
  DefaultFont?: string
  DefaultEnglishFont?: string
  DefaultSelectionMode?: CoverSelectionMode
  DefaultColorMode?: CoverColorMode
  DefaultBgColor?: string
  DefaultOutputFormat?: CoverImageFormat
  RespectManualCovers?: boolean
  ExcludedTargetKeys?: string[]
  Targets?: Record<string, CoverTargetConfigPatch>
}

export interface CoverGeneratorApiAdapter {
  getConfig: () => Promise<CoverGeneratorConfigResponse>
  saveConfig: (patch: CoverGeneratorConfigUpdateRequest) => Promise<CoverGeneratorConfigResponse | void>
  previewCover: (payload: CoverPreviewPayload, signal?: AbortSignal) => Promise<Blob>
  generateCover: (payload: CoverPreviewPayload & { SaveConfig?: boolean }) => Promise<CoverGenerateResponse>
  generateBatch: (request: CoverBatchGenerateRequest) => Promise<CoverBatchGenerateResponse>
  uploadFont: (file: File) => Promise<CoverFontInfo>
  deleteFont: (fontId: string) => Promise<void>
}

export interface CoverTemplateMeta {
  id: CoverTemplate
  name: string
  description: string
  recommendedAspectRatio: CoverAspectRatio
  recommendedAspectLabel: string
}

export interface CoverSelectionModeMeta {
  value: CoverSelectionMode
  label: string
  description: string
}

export interface CoverColorPreset {
  name: string
  hex: string
}

export interface CoverAspectRatioMeta {
  value: CoverAspectRatio
  label: string
  shortLabel: string
  dimensions: string
}

export interface CoverImageFormatMeta {
  value: CoverImageFormat
  label: string
  description: string
}

export interface CoverDraft {
  targetKey: string
  kind: CoverTargetKind
  template: CoverTemplate
  aspectRatio: CoverAspectRatio
  title: string
  subtitle: string
  font: string
  englishFont: string
  selectionMode: CoverSelectionMode
  colorMode: CoverColorMode
  bgColor: string
  outputFormat: CoverImageFormat
  pinnedItemIds: string[]
  excludedItemIds: string[]
  excluded: boolean
}

export type CoverTargetBadgeTone = 'success' | 'warning' | 'neutral'

export interface CoverTargetBadge {
  label: '自动封面' | '手动封面' | '暂无封面' | '已排除'
  tone: CoverTargetBadgeTone
}

export interface BatchEligibilitySummary {
  total: number
  eligible: number
  skippedManual: number
  skippedExcluded: number
  eligibleTargetKeys: string[]
}

export interface GroupedCoverTargets {
  physicalLibraries: CoverTargetSummaryDto[]
  virtualLibraries: CoverTargetSummaryDto[]
  collections: CoverTargetSummaryDto[]
}

export const DEFAULT_COVER_BG_COLOR = '#182235'
export const MAX_FONT_FILE_BYTES = 25 * 1024 * 1024
export const ALLOWED_FONT_EXTENSIONS = ['.ttf', '.otf', '.ttc'] as const

export const COVER_TEMPLATES: readonly CoverTemplateMeta[] = [
  {
    id: 'diagonal_collage',
    name: '斜向海报墙',
    description: '倾斜多图海报矩阵铺满画面，左侧渐变聚焦中英标题',
    recommendedAspectRatio: 'landscape_16x9',
    recommendedAspectLabel: '推荐 16:9',
  },
  {
    id: 'layered_fan',
    name: '扇形叠卡',
    description: '精选多张海报呈立体扇形错落叠放，层次感突出',
    recommendedAspectRatio: 'landscape_16x9',
    recommendedAspectLabel: '推荐 16:9',
  },
  {
    id: 'hero_backdrop',
    name: '电影感大片',
    description: '单张代表作剧照或海报做氛围底图，暗角衬托醒目标题',
    recommendedAspectRatio: 'landscape_16x9',
    recommendedAspectLabel: '推荐 16:9',
  },
  {
    id: 'grid_collage',
    name: '经典网格拼图',
    description: '规整多格海报拼贴，清晰展示作品阵容，适配竖版合集',
    recommendedAspectRatio: 'portrait_2x3',
    recommendedAspectLabel: '推荐 2:3',
  },
] as const

export const COVER_SELECTION_MODES: readonly CoverSelectionModeMeta[] = [
  {
    value: 'top_rated',
    label: '高分优先',
    description: '优先挑选评分最高的作品海报',
  },
  {
    value: 'recently_added',
    label: '最新入库',
    description: '优先展示最近新增入库的作品海报',
  },
  {
    value: 'random',
    label: '随机精选',
    description: '随机抽取海报组合，随时换一批',
  },
] as const

export const COVER_COLOR_PRESETS: readonly CoverColorPreset[] = [
  { name: '电影深蓝', hex: '#182235' },
  { name: '暗夜绯红', hex: '#2b1420' },
  { name: '翡翠深绿', hex: '#122925' },
  { name: '暖金琥珀', hex: '#2d2113' },
  { name: '紫罗兰暮', hex: '#221733' },
  { name: '高级炭灰', hex: '#1d2026' },
] as const

export const COVER_ASPECT_RATIOS: readonly CoverAspectRatioMeta[] = [
  {
    value: 'landscape_16x9',
    label: '16:9 横版（媒体库推荐）',
    shortLabel: '16:9 横版',
    dimensions: '1920 × 1080',
  },
  {
    value: 'portrait_2x3',
    label: '2:3 竖版（合集推荐）',
    shortLabel: '2:3 竖版',
    dimensions: '1000 × 1500',
  },
] as const

export const COVER_IMAGE_FORMATS: readonly CoverImageFormatMeta[] = [
  {
    value: 'jpeg',
    label: 'JPEG',
    description: '全客户端通用，加载稳定',
  },
  {
    value: 'webp',
    label: 'WebP（无损）',
    description: '无损压缩画质无损，文件体积较大（常规推荐 JPEG）',
  },
] as const

export function defaultAspectRatioForKind(kind: CoverTargetKind): CoverAspectRatio {
  return kind === 'collection' ? 'portrait_2x3' : 'landscape_16x9'
}

export function getTemplateMeta(template: CoverTemplate): CoverTemplateMeta {
  return COVER_TEMPLATES.find(item => item.id === template) ?? COVER_TEMPLATES[0]
}

export function normalizeHexColor(raw: string | null | undefined): string | null {
  if (typeof raw !== 'string') return null
  const trimmed = raw.trim()
  if (!trimmed) return null
  const withoutHash = trimmed.startsWith('#') ? trimmed.slice(1) : trimmed
  if (/^[0-9a-fA-F]{3}$/.test(withoutHash)) {
    const [r, g, b] = withoutHash.toLowerCase()
    return `#${r}${r}${g}${g}${b}${b}`
  }
  if (/^[0-9a-fA-F]{6}$/.test(withoutHash)) {
    return `#${withoutHash.toLowerCase()}`
  }
  return null
}

export function validateHexColor(
  raw: string,
): { ok: true; value: string } | { ok: false; error: string } {
  const normalized = normalizeHexColor(raw)
  if (!normalized) {
    return { ok: false, error: '请输入有效的十六进制颜色值（例如 #182235）' }
  }
  return { ok: true, value: normalized }
}

export function validateFontFile(
  file: { name: string; size: number } | null | undefined,
): { ok: true; extension: (typeof ALLOWED_FONT_EXTENSIONS)[number] } | { ok: false; error: string } {
  if (!file) {
    return { ok: false, error: '请选择字体文件' }
  }

  const trimmedName = file.name.trim()
  const lower = trimmedName.toLowerCase()
  const matchedExt = ALLOWED_FONT_EXTENSIONS.find(ext => lower.endsWith(ext))
  if (!matchedExt || trimmedName.length <= matchedExt.length) {
    return { ok: false, error: '仅支持 .ttf、.otf 或 .ttc 格式的字体文件' }
  }

  if (!Number.isFinite(file.size) || file.size <= 0) {
    return { ok: false, error: '字体文件为空，请重新选择' }
  }

  if (file.size > MAX_FONT_FILE_BYTES) {
    return { ok: false, error: '字体文件大小不能超过 25 MB' }
  }

  return { ok: true, extension: matchedExt }
}

function dedupeIds(ids: readonly string[] | null | undefined): string[] {
  if (!ids || ids.length === 0) return []
  const seen = new Set<string>()
  const result: string[] = []
  for (const raw of ids) {
    const trimmed = raw.trim()
    if (!trimmed || seen.has(trimmed)) continue
    seen.add(trimmed)
    result.push(trimmed)
  }
  return result
}

export function createCoverDraft(
  target: CoverTargetSummaryDto,
  globalConfig: CoverGeneratorConfigResponse,
): CoverDraft {
  const cfg = target.Config
  const fallbackAspect = target.DefaultAspectRatio || defaultAspectRatioForKind(target.Kind)
  const resolvedBg =
    normalizeHexColor(cfg.BgColor) ??
    normalizeHexColor(globalConfig.DefaultBgColor) ??
    DEFAULT_COVER_BG_COLOR

  return {
    targetKey: target.TargetKey,
    kind: target.Kind,
    template: cfg.Template ?? globalConfig.DefaultTemplate,
    aspectRatio: cfg.AspectRatio ?? fallbackAspect,
    title: cfg.Title ?? target.Name,
    subtitle: cfg.Subtitle ?? target.DefaultSubtitle,
    font: cfg.Font ?? globalConfig.DefaultFont,
    englishFont: cfg.EnglishFont ?? globalConfig.DefaultEnglishFont,
    selectionMode: cfg.SelectionMode ?? globalConfig.DefaultSelectionMode,
    colorMode: cfg.ColorMode ?? globalConfig.DefaultColorMode,
    bgColor: resolvedBg,
    outputFormat: globalConfig.DefaultOutputFormat ?? 'jpeg',
    pinnedItemIds: dedupeIds(cfg.PinnedItemIds),
    excludedItemIds: dedupeIds(cfg.ExcludedItemIds),
    excluded: Boolean(cfg.Excluded || globalConfig.ExcludedTargetKeys.includes(target.TargetKey)),
  }
}

export function buildPreviewPayload(
  draft: CoverDraft,
  seed?: number,
): CoverPreviewPayload {
  const payload: CoverPreviewPayload = {
    TargetKey: draft.targetKey,
    Template: draft.template,
    AspectRatio: draft.aspectRatio,
    Title: draft.title.trim(),
    Subtitle: draft.subtitle.trim(),
    SelectionMode: draft.selectionMode,
    ColorMode: draft.colorMode,
    OutputFormat: draft.outputFormat,
    PinnedItemIds: dedupeIds(draft.pinnedItemIds),
    ExcludedItemIds: dedupeIds(draft.excludedItemIds),
  }

  const trimmedFont = draft.font.trim()
  if (trimmedFont) {
    payload.Font = trimmedFont
  }

  const trimmedEnglishFont = draft.englishFont.trim()
  if (trimmedEnglishFont) {
    payload.EnglishFont = trimmedEnglishFont
  }

  if (draft.colorMode === 'custom') {
    const normalizedColor = normalizeHexColor(draft.bgColor)
    if (normalizedColor) {
      payload.BgColor = normalizedColor
    }
  }

  if (typeof seed === 'number' && Number.isFinite(seed)) {
    payload.RandomSeed = Math.max(0, Math.trunc(seed))
  }

  return payload
}

export function buildTargetConfigPatch(draft: CoverDraft): CoverTargetConfigPatch {
  const normalizedColor = draft.colorMode === 'custom' ? normalizeHexColor(draft.bgColor) : null

  return {
    Template: draft.template,
    AspectRatio: draft.aspectRatio,
    Title: draft.title.trim() || null,
    Subtitle: draft.subtitle.trim() || null,
    Font: draft.font.trim() || null,
    EnglishFont: draft.englishFont.trim() || null,
    SelectionMode: draft.selectionMode,
    ColorMode: draft.colorMode,
    BgColor: normalizedColor,
    PinnedItemIds: dedupeIds(draft.pinnedItemIds),
    ExcludedItemIds: dedupeIds(draft.excludedItemIds),
    Excluded: Boolean(draft.excluded),
  }
}

export function updateExcludedTargetKeys(
  currentKeys: readonly string[],
  targetKey: string,
  excluded: boolean,
): string[] {
  const next = dedupeIds(currentKeys).filter(key => key !== targetKey)
  if (excluded && targetKey.trim()) {
    next.push(targetKey.trim())
  }
  return next
}

export function countEligibleBatchTargets(
  targets: readonly CoverTargetSummaryDto[],
  respectManual: boolean,
  force: boolean,
): BatchEligibilitySummary {
  let eligible = 0
  let skippedManual = 0
  let skippedExcluded = 0
  const eligibleTargetKeys: string[] = []

  for (const target of targets) {
    if (target.Config.Excluded) {
      skippedExcluded += 1
      continue
    }
    if (respectManual && !force && target.HasManualCover) {
      skippedManual += 1
      continue
    }
    eligible += 1
    eligibleTargetKeys.push(target.TargetKey)
  }

  return {
    total: targets.length,
    eligible,
    skippedManual,
    skippedExcluded,
    eligibleTargetKeys,
  }
}

export function formatTargetBadge(target: CoverTargetSummaryDto): CoverTargetBadge {
  if (target.Config.Excluded) {
    return { label: '已排除', tone: 'neutral' }
  }
  if (target.HasManualCover) {
    return { label: '手动封面', tone: 'warning' }
  }
  if (target.IsGeneratedCover) {
    return { label: '自动封面', tone: 'success' }
  }
  return { label: '暂无封面', tone: 'neutral' }
}

export function groupCoverTargets(targets: readonly CoverTargetSummaryDto[]): GroupedCoverTargets {
  const physicalLibraries: CoverTargetSummaryDto[] = []
  const virtualLibraries: CoverTargetSummaryDto[] = []
  const collections: CoverTargetSummaryDto[] = []

  for (const target of targets) {
    if (target.Kind === 'collection') {
      collections.push(target)
    } else if (target.IsVirtual) {
      virtualLibraries.push(target)
    } else {
      physicalLibraries.push(target)
    }
  }

  return { physicalLibraries, virtualLibraries, collections }
}

export function getChineseFontOptions(fonts: readonly CoverFontInfo[]): CoverFontInfo[] {
  const cjk = fonts.filter(font => !font.IsLatinOnly)
  return cjk.length > 0 ? cjk : [...fonts]
}

export function getEnglishFontOptions(fonts: readonly CoverFontInfo[]): CoverFontInfo[] {
  const latin = fonts.filter(font => font.IsLatinOnly)
  const others = fonts.filter(font => !font.IsLatinOnly)
  return [...latin, ...others]
}

export function formatFontOptionLabel(font: CoverFontInfo): string {
  const suffixes: string[] = []
  if (font.IsCustom) suffixes.push('自定义')
  if (!font.Available) suffixes.push('不可用')
  return suffixes.length > 0 ? `${font.Name}（${suffixes.join(' · ')}）` : font.Name
}

export function formatBatchResultSummary(result: CoverBatchGenerateResponse): string {
  const parts = [`已生成 ${result.Generated}`, `跳过手动 ${result.SkippedManual}`]
  if (result.SkippedExcluded > 0) {
    parts.push(`跳过排除 ${result.SkippedExcluded}`)
  }
  parts.push(`失败 ${result.Failed}`)
  return parts.join(' · ')
}
