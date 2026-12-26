import type {
  CreateExternalListRequest,
  ExternalList,
  ExternalListOutputMode,
  ExternalListPreset,
  ExternalListProvider,
  UpdateExternalListRequest,
} from '../api'
import {
  normalizeVirtualCollectionType,
  parseIdTokens,
  parseItemLimit,
  type VirtualCollectionType,
} from './virtualLibraryLogic.js'

export const FALLBACK_EXTERNAL_LIST_PRESETS: ExternalListPreset[] = [
  {
    Id: 'imdb_top_250',
    Name: 'IMDb Top 250',
    Description: 'IMDb 历史高分电影 Top 250（通过 MDBList 公开 JSON，免 API Key）',
    Provider: 'mdblist',
    SourceUrl: 'https://mdblist.com/lists/seannaber/imdb-top-250/json',
    SourceListId: '',
    CollectionType: 'movies',
    ShowMissingItems: true,
  },
  {
    Id: 'mcu_movies',
    Name: '漫威电影宇宙 (MCU)',
    Description: '按上映顺序整理的漫威系列电影榜单',
    Provider: 'mdblist',
    SourceUrl: 'https://mdblist.com/lists/seannaber/mcu/json',
    SourceListId: '',
    CollectionType: 'movies',
    ShowMissingItems: true,
  },
  {
    Id: 'dc_movies',
    Name: 'DC 电影宇宙',
    Description: 'DC 超级英雄系列电影榜单',
    Provider: 'mdblist',
    SourceUrl: 'https://mdblist.com/lists/seannaber/dc/json',
    SourceListId: '',
    CollectionType: 'movies',
    ShowMissingItems: true,
  },
]

export const AUTO_REFRESH_OPTIONS: Array<{ value: number; label: string }> = [
  { value: 0, label: '仅手动刷新' },
  { value: 6, label: '每 6 小时' },
  { value: 12, label: '每 12 小时' },
  { value: 24, label: '每天（24 小时）' },
  { value: 72, label: '每 3 天' },
]

export function externalListProviderLabel(provider: ExternalListProvider): string {
  switch (provider) {
    case 'mdblist':
      return 'MDBList'
    case 'tmdb_list':
      return 'TMDB 片单'
    case 'trakt_list':
      return 'Trakt'
    default:
      return provider
  }
}

export function externalListOutputModeLabel(mode: ExternalListOutputMode): string {
  switch (mode) {
    case 'virtual_library':
      return '虚拟媒体库'
    case 'collection':
      return '智能合集'
    default:
      return mode
  }
}

export function externalListStatusBadge(list: ExternalList): {
  label: string
  tone: 'success' | 'danger' | 'neutral' | 'warning'
} {
  const status = (list.LastSyncStatus || '').trim().toLowerCase()

  if (status === 'failed' || status === 'error') {
    return { label: '同步失败', tone: 'danger' }
  }
  if (status === 'syncing' || status === 'running' || status === 'in_progress') {
    return { label: '同步中', tone: 'warning' }
  }
  if (status === 'partial') {
    return { label: '部分同步', tone: 'warning' }
  }
  if (status === 'ok' || status === 'success' || status === 'synced' || status === 'completed') {
    return { label: '已同步', tone: 'success' }
  }
  if (list.LastError?.trim()) {
    return { label: '同步失败', tone: 'danger' }
  }
  if (list.LastSyncedAt) {
    return { label: '已同步', tone: 'success' }
  }
  return { label: '未同步', tone: 'neutral' }
}

export function formatExternalListProgress(list: ExternalList): string {
  if (list.TotalEntries > 0) {
    return `已入库 ${list.MatchedEntries} / ${list.TotalEntries} 条`
  }
  if (!list.LastSyncedAt) {
    return '尚未同步'
  }
  return `已入库 ${list.MatchedEntries} / ${list.TotalEntries} 条`
}

export function formatExternalListSource(
  list: Pick<ExternalList, 'Provider' | 'SourceUrl' | 'SourceListId'>,
): string {
  if (list.Provider === 'tmdb_list') {
    const id = list.SourceListId.trim()
    if (id) return /^\d+$/.test(id) ? `TMDB #${id}` : id
    return list.SourceUrl.trim()
  }
  if (list.Provider === 'trakt_list') {
    const url = list.SourceUrl.trim()
    if (url) return url
    const id = list.SourceListId.trim()
    return id ? `https://trakt.tv/${id.replace(/^\/+/, '')}` : ''
  }
  return list.SourceUrl.trim() || list.SourceListId.trim()
}

export function formatAutoRefreshLabel(hours: number): string {
  const matched = AUTO_REFRESH_OPTIONS.find(option => option.value === hours)
  if (matched) return matched.label
  if (hours > 0) return `每 ${hours} 小时`
  return '仅手动刷新'
}

const MDBLIST_SLUG_RE =
  /^(?:(?:www\.)?mdblist\.com\/lists\/|\/?lists\/)?([A-Za-z0-9._-]+)\/([A-Za-z0-9._-]+)(?:\/json)?\/?$/i

export function normalizeMdbListSourceUrl(raw: string): string | null {
  const trimmed = raw.trim()
  if (!trimmed || /\s/.test(trimmed)) return null

  if (/^https?:\/\//i.test(trimmed)) {
    let parsed: URL
    try {
      parsed = new URL(trimmed)
    } catch {
      return null
    }
    if ((parsed.protocol !== 'http:' && parsed.protocol !== 'https:') || !parsed.hostname) {
      return null
    }
    const host = parsed.hostname.toLowerCase()
    if (host === 'mdblist.com' || host === 'www.mdblist.com') {
      const pathMatch = /^\/lists\/([A-Za-z0-9._-]+)\/([A-Za-z0-9._-]+)(?:\/json)?\/?$/i.exec(
        parsed.pathname,
      )
      if (!pathMatch) return null
      const [, user, slug] = pathMatch
      return `https://mdblist.com/lists/${user}/${slug}/json${parsed.search}`
    }
    return parsed.toString()
  }

  if (/^[a-z][a-z0-9+.-]*:/i.test(trimmed)) return null

  const slugMatch = MDBLIST_SLUG_RE.exec(trimmed)
  if (!slugMatch) return null
  const [, user, slug] = slugMatch
  return `https://mdblist.com/lists/${user}/${slug}/json`
}

export function extractTmdbListId(raw: string): string | null {
  const trimmed = raw.trim()
  if (!trimmed || /\s/.test(trimmed)) return null

  if (/^[1-9]\d*$/.test(trimmed)) {
    return trimmed
  }

  const candidate = /^(?:www\.)?themoviedb\.org\//i.test(trimmed) ? `https://${trimmed}` : trimmed
  if (!/^https?:\/\//i.test(candidate)) return null

  let parsed: URL
  try {
    parsed = new URL(candidate)
  } catch {
    return null
  }
  const host = parsed.hostname.toLowerCase()
  if (host !== 'themoviedb.org' && host !== 'www.themoviedb.org') {
    return null
  }
  const match = /^\/list\/([1-9]\d*)(?:-[^/]*)?\/?$/i.exec(parsed.pathname)
  return match ? match[1] : null
}

function isValidTraktSlug(segment: string): boolean {
  return (
    segment.length > 0 &&
    segment !== '.' &&
    segment !== '..' &&
    /^[A-Za-z0-9._-]+$/.test(segment)
  )
}

function normalizeTraktPathSegments(
  rawPath: string,
): { sourceUrl: string; sourceListId: string } | null {
  const trimmedPath = rawPath.trim().replace(/^\/+|\/+$/g, '')
  if (!trimmedPath) return null
  const segments = trimmedPath.split('/')
  if (segments.some(seg => !seg)) return null

  if (
    (segments.length === 4 ||
      (segments.length === 5 && segments[4].toLowerCase() === 'items')) &&
    segments[0].toLowerCase() === 'users' &&
    segments[2].toLowerCase() === 'lists' &&
    isValidTraktSlug(segments[1]) &&
    isValidTraktSlug(segments[3])
  ) {
    const canonicalId = `users/${segments[1]}/lists/${segments[3]}`
    return {
      sourceUrl: `https://trakt.tv/${canonicalId}`,
      sourceListId: canonicalId,
    }
  }

  if (
    (segments.length === 2 ||
      (segments.length === 3 && segments[2].toLowerCase() === 'items')) &&
    segments[0].toLowerCase() === 'lists' &&
    /^[1-9]\d*$/.test(segments[1])
  ) {
    const canonicalId = `lists/${segments[1]}`
    return {
      sourceUrl: `https://trakt.tv/${canonicalId}`,
      sourceListId: canonicalId,
    }
  }

  if (segments.length === 2) {
    const kind = segments[0].toLowerCase()
    const chart = segments[1].toLowerCase()
    if (
      (kind === 'movies' || kind === 'shows') &&
      (chart === 'trending' || chart === 'popular' || chart === 'anticipated')
    ) {
      const canonicalId = `${kind}/${chart}`
      return {
        sourceUrl: `https://trakt.tv/${canonicalId}`,
        sourceListId: canonicalId,
      }
    }
  }

  return null
}

export function parseTraktListSource(
  raw: string,
): { sourceUrl: string; sourceListId: string } | null {
  const trimmed = raw.trim()
  if (!trimmed || /\s/.test(trimmed)) return null

  if (/^[1-9]\d*$/.test(trimmed)) {
    const canonicalId = `lists/${trimmed}`
    return {
      sourceUrl: `https://trakt.tv/${canonicalId}`,
      sourceListId: canonicalId,
    }
  }

  if (trimmed.includes('://')) {
    let parsed: URL
    try {
      parsed = new URL(trimmed)
    } catch {
      return null
    }
    if ((parsed.protocol !== 'http:' && parsed.protocol !== 'https:') || !parsed.hostname) {
      return null
    }
    if (parsed.username || parsed.password) return null
    const host = parsed.hostname.replace(/\.+$/, '').toLowerCase()
    if (host !== 'trakt.tv' && host !== 'www.trakt.tv' && host !== 'app.trakt.tv') {
      return null
    }
    return normalizeTraktPathSegments(parsed.pathname)
  }

  if (/^[a-z][a-z0-9+.-]*:/i.test(trimmed)) return null

  const withoutQuery = trimmed.split(/[?#]/)[0] ?? trimmed
  const strippedHost = withoutQuery.replace(/^(?:(?:www|app)\.)?trakt\.tv\//i, '')
  return normalizeTraktPathSegments(strippedHost)
}

export function normalizeTraktListSourceUrl(raw: string): string | null {
  return parseTraktListSource(raw)?.sourceUrl ?? null
}

export function inferTraktChartCollectionType(
  rawInput: string,
): 'movies' | 'tvshows' | null {
  const trimmed = rawInput.trim()
  if (!trimmed || /\s/.test(trimmed)) return null

  const parsed = parseTraktListSource(trimmed)
  if (parsed) {
    if (parsed.sourceListId.startsWith('shows/')) return 'tvshows'
    if (parsed.sourceListId.startsWith('movies/')) return 'movies'
    return null
  }

  let traktPathname: string | null = null
  if (trimmed.includes('://')) {
    try {
      const url = new URL(trimmed)
      if (
        (url.protocol === 'http:' || url.protocol === 'https:') &&
        !url.username &&
        !url.password
      ) {
        const host = url.hostname.replace(/\.+$/, '').toLowerCase()
        if (host === 'trakt.tv' || host === 'www.trakt.tv' || host === 'app.trakt.tv') {
          traktPathname = url.pathname
        }
      }
    } catch {
      return null
    }
  } else if (/^(?:(?:www|app)\.)?trakt\.tv\//i.test(trimmed)) {
    const withoutQuery = trimmed.split(/[?#]/)[0] ?? trimmed
    traktPathname = withoutQuery.replace(/^(?:(?:www|app)\.)?trakt\.tv/i, '')
  }

  if (traktPathname) {
    const segments = traktPathname
      .replace(/^\/+|\/+$/g, '')
      .split('/')
      .filter(Boolean)
    if (segments.length >= 2) {
      const kind = segments[0].toLowerCase()
      if (kind === 'shows') return 'tvshows'
      if (kind === 'movies') return 'movies'
    }
  }

  return null
}

export function detectExternalListProvider(raw: string): ExternalListProvider | null {
  const trimmed = raw.trim()
  if (!trimmed) return null
  if (/^(?:https?:\/\/)?(?:(?:www|app)\.)?trakt\.tv\//i.test(trimmed)) {
    return 'trakt_list'
  }
  if (/^(?:https?:\/\/)?(?:www\.)?themoviedb\.org\//i.test(trimmed)) {
    return 'tmdb_list'
  }
  if (/^(?:https?:\/\/)?(?:www\.)?mdblist\.com\//i.test(trimmed)) {
    return 'mdblist'
  }
  return null
}

export function applyExternalListSourceInput(
  draft: ExternalListFormDraft,
  raw: string,
): ExternalListFormDraft {
  const detected = detectExternalListProvider(raw)
  const nextProvider = detected ?? draft.provider
  if (nextProvider === 'tmdb_list') {
    return {
      ...draft,
      provider: 'tmdb_list',
      sourceListId: raw,
    }
  }
  const inferredCollectionType =
    nextProvider === 'trakt_list' ? inferTraktChartCollectionType(raw) : null
  return {
    ...draft,
    provider: nextProvider,
    sourceUrl: raw,
    ...(inferredCollectionType ? { collectionType: inferredCollectionType } : {}),
  }
}

export interface ExternalListAdoptTarget {
  id: string
  name: string
  overview?: string
}

export interface ExternalListFormDraft {
  name: string
  overview: string
  adoptCollectionId: string | null
  provider: ExternalListProvider
  sourceUrl: string
  sourceListId: string
  outputMode: ExternalListOutputMode
  showMissingItems: boolean
  collectionType: VirtualCollectionType
  sourceLibraryIds: string[]
  pinnedItemIdsText: string
  maxItems: string
  autoRefreshHours: number
  enabled: boolean
  syncNow: boolean
}

export type ExternalListValidationResult =
  | {
      ok: true
      payload: CreateExternalListRequest
      updatePayload: UpdateExternalListRequest
    }
  | {
      ok: false
      error: string
    }

export function createExternalListDraft(
  initial?: Partial<ExternalList> | null,
  adoptTarget?: ExternalListAdoptTarget | null,
): ExternalListFormDraft {
  const provider: ExternalListProvider =
    initial?.Provider === 'tmdb_list'
      ? 'tmdb_list'
      : initial?.Provider === 'trakt_list'
        ? 'trakt_list'
        : 'mdblist'
  const sourceUrl =
    initial?.SourceUrl ||
    (provider === 'trakt_list' && initial?.SourceListId
      ? `https://trakt.tv/${initial.SourceListId.replace(/^\/+/, '')}`
      : '')
  return {
    name: initial?.Name ?? adoptTarget?.name ?? '',
    overview: initial?.Overview ?? adoptTarget?.overview ?? '',
    adoptCollectionId: initial ? null : (adoptTarget?.id ?? null),
    provider,
    sourceUrl,
    sourceListId: initial?.SourceListId ?? '',
    outputMode: adoptTarget
      ? 'collection'
      : initial?.OutputMode === 'collection'
        ? 'collection'
        : 'virtual_library',
    showMissingItems: initial?.ShowMissingItems ?? true,
    collectionType: normalizeVirtualCollectionType(initial?.CollectionType ?? 'movies'),
    sourceLibraryIds: [...(initial?.SourceLibraryIds ?? [])],
    pinnedItemIdsText: (initial?.PinnedItemIds ?? []).join(', '),
    maxItems: initial?.MaxItems == null ? '' : String(initial.MaxItems),
    autoRefreshHours: initial?.AutoRefreshHours ?? 24,
    enabled: initial?.Enabled ?? true,
    syncNow: true,
  }
}

export function applyExternalListPreset(
  draft: ExternalListFormDraft,
  preset: ExternalListPreset,
): ExternalListFormDraft {
  const preserveAdoptedName = Boolean(draft.adoptCollectionId && draft.name.trim())
  const inferredTraktType =
    preset.Provider === 'trakt_list'
      ? inferTraktChartCollectionType(preset.SourceUrl || preset.SourceListId)
      : null
  return {
    ...draft,
    name: preserveAdoptedName ? draft.name : preset.Name,
    provider: preset.Provider,
    sourceUrl: preset.SourceUrl,
    sourceListId: preset.SourceListId,
    collectionType: inferredTraktType ?? normalizeVirtualCollectionType(preset.CollectionType),
    showMissingItems: preset.ShowMissingItems,
  }
}

export function validateExternalListDraft(
  draft: ExternalListFormDraft,
): ExternalListValidationResult {
  const name = draft.name.trim()
  if (!name) {
    return { ok: false, error: '请输入外部榜单名称' }
  }

  let sourceUrl = ''
  let sourceListId = ''

  if (draft.provider === 'mdblist') {
    const normalized = normalizeMdbListSourceUrl(draft.sourceUrl)
    if (!normalized) {
      return {
        ok: false,
        error:
          '请输入有效的 MDBList 公开 JSON 链接或 user/slug（例如：https://mdblist.com/lists/user/slug/json）',
      }
    }
    sourceUrl = normalized
  } else if (draft.provider === 'tmdb_list') {
    const extracted = extractTmdbListId(draft.sourceListId)
    if (!extracted) {
      return {
        ok: false,
        error:
          '请输入有效的 TMDB 片单 ID 或链接（例如：8254123 或 https://www.themoviedb.org/list/8254123）',
      }
    }
    sourceListId = extracted
  } else {
    const candidate = draft.sourceUrl.trim() || draft.sourceListId.trim()
    const parsedTrakt = parseTraktListSource(candidate)
    if (!parsedTrakt) {
      return {
        ok: false,
        error:
          '请输入有效的 Trakt 榜单链接（例如：https://trakt.tv/users/用户名/lists/片单名 或 https://trakt.tv/movies/trending）',
      }
    }
    const inferredChartType = inferTraktChartCollectionType(parsedTrakt.sourceListId)
    const normalizedCollectionType = normalizeVirtualCollectionType(draft.collectionType)
    if (inferredChartType === 'tvshows' && normalizedCollectionType === 'movies') {
      return {
        ok: false,
        error: 'Trakt 剧集榜单（shows/*）仅包含剧集，请将内容类型切换为「电视剧」或「电影与剧集」',
      }
    }
    if (inferredChartType === 'movies' && normalizedCollectionType === 'tvshows') {
      return {
        ok: false,
        error: 'Trakt 电影榜单（movies/*）仅包含电影，请将内容类型切换为「电影」或「电影与剧集」',
      }
    }
    sourceUrl = parsedTrakt.sourceUrl
    sourceListId = parsedTrakt.sourceListId
  }

  const { value: maxItems, invalid } = parseItemLimit(draft.maxItems)
  if (invalid) {
    return { ok: false, error: '最大条目数须为 1 至 500 的整数' }
  }

  if (!Number.isInteger(draft.autoRefreshHours) || draft.autoRefreshHours < 0) {
    return { ok: false, error: '自动刷新周期须为非负整数小时' }
  }

  const seenSourceIds = new Set<string>()
  const sourceLibraryIds: string[] = []
  for (const id of draft.sourceLibraryIds) {
    const trimmedId = id.trim()
    if (!trimmedId || seenSourceIds.has(trimmedId)) continue
    seenSourceIds.add(trimmedId)
    sourceLibraryIds.push(trimmedId)
  }

  const outputMode: ExternalListOutputMode = draft.adoptCollectionId
    ? 'collection'
    : draft.outputMode
  const adoptCollectionId = draft.adoptCollectionId?.trim() || ''

  const updatePayload: UpdateExternalListRequest = {
    Name: name,
    Provider: draft.provider,
    SourceUrl: sourceUrl,
    SourceListId: sourceListId,
    ...(outputMode === 'collection' ? { Overview: draft.overview.trim() } : {}),
    ShowMissingItems: Boolean(draft.showMissingItems),
    CollectionType: normalizeVirtualCollectionType(draft.collectionType),
    SourceLibraryIds: sourceLibraryIds,
    PinnedItemIds: parseIdTokens(draft.pinnedItemIdsText),
    MaxItems: maxItems,
    AutoRefreshHours: draft.autoRefreshHours,
    Enabled: Boolean(draft.enabled),
  }

  const payload: CreateExternalListRequest = {
    ...updatePayload,
    OutputMode: outputMode,
    ...(adoptCollectionId ? { AdoptCollectionId: adoptCollectionId } : {}),
    SyncNow: Boolean(draft.syncNow),
  }

  return { ok: true, payload, updatePayload }
}
