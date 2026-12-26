import type {
  EmbyImportFailureItem,
  EmbyImportJob,
  EmbyMigrationLibrary,
  EmbyMigrationPreview,
  EmbyMigrationRequest,
  EmbyMigrationSummary,
} from '../api'
import { parseLiveIntegerDraft } from '../lib/numericInput.js'

interface HistoryDaysOption {
  label: string
  days: number
}

const BASE_HISTORY_DAYS_OPTIONS: HistoryDaysOption[] = [
  { label: '最近 90 天', days: 90 },
  { label: '最近 1 年（365 天）', days: 365 },
  { label: '最近 3 年（1095 天）', days: 1095 },
  { label: '最多最近 10 年（3650 天）', days: 3650 },
]

interface PathMappingRow {
  from: string
  to: string
}

interface SourceLibraryDisplayMeta {
  subtitle: string
  badge?: { label: string; tone: 'neutral' | 'accent' | 'warning' }
  isPlaylists: boolean
}

interface SelectedPathStatus {
  totalLocations: number
  missingLocations: string[]
}

export function getSourceLibraryDisplayMeta(
  lib: Pick<EmbyMigrationLibrary, 'CollectionType' | 'Locations' | 'Supported'>,
): SourceLibraryDisplayMeta {
  const collectionType = (lib.CollectionType || '').toLowerCase()
  if (collectionType === 'playlists') {
    return {
      subtitle: '已归入下方步骤 3「同步个人视频播放列表」（按用户迁移）',
      badge: { label: '见步骤 3', tone: 'accent' },
      isPlaylists: true,
    }
  }
  if (collectionType === 'boxsets') {
    return {
      subtitle: '合集库（支持电影与剧集成员）',
      isPlaylists: false,
    }
  }
  const locationsText = lib.Locations.join(', ') || '-'
  if (!lib.Supported) {
    return {
      subtitle: `${lib.CollectionType} · ${locationsText}`,
      badge: { label: '暂不支持', tone: 'neutral' },
      isPlaylists: false,
    }
  }
  return {
    subtitle: `${lib.CollectionType} · ${locationsText}`,
    isPlaylists: false,
  }
}

export function collectSelectedPathStatus(
  libraries: Array<Pick<EmbyMigrationLibrary, 'Id' | 'Locations' | 'MissingLocations' | 'Supported'>>,
  selectedLibraryIds: Set<string>,
): SelectedPathStatus {
  const totalSet = new Set<string>()
  const missingSet = new Set<string>()
  for (const lib of libraries) {
    if (!lib.Supported || !selectedLibraryIds.has(lib.Id)) continue
    for (const loc of lib.Locations) {
      const trimmed = loc.trim()
      if (trimmed) totalSet.add(trimmed)
    }
    for (const missing of lib.MissingLocations ?? []) {
      const trimmed = missing.trim()
      if (trimmed) missingSet.add(trimmed)
    }
  }
  return {
    totalLocations: totalSet.size,
    missingLocations: Array.from(missingSet),
  }
}

export function shouldAutoExpandPathMapping(
  status: SelectedPathStatus,
  pathRows: PathMappingRow[],
): boolean {
  return (
    status.missingLocations.length > 0 ||
    pathRows.some(row => row.from.trim().length > 0 || row.to.trim().length > 0)
  )
}

function normalizePathPrefix(path: string): string {
  const trimmed = path.trim()
  if (trimmed === '/') return '/'
  return trimmed.replace(/\/+$/, '')
}

export function isPathCoveredByMappings(
  missingPath: string,
  pathRows: PathMappingRow[],
): boolean {
  const target = normalizePathPrefix(missingPath)
  if (!target) return false
  for (const row of pathRows) {
    const from = normalizePathPrefix(row.from)
    const to = row.to.trim()
    if (!from || !to) continue
    if (from === '/') return target.startsWith('/')
    if (target === from || target.startsWith(`${from}/`)) {
      return true
    }
  }
  return false
}

interface PreviewOptionDefaults {
  importPlaybackHistory: boolean
  replaceExistingPlaylists: boolean
  sourceTzOffsetMinutes: number
}

export function getHistoryDaysOptions(retentionDays: number): HistoryDaysOption[] {
  if (retentionDays > 0 && retentionDays < 90) {
    return [
      { label: `最近 ${retentionDays} 天（当前保留期）`, days: retentionDays },
      ...BASE_HISTORY_DAYS_OPTIONS,
    ]
  }
  return BASE_HISTORY_DAYS_OPTIONS
}

export function getDefaultHistoryDays(retentionDays: number): number {
  return retentionDays > 0 ? Math.min(90, retentionDays) : 365
}

export function defaultPreviewOptions(defaultTzOffsetMinutes: number): PreviewOptionDefaults {
  return {
    importPlaybackHistory: false,
    replaceExistingPlaylists: false,
    sourceTzOffsetMinutes: clampTimezoneOffset(defaultTzOffsetMinutes),
  }
}

export function clampTimezoneOffset(minutes: number): number {
  if (!Number.isFinite(minutes)) return 0
  return Math.max(-720, Math.min(840, Math.trunc(minutes)))
}

/**
 * Parses a raw timezone offset string (e.g. `"-300"`, `"480"`) in minutes.
 * Returns `null` while empty, partial (`"-"`), non-integer, or out of `-720..=840`
 * so users in negative-UTC zones can type a leading minus sign freely.
 */
export function parseTimezoneOffsetInput(raw: string): number | null {
  return parseLiveIntegerDraft(raw, -720, 840)
}

/**
 * Returns `true` when an unmapped selected source user collides by display name
 * with an existing local user AND will NOT auto-resume a previously migrated
 * account from the same source server (even if that account was later renamed).
 */
export function hasUnmappedSameNameWarning(
  preview: Pick<EmbyMigrationPreview, 'ServerId' | 'ExistingUsers'>,
  sourceUser: { Id: string; Name: string },
  checked: boolean,
  mappedTargetId: string,
): boolean {
  if (!checked || mappedTargetId.trim().length > 0) return false
  const autoResumed = preview.ExistingUsers.some(
    ex => ex.SourceServerId === preview.ServerId && ex.SourceUserId === sourceUser.Id,
  )
  if (autoResumed) return false
  return preview.ExistingUsers.some(
    ex => ex.Name.toLowerCase() === sourceUser.Name.toLowerCase(),
  )
}

export function validateUserMappingsForSubmit(
  preview: Pick<EmbyMigrationPreview, 'ServerId' | 'ExistingUsers'>,
  selectedUserIds: string[],
  userMappingMap: Record<string, string>,
): { ok: true; mappings: { SourceUserId: string; TargetUserId: string | null }[] } | { ok: false; error: string } {
  const autoResumedBySource = new Map<string, string>()
  for (const existing of preview.ExistingUsers) {
    if (existing.SourceServerId === preview.ServerId && existing.SourceUserId) {
      autoResumedBySource.set(existing.SourceUserId, existing.Id)
    }
  }

  const effectiveTargets = new Set<string>()
  const userMappings = selectedUserIds.map(srcId => {
    const rawTarget = (userMappingMap[srcId] || '').trim()
    return {
      SourceUserId: srcId,
      TargetUserId: rawTarget || null,
    }
  })

  for (const m of userMappings) {
    const effectiveTargetId = m.TargetUserId ?? autoResumedBySource.get(m.SourceUserId) ?? null
    if (effectiveTargetId) {
      if (effectiveTargets.has(effectiveTargetId)) {
        return {
          ok: false,
          error: '多个源用户（含自动续接的历史迁移账号）不能指向同一个 Linlang 目标用户',
        }
      }
      effectiveTargets.add(effectiveTargetId)
    }
  }
  return { ok: true, mappings: userMappings }
}

export function buildSubmittedPathMappings(
  pathRows: PathMappingRow[],
  preview: { Libraries: Array<Pick<EmbyMigrationLibrary, 'Id' | 'Locations'>> },
  selectedLibraryIds: Set<string>,
): { ok: true; mappings: { From: string; To: string }[] } | { ok: false; error: string } {
  const selectedLibraryPaths = new Set<string>()
  for (const lib of preview.Libraries) {
    if (selectedLibraryIds.has(lib.Id)) {
      for (const loc of lib.Locations) {
        const trimmed = loc.trim()
        if (trimmed) selectedLibraryPaths.add(trimmed)
      }
    }
  }

  const mappings: { From: string; To: string }[] = []
  for (const row of pathRows) {
    const from = row.from.trim()
    const to = row.to.trim()
    if (!from && !to) continue
    if (!from || !to) {
      return { ok: false, error: '路径映射中的源路径与目标路径均不能为空' }
    }
    // Omit unchanged identity rows (`from === to`) belonging solely to
    // unselected/unsupported libraries (e.g. a Windows `Z:/music` library during
    // a users-only migration), while always keeping selected library paths and
    // any user-edited remapping (`from !== to`).
    if (from === to && !selectedLibraryPaths.has(from)) {
      continue
    }
    mappings.push({ From: from, To: to })
  }
  return { ok: true, mappings }
}

export function buildMigrationRequestPayload(params: {
  serverUrl: string
  apiKey: string
  preview: Pick<EmbyMigrationPreview, 'ServerId' | 'PlaybackReportingAvailable'>
  libraryIds: string[]
  userIds: string[]
  pathMappings: { From: string; To: string }[]
  userMappings: { SourceUserId: string; TargetUserId: string | null }[]
  importUserData: boolean
  importPlaylists: boolean
  replaceExistingPlaylists: boolean
  importPlaybackHistory: boolean
  playbackHistoryDays: number
  sourceTzOffsetMinutes: number
}): EmbyMigrationRequest {
  const enableHistory =
    params.userIds.length > 0 &&
    params.preview.PlaybackReportingAvailable &&
    params.importPlaybackHistory
  const payload: EmbyMigrationRequest = {
    ServerUrl: params.serverUrl.trim(),
    ApiKey: params.apiKey.trim(),
    ExpectedServerId: params.preview.ServerId,
    LibraryIds: params.libraryIds,
    UserIds: params.userIds,
    ImportAllLibraries: false,
    ImportAllUsers: false,
    PathMappings: params.pathMappings,
    UserMappings: params.userMappings,
    ImportUserData: params.userIds.length > 0 && params.importUserData,
    ImportPlaylists: params.userIds.length > 0 && params.importPlaylists,
    ReplaceExistingPlaylists:
      params.userIds.length > 0 && params.importPlaylists && params.replaceExistingPlaylists,
    ImportPlaybackHistory: enableHistory,
  }
  if (enableHistory) {
    payload.PlaybackHistoryDays = params.playbackHistoryDays
    payload.SourceTzOffsetMinutes = params.sourceTzOffsetMinutes
  }
  return payload
}

export function isLibraryMigrationJob(job: Pick<EmbyImportJob, 'Scope'>): boolean {
  return job.Scope !== 'Users' && job.Scope !== 'UsersAndData'
}

export function nextSelectionsAfterSubmit(
  selectedLibraries: Set<string>,
  submittedLibraryIds: string[],
  selectedUsers: Set<string>,
  submittedUserIds: string[],
): { selectedLibraries: Set<string>; selectedUsers: Set<string> } {
  const submittedLibs = new Set(submittedLibraryIds)
  const submittedUsrs = new Set(submittedUserIds)
  return {
    selectedLibraries: new Set(Array.from(selectedLibraries).filter(id => !submittedLibs.has(id))),
    selectedUsers: new Set(Array.from(selectedUsers).filter(id => !submittedUsrs.has(id))),
  }
}

export function isMigrationJobActive(job: Pick<EmbyImportJob, 'State'>): boolean {
  return job.State === 'Queued' || job.State === 'Running'
}

export function isMigrationJobFinished(job: Pick<EmbyImportJob, 'State'>): boolean {
  return job.State === 'Completed' || job.State === 'Failed' || job.State === 'Cancelled'
}

export function getMigrationJobBadge(
  job: Pick<EmbyImportJob, 'State' | 'Failed'>,
): { label: string; tone: 'neutral' | 'accent' | 'success' | 'warning' | 'danger' } {
  switch (job.State) {
    case 'Queued':
      return { label: '等待中', tone: 'neutral' }
    case 'Running':
      return { label: '进行中', tone: 'accent' }
    case 'Completed':
      if (job.Failed > 0) return { label: '已完成（部分失败）', tone: 'warning' }
      return { label: '已完成', tone: 'success' }
    case 'Cancelled':
      return { label: '已停止', tone: 'warning' }
    case 'Failed':
      return { label: '失败', tone: 'danger' }
  }
}

export const MIGRATION_FAILURE_STAGE_LABELS: Record<string, string> = {
  artwork: '图片',
  metadata: '元数据',
  people: '人物资料',
  library: '媒体库',
  collection: '合集',
  user: '用户',
  user_data: '观影与收藏',
  playlist: '播放列表',
  playback_history: '播放统计',
}

export function getMigrationFailureStageLabel(stage: string): string {
  const label = MIGRATION_FAILURE_STAGE_LABELS[stage]
  return typeof label === 'string' ? label : stage || '未知阶段'
}

export function getMigrationFailures(
  summary?: EmbyMigrationSummary | null,
): { items: EmbyImportFailureItem[]; truncated: number } {
  const failures = summary?.Failures
  const truncated = summary?.FailuresTruncated ?? 0
  const items = Array.isArray(failures)
    ? failures.filter(item =>
        typeof item?.Stage === 'string' &&
        typeof item.ItemName === 'string' &&
        typeof item.Error === 'string' &&
        (item.LibraryName == null || typeof item.LibraryName === 'string') &&
        (item.ItemType == null || typeof item.ItemType === 'string') &&
        (item.Path == null || typeof item.Path === 'string'),
      )
    : []
  return {
    items,
    truncated: Number.isFinite(truncated) ? Math.max(0, Math.trunc(truncated)) : 0,
  }
}

export function filterMigrationFailures(
  items: EmbyImportFailureItem[],
  stage: string,
): EmbyImportFailureItem[] {
  return stage === 'all' ? items : items.filter(item => item.Stage === stage)
}

export function getMigrationFailureStageCounts(
  items: EmbyImportFailureItem[],
): Array<{ stage: string; label: string; count: number }> {
  const counts = new Map<string, number>()
  for (const { Stage } of items) {
    counts.set(Stage, (counts.get(Stage) ?? 0) + 1)
  }
  return Array.from(counts, ([stage, count]) => ({
    stage,
    label: getMigrationFailureStageLabel(stage),
    count,
  }))
}

// Progress updates also apply to local snapshots before the first job list response.
type JobDetails = Pick<EmbyImportJob, 'SummaryJson' | 'StartedAt' | 'CompletedAt' | 'Libraries'>
type JobSnapshot = Omit<EmbyImportJob, keyof JobDetails> & Partial<JobDetails>

export function applyMigrationProgressEvent(entry: EmbyImportJob, data: Record<string, unknown>): EmbyImportJob
export function applyMigrationProgressEvent(entry: JobSnapshot, data: Record<string, unknown>): JobSnapshot
export function applyMigrationProgressEvent(
  entry: JobSnapshot,
  data: Record<string, unknown>,
): JobSnapshot {
  const nextState =
    typeof data.State === 'string' ? (data.State as EmbyImportJob['State']) : undefined
  return {
    ...entry,
    State: nextState ?? entry.State,
    Phase: typeof data.Phase === 'string' ? data.Phase : entry.Phase,
    CurrentName:
      typeof data.CurrentName === 'string'
        ? data.CurrentName
        : data.CurrentName === null
          ? null
          : entry.CurrentName,
    CurrentType:
      typeof data.CurrentType === 'string'
        ? data.CurrentType
        : data.CurrentType === null
          ? null
          : entry.CurrentType,
    Processed: typeof data.Processed === 'number' ? data.Processed : entry.Processed,
    Total: typeof data.Total === 'number' ? data.Total : entry.Total,
    Imported: typeof data.Imported === 'number' ? data.Imported : entry.Imported,
    Skipped: typeof data.Skipped === 'number' ? data.Skipped : entry.Skipped,
    Failed: typeof data.Failed === 'number' ? data.Failed : entry.Failed,
    Message: typeof data.Message === 'string' ? data.Message : entry.Message,
    Error:
      typeof data.Error === 'string'
        ? data.Error
        : data.Error === null
          ? null
          : entry.Error,
    SummaryJson:
      data.SummaryJson && typeof data.SummaryJson === 'object'
        ? (data.SummaryJson as EmbyMigrationSummary)
        : entry.SummaryJson,
  }
}
