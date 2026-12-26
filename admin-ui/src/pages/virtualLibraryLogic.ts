import type {
  VirtualHdrFilter,
  VirtualLibraryConfig,
  VirtualLibraryMode,
  VirtualLibraryTemplate,
  VirtualOutputMode,
  VirtualRandomPickEvery,
  VirtualResolutionFilter,
  VirtualWatchedFilter,
} from '../api'

export type VirtualCollectionType = 'movies' | 'tvshows' | 'mixed'

export const SMART_COLLECTION_TASTE_DISABLED_HINT =
  '智能合集为全局共享 BoxSet，猜你喜欢请选用「虚拟媒体库」'

export const SMART_COLLECTION_WATCHED_DISABLED_HINT =
  '智能合集面向所有用户共享成员，不支持单用户已看/未看过滤'

export const DEFAULT_VIRTUAL_LIBRARY_CONFIG: VirtualLibraryConfig = {
  Mode: 'rules',
  SourceLibraryIds: [],
  Genres: [],
  ExcludeGenres: [],
  Tags: [],
  ExcludeTags: [],
  MinYear: null,
  MaxYear: null,
  MinCommunityRating: null,
  MaxCommunityRating: null,
  MinRuntimeMinutes: null,
  MaxRuntimeMinutes: null,
  ProductionLocations: [],
  Studios: [],
  People: [],
  ExternalIds: [],
  Resolution: 'any',
  HdrMode: 'any',
  AddedWithinDays: null,
  WatchedFilter: 'any',
  TasteSeedDays: 90,
  DefaultSortBy: 'CommunityRating',
  DefaultSortOrder: 'Descending',
  RandomPickEvery: 'none',
  MaxItems: null,
  PinnedItemIds: [],
  ExternalListId: null,
}

export const FALLBACK_VIRTUAL_LIBRARY_TEMPLATES: VirtualLibraryTemplate[] = [
  {
    Id: 'taste_recommend',
    Name: '猜你喜欢',
    Description: '根据你近 90 天的观看与收藏偏好动态推荐未看影片与剧集',
    CollectionType: 'mixed',
    Config: {
      ...DEFAULT_VIRTUAL_LIBRARY_CONFIG,
      Mode: 'taste_recommend',
      WatchedFilter: 'unplayed',
      TasteSeedDays: 90,
      RandomPickEvery: 'day',
      MaxItems: 20,
      DefaultSortBy: 'CommunityRating',
      DefaultSortOrder: 'Descending',
    },
  },
  {
    Id: 'short_high_rated_movies',
    Name: '两小时内的高分电影',
    Description: '75–120 分钟、8.0 分以上的未看精选电影，每日随机推荐 20 部',
    CollectionType: 'movies',
    Config: {
      ...DEFAULT_VIRTUAL_LIBRARY_CONFIG,
      MinCommunityRating: 8.0,
      MinRuntimeMinutes: 75,
      MaxRuntimeMinutes: 120,
      WatchedFilter: 'unplayed',
      RandomPickEvery: 'day',
      MaxItems: 20,
      DefaultSortBy: 'CommunityRating',
      DefaultSortOrder: 'Descending',
    },
  },
  {
    Id: 'recent_high_rated_series',
    Name: '近年高分剧集',
    Description: '2024 年及以后、8.0 分以上的未看高分剧集，每日随机推荐 20 部',
    CollectionType: 'tvshows',
    Config: {
      ...DEFAULT_VIRTUAL_LIBRARY_CONFIG,
      MinYear: 2024,
      MinCommunityRating: 8.0,
      WatchedFilter: 'unplayed',
      RandomPickEvery: 'day',
      MaxItems: 20,
      DefaultSortBy: 'CommunityRating',
      DefaultSortOrder: 'Descending',
    },
  },
  {
    Id: 'uhd_dolby_vision',
    Name: '4K 杜比视界',
    Description: '聚合全库 4K 分辨率且带杜比视界视频轨的电影与剧集',
    CollectionType: 'mixed',
    Config: {
      ...DEFAULT_VIRTUAL_LIBRARY_CONFIG,
      Resolution: '4k',
      HdrMode: 'dolby_vision',
      DefaultSortBy: 'DateCreated',
      DefaultSortOrder: 'Descending',
    },
  },
  {
    Id: 'recent_unwatched',
    Name: '最近入库未看',
    Description: '近 30 天新入库且尚未观看的影片与剧集',
    CollectionType: 'mixed',
    Config: {
      ...DEFAULT_VIRTUAL_LIBRARY_CONFIG,
      AddedWithinDays: 30,
      WatchedFilter: 'unplayed',
      DefaultSortBy: 'DateCreated',
      DefaultSortOrder: 'Descending',
      MaxItems: 50,
    },
  },
]

export const VIRTUAL_RESOLUTION_OPTIONS: Array<{ value: VirtualResolutionFilter; label: string }> = [
  { value: 'any', label: '不限' },
  { value: '4k', label: '4K' },
  { value: 'hd', label: 'HD' },
]

export const VIRTUAL_HDR_OPTIONS: Array<{ value: VirtualHdrFilter; label: string }> = [
  { value: 'any', label: '不限' },
  { value: 'hdr', label: '任意 HDR' },
  { value: 'dolby_vision', label: '杜比视界' },
  { value: 'hdr10', label: 'HDR10' },
]

export const VIRTUAL_WATCHED_OPTIONS: Array<{ value: VirtualWatchedFilter; label: string }> = [
  { value: 'any', label: '全部' },
  { value: 'unplayed', label: '仅未看' },
  { value: 'played', label: '仅已看' },
  { value: 'favorite', label: '仅收藏' },
]

export const VIRTUAL_SORT_BY_OPTIONS: Array<{ value: string; label: string }> = [
  { value: 'CommunityRating', label: '评分' },
  { value: 'DateCreated', label: '入库时间' },
  { value: 'PremiereDate', label: '上映日期' },
  { value: 'ProductionYear', label: '年份' },
  { value: 'SortName', label: '标题' },
  { value: 'Random', label: '随机' },
]

export const VIRTUAL_SORT_ORDER_OPTIONS: Array<{ value: string; label: string }> = [
  { value: 'Descending', label: '降序' },
  { value: 'Ascending', label: '升序' },
]

export const VIRTUAL_RANDOM_PICK_OPTIONS: Array<{ value: VirtualRandomPickEvery; label: string }> = [
  { value: 'none', label: '关闭' },
  { value: 'day', label: '每日固定随机' },
  { value: 'week', label: '每周固定随机' },
]

export function normalizeVirtualLibraryConfig(
  config?: Partial<VirtualLibraryConfig> | null,
): VirtualLibraryConfig {
  return {
    ...DEFAULT_VIRTUAL_LIBRARY_CONFIG,
    ...(config ?? {}),
    SourceLibraryIds: [...(config?.SourceLibraryIds ?? [])],
    Genres: [...(config?.Genres ?? [])],
    ExcludeGenres: [...(config?.ExcludeGenres ?? [])],
    Tags: [...(config?.Tags ?? [])],
    ExcludeTags: [...(config?.ExcludeTags ?? [])],
    ProductionLocations: [...(config?.ProductionLocations ?? [])],
    Studios: [...(config?.Studios ?? [])],
    People: [...(config?.People ?? [])],
    ExternalIds: [...(config?.ExternalIds ?? [])],
    PinnedItemIds: [...(config?.PinnedItemIds ?? [])],
    ExternalListId: config?.ExternalListId ?? null,
  }
}

export function normalizeVirtualCollectionType(collectionType?: string | null): VirtualCollectionType {
  if (collectionType === 'movies' || collectionType === 'tvshows' || collectionType === 'mixed') {
    return collectionType
  }
  return 'mixed'
}

export function normalizeVirtualOutputMode(outputMode?: string | null): VirtualOutputMode {
  return outputMode === 'collection' ? 'collection' : 'virtual_library'
}

export function virtualOutputModeLabel(outputMode?: VirtualOutputMode | string | null): string {
  return normalizeVirtualOutputMode(outputMode) === 'collection'
    ? '智能合集 (BoxSet)'
    : '虚拟媒体库'
}

export function parseCsvTokens(raw: string): string[] {
  const seen = new Set<string>()
  const result: string[] = []
  for (const part of raw.split(/[,，、\r\n]+/)) {
    const token = part.trim()
    if (!token) continue
    const key = token.toLowerCase()
    if (seen.has(key)) continue
    seen.add(key)
    result.push(token)
  }
  return result
}

export function parseIdTokens(raw: string): string[] {
  const seen = new Set<string>()
  const result: string[] = []
  for (const part of raw.split(/[,，、\s]+/)) {
    const token = part.trim()
    if (!token || !/^[1-9]\d*$/.test(token)) continue
    if (seen.has(token)) continue
    seen.add(token)
    result.push(token)
  }
  return result
}

const MAX_EXTERNAL_IDS_LEN = 250

export function normalizeExternalIdToken(raw: string): string | null {
  const trimmed = raw.trim()
  if (!trimmed) return null

  const colonIdx = trimmed.indexOf(':')
  if (colonIdx !== -1) {
    const provider = trimmed.slice(0, colonIdx).trim().toLowerCase()
    const val = trimmed.slice(colonIdx + 1).trim()
    if (!val) return null
    if (provider === 'imdb') {
      const lower = val.toLowerCase()
      const digits = lower.startsWith('tt') ? lower.slice(2) : lower
      if (/^\d+$/.test(digits)) {
        return `imdb:tt${digits}`
      }
      return null
    }
    if (provider === 'tmdb') {
      if (/^[1-9]\d*$/.test(val)) {
        return `tmdb:${val}`
      }
      return null
    }
    if (provider === 'tvdb') {
      if (/^[1-9]\d*$/.test(val)) {
        return `tvdb:${val}`
      }
      return null
    }
    return null
  }

  const lower = trimmed.toLowerCase()
  if (lower.startsWith('tt')) {
    const digits = lower.slice(2)
    if (/^\d+$/.test(digits)) {
      return `imdb:tt${digits}`
    }
    return null
  }
  if (/^[1-9]\d*$/.test(trimmed)) {
    return `tmdb:${trimmed}`
  }
  return null
}

export function parseExternalIdTokens(raw: string): {
  ids: string[]
  invalidTokens: string[]
} {
  const seen = new Set<string>()
  const ids: string[] = []
  const invalidTokens: string[] = []
  for (const part of raw.split(/[,，、;；\s]+/)) {
    const token = part.trim()
    if (!token) continue
    const normalized = normalizeExternalIdToken(token)
    if (!normalized) {
      invalidTokens.push(token)
      continue
    }
    if (seen.has(normalized)) continue
    seen.add(normalized)
    ids.push(normalized)
  }
  return { ids, invalidTokens }
}

export function parseOptionalInt(raw: string): number | null {
  const trimmed = raw.trim()
  if (!trimmed || !/^-?\d+$/.test(trimmed)) return null
  const value = Number.parseInt(trimmed, 10)
  return Number.isSafeInteger(value) ? value : null
}

export function parseOptionalFloat(raw: string): number | null {
  const trimmed = raw.trim()
  if (!trimmed || !/^-?(?:\d+\.?\d*|\.\d+)$/.test(trimmed)) return null
  const value = Number(trimmed)
  return Number.isFinite(value) ? value : null
}

export function virtualCollectionTypeLabel(collectionType: string): string {
  switch (collectionType) {
    case 'movies':
      return '电影'
    case 'tvshows':
      return '电视剧'
    case 'mixed':
      return '电影与剧集'
    default:
      return collectionType
  }
}

function formatRating(value: number): string {
  return Number.isFinite(value) ? value.toFixed(1) : String(value)
}

export function formatVirtualLibrarySummary(
  config: VirtualLibraryConfig | null | undefined,
  libraryNameById: Record<string, string>,
): string[] {
  if (!config) return []

  const tags: string[] = []

  if (config.Mode === 'taste_recommend') {
    const seedDays = config.TasteSeedDays > 0 ? config.TasteSeedDays : DEFAULT_VIRTUAL_LIBRARY_CONFIG.TasteSeedDays
    tags.push(`猜你喜欢（近 ${seedDays} 天偏好）`)
  }

  if (config.SourceLibraryIds.length > 0) {
    const names = config.SourceLibraryIds.map(id => libraryNameById[id] || `#${id}`)
    tags.push(`来源：${names.join('、')}`)
  }

  if (config.Genres.length > 0) {
    tags.push(`类型：${config.Genres.join(' / ')}`)
  }

  if (config.ExcludeGenres.length > 0) {
    tags.push(`排除类型：${config.ExcludeGenres.join(' / ')}`)
  }

  if (config.Tags.length > 0) {
    tags.push(`标签：${config.Tags.join(' / ')}`)
  }

  if (config.ExcludeTags.length > 0) {
    tags.push(`排除标签：${config.ExcludeTags.join(' / ')}`)
  }

  if (config.ProductionLocations.length > 0) {
    tags.push(`地区：${config.ProductionLocations.join(' / ')}`)
  }

  if (config.Studios.length > 0) {
    tags.push(`出品：${config.Studios.join(' / ')}`)
  }

  if (config.People?.length > 0) {
    tags.push(`人物：${config.People.join(' / ')}`)
  }

  if (config.ExternalIds && config.ExternalIds.length > 0) {
    tags.push(`指定 ID ${config.ExternalIds.length} 项`)
  }

  const minRating = config.MinCommunityRating ?? null
  const maxRating = config.MaxCommunityRating ?? null
  if (minRating !== null && maxRating !== null) {
    tags.push(`评分 ${formatRating(minRating)}–${formatRating(maxRating)}`)
  } else if (minRating !== null) {
    tags.push(`评分 ≥ ${formatRating(minRating)}`)
  } else if (maxRating !== null) {
    tags.push(`评分 ≤ ${formatRating(maxRating)}`)
  }

  const minYear = config.MinYear ?? null
  const maxYear = config.MaxYear ?? null
  if (minYear !== null && maxYear !== null) {
    tags.push(minYear === maxYear ? `${minYear} 年` : `${minYear}–${maxYear}`)
  } else if (minYear !== null) {
    tags.push(`${minYear}+`)
  } else if (maxYear !== null) {
    tags.push(`≤ ${maxYear}`)
  }

  const minRuntime = config.MinRuntimeMinutes ?? null
  const maxRuntime = config.MaxRuntimeMinutes ?? null
  if (minRuntime !== null && maxRuntime !== null) {
    tags.push(`时长 ${minRuntime}–${maxRuntime} 分钟`)
  } else if (minRuntime !== null) {
    tags.push(`时长 ≥ ${minRuntime} 分钟`)
  } else if (maxRuntime !== null) {
    tags.push(`时长 ≤ ${maxRuntime} 分钟`)
  }

  if (config.Resolution === '4k') {
    tags.push('4K')
  } else if (config.Resolution === 'hd') {
    tags.push('HD')
  }

  if (config.HdrMode === 'dolby_vision') {
    tags.push('杜比视界')
  } else if (config.HdrMode === 'hdr10') {
    tags.push('HDR10')
  } else if (config.HdrMode === 'hdr') {
    tags.push('HDR')
  }

  if (config.AddedWithinDays != null && config.AddedWithinDays > 0) {
    tags.push(`近 ${config.AddedWithinDays} 天入库`)
  }

  if (config.WatchedFilter === 'unplayed') {
    tags.push('仅未看')
  } else if (config.WatchedFilter === 'played') {
    tags.push('仅已看')
  } else if (config.WatchedFilter === 'favorite') {
    tags.push('仅收藏')
  }

  if (config.RandomPickEvery === 'day') {
    tags.push('每日随机')
  } else if (config.RandomPickEvery === 'week') {
    tags.push('每周随机')
  }

  if (config.MaxItems != null && config.MaxItems > 0) {
    tags.push(`上限 ${config.MaxItems} 条`)
  }

  if (config.PinnedItemIds.length > 0) {
    tags.push(`置顶 ${config.PinnedItemIds.length} 条`)
  }

  return tags
}

export interface VirtualLibraryFormDraft {
  name: string
  overview: string
  collectionType: VirtualCollectionType
  outputMode: VirtualOutputMode
  mode: VirtualLibraryMode
  sourceLibraryIds: string[]
  genresText: string
  excludeGenresText: string
  tagsText: string
  excludeTagsText: string
  productionLocationsText: string
  studiosText: string
  peopleText: string
  externalIdsText: string
  minYear: string
  maxYear: string
  minCommunityRating: string
  maxCommunityRating: string
  minRuntimeMinutes: string
  maxRuntimeMinutes: string
  resolution: VirtualResolutionFilter
  hdrMode: VirtualHdrFilter
  addedWithinDays: string
  watchedFilter: VirtualWatchedFilter
  tasteSeedDays: string
  defaultSortBy: string
  defaultSortOrder: string
  randomPickEvery: VirtualRandomPickEvery
  maxItems: string
  pinnedItemIdsText: string
}

function optionalNumberToText(value: number | null | undefined): string {
  return value == null ? '' : String(value)
}

export function applyVirtualOutputModeConstraints(
  draft: VirtualLibraryFormDraft,
  nextOutputMode?: VirtualOutputMode,
): VirtualLibraryFormDraft {
  const outputMode = nextOutputMode ?? draft.outputMode
  if (outputMode === 'collection') {
    return {
      ...draft,
      outputMode: 'collection',
      mode: draft.mode === 'taste_recommend' ? 'rules' : draft.mode,
      watchedFilter: 'any',
    }
  }
  return {
    ...draft,
    outputMode: 'virtual_library',
  }
}

export function createVirtualLibraryDraft(initial?: {
  Name?: string
  Overview?: string | null
  CollectionType?: string
  OutputMode?: VirtualOutputMode | string | null
  Config?: Partial<VirtualLibraryConfig> | null
}): VirtualLibraryFormDraft {
  const config = normalizeVirtualLibraryConfig(initial?.Config)
  const outputMode = normalizeVirtualOutputMode(initial?.OutputMode)
  const baseDraft: VirtualLibraryFormDraft = {
    name: initial?.Name ?? '',
    overview: initial?.Overview ?? '',
    collectionType: normalizeVirtualCollectionType(initial?.CollectionType),
    outputMode,
    mode: config.Mode,
    sourceLibraryIds: [...config.SourceLibraryIds],
    genresText: config.Genres.join(', '),
    excludeGenresText: config.ExcludeGenres.join(', '),
    tagsText: config.Tags.join(', '),
    excludeTagsText: config.ExcludeTags.join(', '),
    productionLocationsText: config.ProductionLocations.join(', '),
    studiosText: config.Studios.join(', '),
    peopleText: config.People.join(', '),
    externalIdsText: (config.ExternalIds ?? []).join(', '),
    minYear: optionalNumberToText(config.MinYear),
    maxYear: optionalNumberToText(config.MaxYear),
    minCommunityRating: optionalNumberToText(config.MinCommunityRating),
    maxCommunityRating: optionalNumberToText(config.MaxCommunityRating),
    minRuntimeMinutes: optionalNumberToText(config.MinRuntimeMinutes),
    maxRuntimeMinutes: optionalNumberToText(config.MaxRuntimeMinutes),
    resolution: config.Resolution,
    hdrMode: config.HdrMode,
    addedWithinDays: optionalNumberToText(config.AddedWithinDays),
    watchedFilter: config.WatchedFilter,
    tasteSeedDays: String(config.TasteSeedDays || DEFAULT_VIRTUAL_LIBRARY_CONFIG.TasteSeedDays),
    defaultSortBy: config.DefaultSortBy || DEFAULT_VIRTUAL_LIBRARY_CONFIG.DefaultSortBy,
    defaultSortOrder: config.DefaultSortOrder || DEFAULT_VIRTUAL_LIBRARY_CONFIG.DefaultSortOrder,
    randomPickEvery: config.RandomPickEvery,
    maxItems: optionalNumberToText(config.MaxItems),
    pinnedItemIdsText: config.PinnedItemIds.join(', '),
  }
  return applyVirtualOutputModeConstraints(baseDraft, outputMode)
}

export const RULE_RANGES = {
  year: { min: 1870, max: 2150, step: 1 },
  rating: { min: 0, max: 10, step: 0.1 },
  runtime: { min: 1, max: 1440, step: 1 },
}

function parseRange(
  lower: string, upper: string, { min, max, step }: typeof RULE_RANGES.year,
  lowerLabel: string, upperLabel: string, orderError: string, unit = '',
) {
  const parse = step === 1 ? parseOptionalInt : parseOptionalFloat
  const low = parse(lower)
  const high = parse(upper)
  const requirement = `须为 ${min} 至 ${max} ${unit}的${step === 1 ? '整数' : '数字'}`
  if (lower.trim() && (low === null || low < min || low > max)) return { error: lowerLabel + requirement }
  if (upper.trim() && (high === null || high < min || high > max)) return { error: upperLabel + requirement }
  if (low !== null && high !== null && low > high) return { error: orderError }
  return { low, high }
}

export function parseItemLimit(raw: string) {
  const value = parseOptionalInt(raw)
  return { value, invalid: Boolean(raw.trim()) && (value === null || value < 1 || value > 500) }
}

export function buildVirtualLibraryConfig(
  rawDraft: VirtualLibraryFormDraft,
): { config?: VirtualLibraryConfig; error?: string } {
  const draft = applyVirtualOutputModeConstraints(rawDraft)
  const year = parseRange(draft.minYear, draft.maxYear, RULE_RANGES.year, '起始年份', '结束年份', '起始年份不能大于结束年份')
  if ('error' in year) return { error: year.error }
  const rating = parseRange(
    draft.minCommunityRating, draft.maxCommunityRating, RULE_RANGES.rating, '最低评分', '最高评分', '最低评分不能高于最高评分',
  )
  if ('error' in rating) return { error: rating.error }
  const runtime = parseRange(
    draft.minRuntimeMinutes, draft.maxRuntimeMinutes, RULE_RANGES.runtime, '最小时长', '最大时长', '最小时长不能大于最大时长', '分钟',
  )
  if ('error' in runtime) return { error: runtime.error }

  const addedWithinDays = draft.addedWithinDays.trim() ? parseOptionalInt(draft.addedWithinDays) : null
  if (draft.addedWithinDays.trim() && (addedWithinDays === null || addedWithinDays < 1)) {
    return { error: '入库时间范围须为正整数天数' }
  }

  const parsedSeedDays = draft.tasteSeedDays.trim()
    ? parseOptionalInt(draft.tasteSeedDays)
    : DEFAULT_VIRTUAL_LIBRARY_CONFIG.TasteSeedDays
  if (draft.mode === 'taste_recommend' && (parsedSeedDays === null || parsedSeedDays < 1 || parsedSeedDays > 365)) {
    return { error: '偏好参考窗口须为 1 至 365 天的整数' }
  }
  const safeSeedDays =
    parsedSeedDays !== null && parsedSeedDays >= 1 && parsedSeedDays <= 365
      ? parsedSeedDays
      : DEFAULT_VIRTUAL_LIBRARY_CONFIG.TasteSeedDays

  const { value: maxItems, invalid } = parseItemLimit(draft.maxItems)
  if (invalid) {
    return { error: '数量上限须为 1 至 500 的整数' }
  }

  const parsedExternalIds = parseExternalIdTokens(draft.externalIdsText)
  if (parsedExternalIds.invalidTokens.length > 0) {
    return {
      error: `无效的外部 ID「${parsedExternalIds.invalidTokens[0]}」：请填写 tt1234567、imdb:tt1234567、tmdb:12345、tvdb:12345 或正整数 TMDB ID`,
    }
  }
  if (parsedExternalIds.ids.length > MAX_EXTERNAL_IDS_LEN) {
    return { error: `指定外部 ID 最多支持 ${MAX_EXTERNAL_IDS_LEN} 项` }
  }

  return {
    config: {
      Mode: draft.mode,
      SourceLibraryIds: [...draft.sourceLibraryIds],
      Genres: parseCsvTokens(draft.genresText),
      ExcludeGenres: parseCsvTokens(draft.excludeGenresText),
      Tags: parseCsvTokens(draft.tagsText),
      ExcludeTags: parseCsvTokens(draft.excludeTagsText),
      MinYear: year.low,
      MaxYear: year.high,
      MinCommunityRating: rating.low,
      MaxCommunityRating: rating.high,
      MinRuntimeMinutes: runtime.low,
      MaxRuntimeMinutes: runtime.high,
      ProductionLocations: parseCsvTokens(draft.productionLocationsText),
      Studios: parseCsvTokens(draft.studiosText),
      People: parseCsvTokens(draft.peopleText),
      ExternalIds: parsedExternalIds.ids,
      Resolution: draft.resolution,
      HdrMode: draft.hdrMode,
      AddedWithinDays: addedWithinDays,
      WatchedFilter: draft.watchedFilter,
      TasteSeedDays: safeSeedDays,
      DefaultSortBy: draft.defaultSortBy || DEFAULT_VIRTUAL_LIBRARY_CONFIG.DefaultSortBy,
      DefaultSortOrder: draft.defaultSortOrder || DEFAULT_VIRTUAL_LIBRARY_CONFIG.DefaultSortOrder,
      RandomPickEvery: draft.randomPickEvery,
      MaxItems: maxItems,
      PinnedItemIds: parseIdTokens(draft.pinnedItemIdsText),
      ExternalListId: null,
    },
  }
}
