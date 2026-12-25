import type {
  CoverAspectRatioDto,
  CoverBatchGenerateRequest,
  CoverBatchGenerateResponse,
  CoverBatchItemResultDto,
  CoverColorModeDto,
  CoverFontInfoDto,
  CoverFontScaleDto,
  CoverGenerateRequest,
  CoverGenerateResponse,
  CoverGeneratorConfigResponse,
  CoverImageFormatDto,
  CoverPreviewRequest,
  CoverSelectionModeDto,
  CoverTargetConfigDto,
  CoverTargetConfigPatchDto,
  CoverTargetKindDto,
  CoverTargetSummaryDto,
  CoverTemplateDto,
  UpdateCoverGeneratorConfigRequest,
} from '../api/generated'

export type {
  CoverBatchGenerateRequest,
  CoverBatchGenerateResponse,
  CoverFontScaleDto,
  CoverGenerateRequest,
  CoverGenerateResponse,
  CoverGeneratorConfigResponse,
  CoverTargetConfigDto,
  CoverTargetSummaryDto,
}

export type CoverTemplate = CoverTemplateDto
export type CoverAspectRatio = CoverAspectRatioDto
export type CoverFontScale = CoverFontScaleDto
export type CoverSelectionMode = CoverSelectionModeDto
export type CoverColorMode = CoverColorModeDto
export type CoverImageFormat = CoverImageFormatDto
export type CoverTargetKind = CoverTargetKindDto
export type CoverFontInfo = CoverFontInfoDto
export type CoverPreviewPayload = CoverPreviewRequest
export type CoverBatchGenerateResultItem = CoverBatchItemResultDto
export type CoverTargetConfigPatch = CoverTargetConfigPatchDto
export type CoverGeneratorConfigUpdateRequest = UpdateCoverGeneratorConfigRequest

export interface CoverGeneratorApiAdapter {
  getConfig: () => Promise<CoverGeneratorConfigResponse>
  saveConfig: (patch: CoverGeneratorConfigUpdateRequest) => Promise<CoverGeneratorConfigResponse | void>
  previewCover: (payload: CoverPreviewPayload, signal?: AbortSignal) => Promise<Blob>
  generateCover: (payload: CoverGenerateRequest) => Promise<CoverGenerateResponse>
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

export interface CoverFontScaleMeta {
  value: CoverFontScale
  label: string
  hint: string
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
  fontScale: CoverFontScale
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
    name: '流光斜拼',
    description: '多图流光斜向海报阵列辅以立体光影边框，左侧柔光暗场醒目聚焦中英标题',
    recommendedAspectRatio: 'landscape_16x9',
    recommendedAspectLabel: '推荐 16:9',
  },
  {
    id: 'layered_fan',
    name: '立体叠扇',
    description: '精选代表作海报呈立体折扇错落层叠，景深阴影突出主体质感',
    recommendedAspectRatio: 'landscape_16x9',
    recommendedAspectLabel: '推荐 16:9',
  },
  {
    id: 'hero_backdrop',
    name: '巨幕焦点',
    description: '电影级宽幅氛围剧照铺底，搭配精致高光辅卡与巨幕质感大字标题',
    recommendedAspectRatio: 'landscape_16x9',
    recommendedAspectLabel: '推荐 16:9',
  },
  {
    id: 'grid_collage',
    name: '精选画廊',
    description: '画廊级留白边框与高质感多格阵列，清晰呈现作品阵容，尤适竖版合集',
    recommendedAspectRatio: 'portrait_2x3',
    recommendedAspectLabel: '推荐 2:3',
  },
] as const

export const COVER_FONT_SCALES: readonly CoverFontScaleMeta[] = [
  {
    value: 'compact',
    label: '紧凑',
    hint: '适合长标题（5 字以上）',
  },
  {
    value: 'standard',
    label: '标准醒目',
    hint: '默认大字，首页小卡片清晰醒目',
  },
  {
    value: 'large',
    label: '超大巨幕',
    hint: '2–4 字标题极具视觉冲击力',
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
    title: cfg.Title ?? '',
    subtitle: cfg.Subtitle ?? '',
    font: cfg.Font ?? globalConfig.DefaultFont,
    englishFont: cfg.EnglishFont ?? globalConfig.DefaultEnglishFont,
    fontScale: cfg.FontScale ?? globalConfig.DefaultFontScale ?? 'standard',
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
    FontScale: draft.fontScale,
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

export function buildTargetConfigPatch(
  draft: CoverDraft,
  target: CoverTargetSummaryDto,
  globalConfig: CoverGeneratorConfigResponse,
): CoverTargetConfigPatch {
  const cfg = target.Config
  const fallbackAspect = target.DefaultAspectRatio || defaultAspectRatioForKind(target.Kind)
  const trimmedFont = draft.font.trim()
  const trimmedEnglishFont = draft.englishFont.trim()
  const defaultFontScale = globalConfig.DefaultFontScale ?? 'standard'
  const defaultBg =
    normalizeHexColor(globalConfig.DefaultBgColor) ?? DEFAULT_COVER_BG_COLOR
  const rawCustomColor = draft.colorMode === 'custom' ? normalizeHexColor(draft.bgColor) : null
  const customBgInherited =
    draft.colorMode === 'custom' &&
    cfg.ColorMode === null &&
    cfg.BgColor === null &&
    globalConfig.DefaultColorMode === 'custom' &&
    rawCustomColor === defaultBg

  const colorModeInherited =
    cfg.ColorMode === null &&
    draft.colorMode === globalConfig.DefaultColorMode &&
    (draft.colorMode !== 'custom' || customBgInherited)

  return {
    Template:
      cfg.Template === null && draft.template === globalConfig.DefaultTemplate
        ? null
        : draft.template,
    AspectRatio:
      cfg.AspectRatio === null && draft.aspectRatio === fallbackAspect
        ? null
        : draft.aspectRatio,
    Title: draft.title.trim() || null,
    Subtitle: draft.subtitle.trim() || null,
    Font:
      !trimmedFont || (cfg.Font === null && trimmedFont === globalConfig.DefaultFont)
        ? null
        : trimmedFont,
    EnglishFont:
      !trimmedEnglishFont ||
      (cfg.EnglishFont === null && trimmedEnglishFont === globalConfig.DefaultEnglishFont)
        ? null
        : trimmedEnglishFont,
    FontScale:
      cfg.FontScale == null && draft.fontScale === defaultFontScale
        ? null
        : draft.fontScale,
    SelectionMode:
      cfg.SelectionMode === null && draft.selectionMode === globalConfig.DefaultSelectionMode
        ? null
        : draft.selectionMode,
    ColorMode: colorModeInherited ? null : draft.colorMode,
    BgColor: draft.colorMode === 'custom' && !customBgInherited ? rawCustomColor : null,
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

export const DISCRETE_PREVIEW_DEBOUNCE_MS = 120
export const TYPING_PREVIEW_DEBOUNCE_MS = 360

function sameIdList(a: readonly string[], b: readonly string[]): boolean {
  const da = dedupeIds(a)
  const db = dedupeIds(b)
  if (da.length !== db.length) return false
  return da.every((item, idx) => item === db[idx])
}

export function hasDiscretePreviewOptionChange(
  prev: { draft: CoverDraft; seed: number },
  next: { draft: CoverDraft; seed: number },
): boolean {
  if (prev.seed !== next.seed) return true
  const a = prev.draft
  const b = next.draft
  return (
    a.targetKey !== b.targetKey ||
    a.template !== b.template ||
    a.aspectRatio !== b.aspectRatio ||
    a.font.trim() !== b.font.trim() ||
    a.englishFont.trim() !== b.englishFont.trim() ||
    a.fontScale !== b.fontScale ||
    a.selectionMode !== b.selectionMode ||
    a.colorMode !== b.colorMode ||
    a.outputFormat !== b.outputFormat ||
    !sameIdList(a.pinnedItemIds, b.pinnedItemIds) ||
    !sameIdList(a.excludedItemIds, b.excludedItemIds)
  )
}

/**
 * Resolves the auto-preview debounce delay in milliseconds, or `null` when
 * auto-preview should pause (invalid custom hex mid-keystroke or no preview-affecting diff).
 */
export function resolveCoverPreviewDebounceMs(
  lastDispatched: { draft: CoverDraft; seed: number } | null,
  prevObserved: { draft: CoverDraft; seed: number } | null,
  next: { draft: CoverDraft; seed: number },
): number | null {
  if (next.draft.colorMode === 'custom' && !validateHexColor(next.draft.bgColor).ok) {
    return null
  }
  if (!lastDispatched) {
    return 0
  }
  const lastPayloadKey = JSON.stringify(buildPreviewPayload(lastDispatched.draft, lastDispatched.seed))
  const nextPayloadKey = JSON.stringify(buildPreviewPayload(next.draft, next.seed))
  if (lastPayloadKey === nextPayloadKey) {
    return null
  }
  const compareBase = prevObserved ?? lastDispatched
  if (hasDiscretePreviewOptionChange(compareBase, next)) {
    return DISCRETE_PREVIEW_DEBOUNCE_MS
  }
  return TYPING_PREVIEW_DEBOUNCE_MS
}
