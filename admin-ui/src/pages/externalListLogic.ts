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
  parseOptionalInt,
  type VirtualCollectionType,
} from './virtualLibraryLogic'

export const FALLBACK_EXTERNAL_LIST_PRESETS: ExternalListPreset[] = [
  {
    Id: 'imdb_top_250',
    Name: 'IMDb Top 250',
    Description: 'IMDb 影史高分 Top 250 电影榜单，适合开启完整榜单对照补片',
    Provider: 'mdblist',
    SourceUrl: 'https://mdblist.com/lists/linaspurinis/top-250-movies/json',
    SourceListId: '',
    CollectionType: 'movies',
    ShowMissingItems: true,
  },
  {
    Id: 'mcu_timeline',
    Name: '漫威电影宇宙 (MCU)',
    Description: '漫威电影宇宙系列榜单，自动匹配本地片源并追踪缺失影片',
    Provider: 'mdblist',
    SourceUrl: 'https://mdblist.com/lists/garycrawfordgc/marvel-cinematic-universe/json',
    SourceListId: '',
    CollectionType: 'movies',
    ShowMissingItems: true,
  },
  {
    Id: 'dc_universe',
    Name: 'DC 电影宇宙',
    Description: 'DC 超级英雄系列电影榜单，支持一键同步为虚拟库或智能合集',
    Provider: 'mdblist',
    SourceUrl: 'https://mdblist.com/lists/garycrawfordgc/dc-extended-universe/json',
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

export interface ExternalListFormDraft {
  name: string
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
): ExternalListFormDraft {
  return {
    name: initial?.Name ?? '',
    provider: initial?.Provider === 'tmdb_list' ? 'tmdb_list' : 'mdblist',
    sourceUrl: initial?.SourceUrl ?? '',
    sourceListId: initial?.SourceListId ?? '',
    outputMode: initial?.OutputMode === 'collection' ? 'collection' : 'virtual_library',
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
  return {
    ...draft,
    name: preset.Name,
    provider: preset.Provider,
    sourceUrl: preset.SourceUrl,
    sourceListId: preset.SourceListId,
    collectionType: normalizeVirtualCollectionType(preset.CollectionType),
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
  } else {
    const extracted = extractTmdbListId(draft.sourceListId)
    if (!extracted) {
      return {
        ok: false,
        error:
          '请输入有效的 TMDB 片单 ID 或链接（例如：8254123 或 https://www.themoviedb.org/list/8254123）',
      }
    }
    sourceListId = extracted
  }

  const maxItems = draft.maxItems.trim() ? parseOptionalInt(draft.maxItems) : null
  if (draft.maxItems.trim() && (maxItems === null || maxItems < 1 || maxItems > 500)) {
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

  const updatePayload: UpdateExternalListRequest = {
    Name: name,
    Provider: draft.provider,
    SourceUrl: sourceUrl,
    SourceListId: sourceListId,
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
    OutputMode: draft.outputMode,
    SyncNow: Boolean(draft.syncNow),
  }

  return { ok: true, payload, updatePayload }
}
