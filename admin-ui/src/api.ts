// Linlang API 客户端
import type {
  BackgroundTriggerResponse,
  BackupFile,
  BackupListResponse,
  BackupStatus,
  CloudDriveConfigView,
  CloudDrivePathMapping,
  CloudDriveTestResult,
  DirectLinkCacheClearResult,
  DirectLinkConfigView,
  DirectLinkLogEntry,
  DirectLinkTestRequest,
  DirectLinkTestResult,
  PosterizarrConfigView,
  UpdatePosterizarrConfigPayload,
  PosterizarrTestRequest,
  PosterizarrTestResult,
  PosterizarrLogEntry,
  EmbyImportAccepted,
  EmbyImportJob,
  EmbyMigrationPreview,
  EmbyMigrationPreviewRequest,
  EmbyMigrationRequest,
  EnhancementsPayload,
  MetadataIssuePage,
  MetadataIssueQuery,
  MetadataProviderSettings,
  MetadataRetryRequest,
  MetadataRetryResult,
  PlaybackHistoryEntry,
  PlaybackHistoryPage,
  PlaybackHistoryQuery,
  PlaybackStatsCleanupRequest,
  PlaybackStatsCleanupResult,
  PlaybackStatsSettings,
  PlaybackStatsSummary,
  PlaybackStatsSummaryQuery,
  ScrobbleDeviceCodeStart,
  ScrobbleDevicePollResult,
  ScrobbleExportReport,
  ScrobbleImportQuery,
  ScrobbleImportReport,
  ScrobbleLogEntry,
  ScrobbleOptionsPayload,
  ScrobbleProviderId,
  ScrobbleStatus,
  UpdateCloudDriveConfigPayload,
  UpdateDirectLinkConfigPayload,
  UpdateEnhancementsRequest,
  UpdateMetadataProviderSettingsPayload,
  UpdatePlaybackStatsSettingsPayload,
  UploadedBackup,
  UserNotificationInfo,
  WebhookDeliveryRecord,
  WebhookTestResult,
} from './api/generated'
import { closeSocket } from './lib/closeSocket'
import { buildSubtitleUploadPayload } from './lib/subtitleUpload'
import { clearViewCache } from './lib/viewCache'
import type {
  CoverBatchGenerateRequest as UiCoverBatchGenerateRequest,
  CoverBatchGenerateResponse as UiCoverBatchGenerateResponse,
  CoverFontInfo,
  CoverGenerateResponse as UiCoverGenerateResponse,
  CoverGeneratorApiAdapter,
  CoverGeneratorConfigResponse as UiCoverGeneratorConfigResponse,
  CoverGeneratorConfigUpdateRequest,
  CoverPreviewPayload,
} from './pages/coverGeneratorLogic'
import type { LibraryOptions } from './types/library'

export type * from './api/generated'

const BASE = ''  // 相对路径，生产环境和开发代理都能用

interface CachedUserSummary {
  id: string
  name: string
  isAdmin: boolean
}

const USER_SUMMARY_KEY = 'linlang-user-summary'

function readCachedUserSummary(): CachedUserSummary | null {
  try {
    const raw = localStorage.getItem(USER_SUMMARY_KEY)
    if (!raw) return null
    const parsed = JSON.parse(raw) as Partial<CachedUserSummary>
    if (typeof parsed.id !== 'string' || typeof parsed.name !== 'string') return null
    return {
      id: parsed.id,
      name: parsed.name,
      isAdmin: parsed.isAdmin === true,
    }
  } catch {
    return null
  }
}

function writeCachedUserSummary(user: Pick<User, 'Id' | 'Name' | 'Policy'>) {
  try {
    const summary: CachedUserSummary = {
      id: user.Id,
      name: user.Name,
      isAdmin: user.Policy?.IsAdministrator === true,
    }
    localStorage.setItem(USER_SUMMARY_KEY, JSON.stringify(summary))
  } catch {
    // Ignore storage quota errors.
  }
}

/// 给图片 URL 附加 api_key 参数（<img src> 不能带自定义 header）
export function imageUrl(path: string): string {
  const token = localStorage.getItem('token')
  if (!token) return path
  const sep = path.includes('?') ? '&' : '?'
  return `${path}${sep}api_key=${encodeURIComponent(token)}`
}

export interface PlaybackTrackPreferences {
  AudioLanguageOrder: string[]
  SubtitleLanguageOrder: string[]
  SubtitleMode: string
  PreferExternalSubtitles: boolean
  PreferAssSubtitles: boolean
  PreferTextSubtitles: boolean
}

export interface UserConfiguration {
  AudioLanguagePreference?: string
  PlayDefaultAudioTrack: boolean
  SubtitleLanguagePreference?: string
  DisplayMissingEpisodes: boolean
  SubtitleMode: string
  HidePlayedInLatest: boolean
  RememberAudioSelections: boolean
  RememberSubtitleSelections: boolean
  EnableNextEpisodeAutoPlay: boolean
  ResumeRewindSeconds: number
  IntroSkipMode: string
  EnableLocalPassword: boolean
  OrderedViews?: string[]
  MyMediaExcludes?: string[]
  LinlangAudioLanguageOrder?: string[] | null
  LinlangSubtitleLanguageOrder?: string[] | null
  LinlangPreferExternalSubtitles?: boolean | null
  LinlangPreferAssSubtitles?: boolean | null
  LinlangPreferTextSubtitles?: boolean | null
  LinlangCustomSubtitleMode?: boolean | null
}

export interface UserPolicy {
  IsAdministrator: boolean
  IsHidden: boolean
  IsHiddenRemotely: boolean
  IsDisabled: boolean
  EnableUserPreferenceAccess: boolean
  EnableRemoteControlOfOtherUsers: boolean
  EnableSharedDeviceControl: boolean
  EnableRemoteAccess: boolean
  EnableMediaPlayback: boolean
  EnableAudioPlaybackTranscoding: boolean
  EnableVideoPlaybackTranscoding: boolean
  EnablePlaybackRemuxing: boolean
  EnableContentDeletion: boolean
  EnableContentDownloading: boolean
  EnableSubtitleDownloading: boolean
  EnableSubtitleManagement: boolean
  EnableSyncTranscoding: boolean
  EnableMediaConversion: boolean
  SimultaneousStreamLimit: number
  MaxParentalRating?: number | null
  BlockedTags?: string[]
  EnableAllDevices: boolean
  EnabledDevices?: string[]
  EnableAllChannels: boolean
  EnableAllFolders: boolean
  EnabledFolders?: string[]
  BlockedFolders?: string[] | null
  InvalidLoginAttemptCount: number
  EnablePublicSharing: boolean
  RemoteClientBitrateLimit: number
}

export interface ParentalRatingOption {
  Name: string
  Value: number
}

export interface User {
  Id: string
  Name: string
  ServerId?: string
  Prefix?: string
  DateCreated?: string
  HasPassword: boolean
  HasConfiguredPassword: boolean
  LastLoginDate?: string
  LastActivityDate?: string
  PrimaryImageTag?: string
  PrimaryImageAspectRatio?: number
  Configuration?: UserConfiguration
  Policy?: UserPolicy
}

export interface SystemInfo {
  ServerName: string
  Version: string
  Id: string
  OperatingSystem: string
  StartupWizardCompleted: boolean
  LocalAddress?: string
  LocalAddresses?: string[]
  WanAddress?: string
  HasUpdateAvailable?: boolean
  OperatingSystemDisplayName?: string
  CanSelfRestart?: boolean
}

export function formatVersionBadge(version: string): string {
  const normalized = version.trim().replace(/^v+/i, '')
  return normalized ? `v${normalized}` : ''
}

export interface CloudDrivePathMappings {
  Mappings: CloudDrivePathMapping[]
  Error?: string
}

interface NotificationTypeInfo {
  Id: string
  Name: string
  Enabled: boolean
  CategoryId: string
  CategoryName: string
}

export interface NotificationCategoryInfo {
  Id: string
  Name: string
  Events: NotificationTypeInfo[]
}

interface NotificationSamplePart {
  ContentType: string
  Name?: string
  Body: string
}

export interface NotificationSampleInfo {
  ContentType: string
  Parts: NotificationSamplePart[]
}

export interface CloudDriveInfo {
  PluginVersion: string
  ServerKind: string
  CloudDriveUrl: string
  Connected: boolean
  Authenticated: boolean
  CloudDriveVersion: string
  AccountName: string
  Error?: string
}

export interface CloudDriveMonitorStatus {
  Enabled: boolean
  Running: boolean
  Connected: boolean
  ChangesReceived: number
  PathsReported: number
  LastChangeUtc?: string
  LastError?: string
  Recent: string[]
}

export interface CloudDrivePrefetchStatus {
  Enabled: boolean
  Running: boolean
  HeadMegabytes: number
  Starts: number
  NextFileHints: number
  ReadersClosed: number
  DirectSkips: number
  DirectPaths: number
  LastError?: string
  Recent: string[]
}

interface InitialSetupStatus {
  NeedsInitialAdmin: boolean
}

export type VirtualLibraryMode = 'rules' | 'taste_recommend' | 'external_list'
export type VirtualResolutionFilter = 'any' | '4k' | 'hd'
export type VirtualHdrFilter = 'any' | 'hdr' | 'dolby_vision' | 'hdr10'
export type VirtualWatchedFilter = 'any' | 'unplayed' | 'played' | 'favorite'
export type VirtualRandomPickEvery = 'none' | 'day' | 'week'

export interface VirtualLibraryConfig {
  Mode: VirtualLibraryMode
  SourceLibraryIds: string[]
  Genres: string[]
  ExcludeGenres: string[]
  Tags: string[]
  ExcludeTags: string[]
  MinYear?: number | null
  MaxYear?: number | null
  MinCommunityRating?: number | null
  MaxCommunityRating?: number | null
  MinRuntimeMinutes?: number | null
  MaxRuntimeMinutes?: number | null
  ProductionLocations: string[]
  Studios: string[]
  People: string[]
  Resolution: VirtualResolutionFilter
  HdrMode: VirtualHdrFilter
  AddedWithinDays?: number | null
  WatchedFilter: VirtualWatchedFilter
  TasteSeedDays: number
  DefaultSortBy: string
  DefaultSortOrder: string
  RandomPickEvery: VirtualRandomPickEvery
  MaxItems?: number | null
  PinnedItemIds: string[]
  ExternalListId?: string | null
}

export interface VirtualLibrary {
  Id: string
  Name: string
  CollectionType: string
  PrimaryImageTag?: string | null
  CreatedAt: string
  Config: VirtualLibraryConfig
}

export interface UpsertVirtualLibraryRequest {
  Name: string
  CollectionType: string
  Config: VirtualLibraryConfig
}

export interface VirtualLibraryPreviewRequest {
  CollectionType: string
  Config: VirtualLibraryConfig
  Limit?: number | null
}

export interface VirtualLibraryPreviewItem {
  Id: string
  Name: string
  Type: string
  ProductionYear?: number | null
  CommunityRating?: number | null
  RunTimeMinutes?: number | null
  PrimaryImageTag?: string | null
}

export interface VirtualLibraryPreviewResponse {
  TotalRecordCount: number
  Items: VirtualLibraryPreviewItem[]
}

export interface VirtualLibraryTemplate {
  Id: string
  Name: string
  Description: string
  CollectionType: string
  Config: VirtualLibraryConfig
}

export type ExternalListProvider = 'mdblist' | 'tmdb_list'
export type ExternalListOutputMode = 'virtual_library' | 'collection'

export interface ExternalList {
  Id: string
  Name: string
  Provider: ExternalListProvider
  SourceUrl: string
  SourceListId: string
  OutputMode: ExternalListOutputMode
  TargetLibraryId?: string | null
  TargetCollectionId?: string | null
  ShowMissingItems: boolean
  CollectionType: string
  SourceLibraryIds: string[]
  PinnedItemIds: string[]
  MaxItems?: number | null
  AutoRefreshHours: number
  Enabled: boolean
  LastSyncedAt?: string | null
  LastSyncStatus: string
  LastError?: string | null
  TotalEntries: number
  MatchedEntries: number
  CreatedAt: string
}

export interface CreateExternalListRequest {
  Name: string
  Provider: ExternalListProvider
  SourceUrl: string
  SourceListId: string
  OutputMode: ExternalListOutputMode
  ShowMissingItems: boolean
  CollectionType: string
  SourceLibraryIds: string[]
  PinnedItemIds: string[]
  MaxItems?: number | null
  AutoRefreshHours: number
  Enabled: boolean
  SyncNow: boolean
}

export interface UpdateExternalListRequest {
  Name: string
  Provider: ExternalListProvider
  SourceUrl: string
  SourceListId: string
  ShowMissingItems: boolean
  CollectionType: string
  SourceLibraryIds: string[]
  PinnedItemIds: string[]
  MaxItems?: number | null
  AutoRefreshHours: number
  Enabled: boolean
}

export interface ExternalListSyncResponse {
  List: ExternalList
  TotalEntries: number
  MatchedEntries: number
  SyncedCollectionItems?: number | null
}

export interface ExternalListPreset {
  Id: string
  Name: string
  Description: string
  Provider: ExternalListProvider
  SourceUrl: string
  SourceListId: string
  CollectionType: string
  ShowMissingItems: boolean
}

export interface Library {
  Id: string
  Guid?: string
  Name: string
  CollectionType: string
  Locations: string[]
  ItemId?: string
  PrimaryImageItemId?: string | null
  PrimaryImageTag?: string | null
  LibraryOptions?: LibraryOptions
  IsVirtual?: boolean
  VirtualLibraryConfig?: VirtualLibraryConfig
}

interface LibraryDisplayPreferences {
  Items: Library[]
  OrderedViews: string[]
  DisplayOrder?: string[]
}

export interface MediaPathInfo {
  Path: string
  NetworkPath?: string
  Username?: string
  Password?: string
}

interface PlayState {
  CanSeek: boolean
  IsPaused: boolean
  IsMuted: boolean
  RepeatMode: string
  PositionTicks?: number
}

interface NowPlayingItem {
  Name: string
  Type: string
  Id?: string
  SeriesName?: string
  SeasonName?: string
  RunTimeTicks?: number
  ProductionYear?: number
}

interface UserData {
  PlaybackPositionTicks?: number
  PlayCount?: number
  IsFavorite?: boolean
  Played?: boolean
  PlayedPercentage?: number
  LastPlayedDate?: string
}

interface MediaStreamInfo {
  Type?: string
  Codec?: string
  Language?: string
  Width?: number
  Height?: number
  Channels?: number
  SampleRate?: number
  AverageFrameRate?: number
  IsDefault?: boolean
  IsExternal?: boolean
  Index?: number
  Title?: string
}

export interface BaseItem {
  Id: string
  Name: string
  Type: string
  CanDelete?: boolean
  OriginalTitle?: string
  SortName?: string
  Tags?: string[]
  LockData?: boolean
  LockedFields?: string[]
  IsFolder?: boolean
  CollectionType?: string
  ParentId?: string
  SeriesId?: string
  SeriesName?: string
  SeasonName?: string
  IndexNumber?: number
  ParentIndexNumber?: number
  DateModified?: string
  ProductionYear?: number
  PremiereDate?: string
  Overview?: string
  Tagline?: string
  TagLine?: string
  Taglines?: string[]
  OfficialRating?: string
  CommunityRating?: number
  RunTimeTicks?: number
  ImageTags?: Record<string, string>
  BackdropImageTags?: string[]
  ParentBackdropImageTags?: string[]
  ParentBackdropItemId?: string
  PrimaryImageItemId?: string
  PrimaryImageTag?: string
  SeriesPrimaryImageTag?: string
  SeriesPrimaryImageItemId?: string
  UserData?: UserData
  Genres?: string[]
  Studios?: Array<{ Name: string }>
  People?: Array<{ Name: string; Role?: string; Type?: string }>
  ProviderIds?: Record<string, string>
  MediaSources?: unknown[]
  MediaStreams?: MediaStreamInfo[]
  Path?: string
  Container?: string
  Width?: number
  Height?: number
  Size?: number
  ChildCount?: number
  RecursiveItemCount?: number
  EndDate?: string
  Status?: string
  PlaylistItemId?: string
}

export type ItemMetadataUpdate = Partial<Pick<BaseItem,
  | 'Name' | 'OriginalTitle' | 'SortName' | 'OfficialRating' | 'Tagline' | 'Taglines'
  | 'Overview' | 'Genres' | 'Tags' | 'ProviderIds' | 'LockData' | 'LockedFields'
>> & {
  ProductionYear?: number | null
  CommunityRating?: number | null
}

interface QueryResult<T> {
  Items: T[]
  TotalRecordCount: number
}

export interface Session {
  Id: string
  UserId?: string
  UserName?: string
  Client?: string
  DeviceName?: string
  DeviceId?: string
  ApplicationVersion?: string
  LastActivityDate: string
  RemoteEndPoint?: string
  Protocol?: string
  PlayableMediaTypes?: string[]
  ServerId?: string
  InternalDeviceId?: number
  SupportedCommands?: string[]
  SupportsRemoteControl?: boolean
  AdditionalUsers?: unknown[]
  PlayState?: PlayState
  NowPlayingItem?: NowPlayingItem
}

export interface ScheduledTask {
  Id: string
  Key?: string
  Name: string
  Description?: string
  Category?: string
  IsHidden?: boolean
  State: 'Idle' | 'Running' | 'Cancelling'
  CurrentProgressPercentage?: number
  LastExecutionResult?: {
    Status: string
    StartTimeUtc: string
    EndTimeUtc: string
    ErrorMessage?: string
    Name?: string
    Key?: string
    Id?: string
  }
  Triggers?: Array<{
    Type: string
    IntervalTicks?: number
    TimeOfDayTicks?: number
    DayOfWeek?: string
    MaxRuntimeTicks?: number | null
  }>
}

export interface LogFile {
  Name: string
  Size: number
  DateCreated: string | null
  DateModified: string | null
}

export interface Playlist {
  Id: string
  Name: string
  UserId?: string
  MediaType?: string
}

export interface ApiKey {
  Id?: number
  AccessToken: string
  AppName: string
  AppVersion?: string
  DeviceName?: string
  UserId?: number | string
  DateCreated: string
  DateLastActivity?: string
  IsActive?: boolean
  UserName?: string
}

export interface Device {
  Id: string
  Name: string
  ReportedDeviceId?: string
  LastUserName?: string
  AppName?: string
  AppVersion?: string
  LastUserId?: string
  DateLastActivity?: string
  IconUrl?: string
  IpAddress?: string
}

export interface ActivityEntry {
  Id: number
  Name: string
  Overview?: string
  ShortOverview?: string
  Type: string
  UserId?: string
  UserName?: string
  Date: string
  Severity: string
}

export interface RemoteSubtitle {
  Id: string
  ProviderName: string
  Name: string
  Format: string
  Language?: string
  Comment?: string
  CommunityRating?: number
  DownloadCount?: number
  IsPerfectMatch?: boolean
  IsForced?: boolean
  IsHearingImpaired?: boolean
}

// 设置页会把 /Linlang/MetadataProviders 的字段合并到 /System/Configuration 的响应中。
export interface ServerConfiguration extends Partial<MetadataProviderSettings> {
  ServerName: string
  EnableUPnP?: boolean
  PublicPort?: number
  HttpServerPortNumber?: number
  EnableHttps?: boolean
  EnableRemoteAccess?: boolean
  PreferredMetadataLanguage?: string
  MetadataCountryCode?: string
  UICulture?: string
  LogLevel?: string
  LogFileRetentionDays?: number
  CachePath?: string
  LoginDisclaimer?: string
  CustomCss?: string
  ProxyHeaderMode?: string
  LocalNetworkSubnets?: string[]
  LocalNetworkAddresses?: string[]
  RemoteIPFilter?: string[]
  RemoteClientBitrateLimit?: number
  LibraryMonitorDelaySeconds?: number
  SimultaneousStreamLimit?: number
  MaxConcurrentTranscodes?: number
  ImageRenderConcurrency?: number
  ItemDetailCacheLimit?: number
  ItemDtoConcurrency?: number
  PasswordVerificationConcurrency?: number
  DatabaseMaxConnections?: number
  ActiveDatabaseMaxConnections?: number
  DatabaseMaxConnectionsEnvOverride?: boolean
  HardwareAcceleration?: string
  EnableHardwareEncoding?: boolean
  AllowHwTranscodeSoftwareFallback?: boolean
  EnableSubtitleExtraction?: boolean
  EnableOnTheFlyAttachmentExtraction?: boolean
  PlaybackTrackPreferences?: PlaybackTrackPreferences
  EnableLanDiscovery?: boolean
  LanDiscoveryAdvertiseUrl?: string
  ScanDeleteProtectMinItems?: number
  ScanDeleteProtectMaxRatioPercent?: number
  SortRemoveWords?: string[]
  EnableCaseSensitiveItemIds?: boolean
  DownloadImagesInAdvance?: boolean
  SaveLocalMetadata?: boolean
  [key: string]: unknown
}

export interface LocalizationOption {
  Name: string
  Value: string
}

export interface LocalizationCountry {
  Name: string
  DisplayName?: string
  EnglishName?: string
  TwoLetterISORegionName?: string
  ThreeLetterISORegionName?: string
}

export interface ItemCounts {
  MovieCount?: number
  SeriesCount?: number
  EpisodeCount?: number
  ArtistCount?: number
  ProgramCount?: number
  TrailerCount?: number
  SongCount?: number
  AlbumCount?: number
  MusicVideoCount?: number
  BoxSetCount?: number
  BookCount?: number
  ItemCount?: number
}

function getOrCreateDeviceId(): string {
  const storageKey = 'linlang-admin-device-id'
  let deviceId = localStorage.getItem(storageKey)
  if (!deviceId) {
    deviceId = typeof globalThis.crypto?.randomUUID === 'function'
      ? globalThis.crypto.randomUUID()
      : `${Date.now().toString(36)}-${Math.random().toString(36).slice(2)}`
    localStorage.setItem(storageKey, deviceId)
  }
  return deviceId
}

interface AdminWsEvent {
  MessageType: string
  Data?: Record<string, unknown>
  MessageId?: string
}

type AdminEventListener = (event: AdminWsEvent) => void

const adminEventListeners = new Set<AdminEventListener>()
let adminWs: WebSocket | null = null
let adminWsReconnectTimer: number | undefined
let adminWsIdleCloseTimer: number | undefined
let adminWsAttempts = 0

function closeAdminEventsSocket() {
  if (adminWsReconnectTimer !== undefined) {
    window.clearTimeout(adminWsReconnectTimer)
    adminWsReconnectTimer = undefined
  }
  if (adminWsIdleCloseTimer !== undefined) {
    window.clearTimeout(adminWsIdleCloseTimer)
    adminWsIdleCloseTimer = undefined
  }
  if (adminWs) {
    const ws = adminWs
    adminWs = null
    closeSocket(ws)
  }
  adminWsAttempts = 0
}

function connectAdminEvents() {
  if (adminWsIdleCloseTimer !== undefined) {
    window.clearTimeout(adminWsIdleCloseTimer)
    adminWsIdleCloseTimer = undefined
  }
  if (adminWs || adminEventListeners.size === 0) return
  const token = localStorage.getItem('token')
  if (!token) return
  const protocol = window.location.protocol === 'https:' ? 'wss:' : 'ws:'
  const deviceId = getOrCreateDeviceId()
  const path = `/socket?api_key=${encodeURIComponent(token)}&deviceId=${encodeURIComponent(deviceId)}`
  const ws = new WebSocket(`${protocol}//${window.location.host}${path}`)
  adminWs = ws
  ws.onopen = () => {
    const wasReconnect = adminWsAttempts > 0
    adminWsAttempts = 0
    if (adminWs !== ws || adminEventListeners.size === 0) {
      ws.close()
      return
    }
    if (wasReconnect) {
      const reconnectEvent: AdminWsEvent = { MessageType: 'AdminEventsReconnected' }
      adminEventListeners.forEach(listener => listener(reconnectEvent))
    }
  }
  ws.onmessage = event => {
    try {
      const parsed = JSON.parse(String(event.data)) as AdminWsEvent
      if (!parsed || typeof parsed.MessageType !== 'string') return
      adminEventListeners.forEach(listener => listener(parsed))
    } catch {
      // Ignore malformed messages without tearing down the shared socket.
    }
  }
  ws.onerror = () => {
    if (ws.readyState === WebSocket.OPEN) ws.close()
  }
  ws.onclose = () => {
    if (adminWs === ws) adminWs = null
    if (adminEventListeners.size === 0 || !localStorage.getItem('token')) return
    adminWsAttempts += 1
    const delay = Math.min(1000 * 2 ** adminWsAttempts, 10000)
    adminWsReconnectTimer = window.setTimeout(() => {
      adminWsReconnectTimer = undefined
      connectAdminEvents()
    }, delay)
  }
}

export function subscribeAdminEvents(listener: AdminEventListener): () => void {
  adminEventListeners.add(listener)
  connectAdminEvents()
  return () => {
    adminEventListeners.delete(listener)
    if (adminEventListeners.size === 0 && adminWsIdleCloseTimer === undefined) {
      adminWsIdleCloseTimer = window.setTimeout(() => {
        adminWsIdleCloseTimer = undefined
        if (adminEventListeners.size === 0) {
          closeAdminEventsSocket()
        }
      }, 300)
    }
  }
}

export function isAdminEventsConnected(): boolean {
  return adminWs?.readyState === WebSocket.OPEN
}

let authGeneration = 0
let authToken: string | null = null

function currentAuthGeneration() {
  const token = localStorage.getItem('token')
  if (token !== authToken) {
    authGeneration++
    authToken = token
  }
  return authGeneration
}

function getAuthHeader(token: string | null): string {
  const deviceId = getOrCreateDeviceId()
  const base = `MediaBrowser Client="Linlang Admin", Device="Browser", DeviceId="${deviceId}", Version="1.0"`
  return token ? `${base}, Token="${token}"` : base
}

function clearStoredAuth() {
  closeAdminEventsSocket()
  clearViewCache()
  authGeneration++
  authToken = null
  localStorage.removeItem('token')
  localStorage.removeItem('userId')
  localStorage.removeItem('serverId')
  localStorage.removeItem(USER_SUMMARY_KEY)
}

export class ApiError extends Error {
  constructor(readonly status: number, message: string) {
    super(message)
    this.name = 'ApiError'
  }
}

async function responseError(res: Response): Promise<ApiError> {
  const text = await res.text().catch(() => '')
  if (text) {
    try {
      const body = JSON.parse(text) as Record<string, unknown>
      const message = body.message ?? body.Message ?? body.error ?? body.Error
      if (typeof message === 'string' && message.trim()) return new ApiError(res.status, message)
    } catch {
      return new ApiError(res.status, text)
    }
  }
  return new ApiError(res.status, res.statusText || `HTTP ${res.status}`)
}

function handleUnauthorized(res: Response, path: string) {
  if (res.status !== 401 || path === '/Users/AuthenticateByName' || !localStorage.getItem('token')) return
  clearStoredAuth()
  if (window.location.pathname !== '/web/login') window.location.assign('/web/login')
}

async function authenticatedFetch(path: string, init: RequestInit = {}): Promise<Response> {
  const generation = currentAuthGeneration()
  const headers = new Headers(init.headers)
  headers.set('X-Emby-Authorization', getAuthHeader(authToken))
  const res = await fetch(`${BASE}${path}`, { ...init, headers })
  if (!res.ok) {
    if (generation === currentAuthGeneration()) handleUnauthorized(res, path)
    throw await responseError(res)
  }
  return res
}

async function request<T>(method: string, path: string, body?: unknown): Promise<T> {
  const headers: Record<string, string> = { Accept: 'application/json' }
  if (body !== undefined) headers['Content-Type'] = 'application/json'
  const res = await authenticatedFetch(path, {
    method,
    headers,
    body: body === undefined ? undefined : JSON.stringify(body),
  })
  if (res.status === 204) return undefined as T
  const text = await res.text()
  if (!text) return undefined as T
  try {
    return JSON.parse(text) as T
  } catch {
    throw new Error(`服务器为 ${path} 返回了无效的 JSON`)
  }
}

function noBody<T>(method: 'GET' | 'POST' | 'DELETE', path: string) {
  return async () => request<T>(method, path)
}

function postBody<B, T>(path: string) {
  return async (body: B) => request<T>('POST', path, body)
}

// 播放统计页面使用 camelCase，查询参数使用生成的 PascalCase 字段。
type PlaybackParams<T> = { [K in keyof T as Uncapitalize<K & string>]: T[K] }

function queryString(params: Record<string, string | number | boolean | undefined | null>): string {
  const qs = new URLSearchParams()
  Object.entries(params).forEach(([key, value]) => {
    if (value === undefined || value === null || value === '') return
    qs.set(key, String(value))
  })
  const text = qs.toString()
  return text ? `?${text}` : ''
}

function currentUserId(): string {
  return localStorage.getItem('userId') || ''
}

async function requestBytes(method: string, path: string, body: BodyInit, contentType: string): Promise<void> {
  await authenticatedFetch(path, { method, headers: { 'Content-Type': contentType }, body })
}

export const api = {
  // 认证
  async login(username: string, password: string) {
    const result = await request<{ AccessToken: string; User: User; ServerId: string }>(
      'POST', '/Users/AuthenticateByName', { Username: username, Pw: password }
    )
    clearViewCache()
    authGeneration++
    authToken = result.AccessToken
    localStorage.setItem('token', result.AccessToken)
    localStorage.setItem('userId', result.User.Id)
    localStorage.setItem('serverId', result.ServerId)
    writeCachedUserSummary(result.User)
    return result
  },

  async logout() {
    const generation = currentAuthGeneration()
    try {
      await request('POST', '/Sessions/Logout')
    } finally {
      if (generation === currentAuthGeneration()) clearStoredAuth()
    }
  },

  isLoggedIn() {
    return !!localStorage.getItem('token')
  },

  getCurrentUserId() {
    return currentUserId()
  },

  getCachedUserSummary(): CachedUserSummary | null {
    const userId = currentUserId()
    const summary = readCachedUserSummary()
    if (!summary || (userId && summary.id !== userId)) return null
    return summary
  },

  getInitialSetupStatus: noBody<InitialSetupStatus>('GET', '/Setup/Status'),

  async createInitialAdministrator(username: string, password: string): Promise<void> {
    return request('POST', '/Setup/InitialAdmin', { Username: username, Password: password })
  },

  // 系统
  getSystemInfo: noBody<SystemInfo>('GET', '/System/Info'),

  // 用户
  async getUsers(startIndex = 0, limit = 50): Promise<{ Items: User[]; TotalRecordCount: number }> {
    return request('GET', `/Users/Query${queryString({ StartIndex: startIndex, Limit: limit })}`)
  },

  async getUser(id: string): Promise<User> {
    const user = await request<User>('GET', `/Users/${id}`)
    if (id === currentUserId()) {
      writeCachedUserSummary(user)
    }
    return user
  },

  async createUser(name: string, password: string): Promise<User> {
    const user = await request<User>('POST', '/Users/New', { Name: name })
    if (password) {
      try {
        await request('POST', `/Users/${user.Id}/Password`, { NewPw: password })
      } catch (err) {
        const reason = err instanceof Error ? err.message : '未知错误'
        try {
          await request('DELETE', `/Users/${user.Id}`)
        } catch {
          throw new Error(`用户「${name}」已创建，但密码设置失败（${reason}），请在用户列表中手动重设密码`)
        }
        throw new Error(`密码设置失败，已回滚用户创建：${reason}`)
      }
    }
    return user
  },

  async deleteUser(id: string) {
    return request('DELETE', `/Users/${id}`)
  },

  async updateUserPolicy(id: string, policy: Partial<UserPolicy>) {
    return request('POST', `/Users/${id}/Policy`, policy)
  },

  async updateUserConfiguration(id: string, configuration: Partial<UserConfiguration>) {
    return request('POST', `/Users/${id}/Configuration/Partial`, configuration)
  },

  async clearUserTrackSelections(userId: string, trackType: 'audio' | 'subtitle' | 'all' = 'all'): Promise<void> {
    return request('DELETE', `/Users/${encodeURIComponent(userId)}/TrackSelections/${encodeURIComponent(trackType)}`)
  },

  async getUserLibraryDisplayPreferences(id = currentUserId()): Promise<LibraryDisplayPreferences> {
    return request('GET', `/Users/${id}/Views/DisplayPreferences`)
  },

  async updateUserLibraryDisplayPreferences(id: string, orderedViews: string[], displayOrder: string[]) {
    return request('POST', `/Users/${id}/Views/DisplayPreferences`, {
      OrderedViews: orderedViews,
      DisplayOrder: displayOrder,
    })
  },

  getParentalRatings: noBody<ParentalRatingOption[]>('GET', '/Localization/ParentalRatings'),

  async updateUser(id: string, data: Partial<User>) {
    return request('POST', `/Users/${id}`, data)
  },

  async changePassword(id: string, currentPw: string, newPw: string) {
    return request('POST', `/Users/${id}/Password`, { CurrentPw: currentPw, NewPw: newPw })
  },

  // 媒体库
  getLibraries: noBody<{ Items: Library[] }>('GET', '/Library/VirtualFolders/Query'),

  async createLibrary(name: string, collectionType: string, paths: string[], libraryOptions?: Record<string, unknown>) {
    return request('POST', '/Library/VirtualFolders', {
      Name: name, CollectionType: collectionType, Paths: paths,
      RefreshLibrary: true,
      LibraryOptions: libraryOptions || {},
    })
  },

  async deleteLibrary(id: string) {
    return request('DELETE', `/Library/VirtualFolders?Id=${id}`)
  },

  async renameLibrary(id: string, newName: string) {
    return request('POST', '/Library/VirtualFolders/Name', { Id: id, NewName: newName })
  },

  async updateLibraryOptions(id: string, options: Record<string, unknown> | import('./types/library').LibraryOptions) {
    return request('POST', '/Library/VirtualFolders/LibraryOptions', { Id: id, LibraryOptions: options })
  },

  async addLibraryPath(id: string, pathInfo: MediaPathInfo, refreshLibrary = true): Promise<void> {
    return request('POST', '/Library/VirtualFolders/Paths', {
      Id: id,
      Path: pathInfo.Path,
      PathInfo: pathInfo,
      RefreshLibrary: refreshLibrary,
    })
  },

  async updateLibraryPath(id: string, pathInfo: MediaPathInfo): Promise<void> {
    return request('POST', '/Library/VirtualFolders/Paths/Update', { Id: id, PathInfo: pathInfo })
  },

  async removeLibraryPath(id: string, path: string, refreshLibrary = true): Promise<void> {
    return request('POST', '/Library/VirtualFolders/Paths/Delete', {
      Id: id,
      Path: path,
      RefreshLibrary: refreshLibrary,
    })
  },

  async refreshLibrary(directory?: string, libraryId?: string) {
    const params = new URLSearchParams()
    if (directory) params.set('Directory', directory)
    if (libraryId) params.set('LibraryId', libraryId)
    const query = params.size > 0 ? `?${params.toString()}` : ''
    return request('POST', `/Library/Refresh${query}`)
  },

  // 虚拟媒体库
  getVirtualLibraries: noBody<{ Items: VirtualLibrary[] }>('GET', '/Linlang/VirtualLibraries'),

  getVirtualLibraryTemplates: noBody<{ Items: VirtualLibraryTemplate[] }>('GET', '/Linlang/VirtualLibraries/Templates'),

  createVirtualLibrary: postBody<UpsertVirtualLibraryRequest, VirtualLibrary>('/Linlang/VirtualLibraries'),

  async updateVirtualLibrary(id: string, payload: UpsertVirtualLibraryRequest): Promise<VirtualLibrary> {
    return request('PUT', `/Linlang/VirtualLibraries/${encodeURIComponent(id)}`, payload)
  },

  async deleteVirtualLibrary(id: string): Promise<void> {
    return request('DELETE', `/Linlang/VirtualLibraries/${encodeURIComponent(id)}`)
  },

  previewVirtualLibrary: postBody<VirtualLibraryPreviewRequest, VirtualLibraryPreviewResponse>('/Linlang/VirtualLibraries/Preview'),

  // 外部榜单
  getExternalLists: noBody<{ Items: ExternalList[] }>('GET', '/Linlang/ExternalLists'),

  getExternalListPresets: noBody<{ Items: ExternalListPreset[] }>('GET', '/Linlang/ExternalLists/Presets'),

  createExternalList: postBody<CreateExternalListRequest, ExternalList>('/Linlang/ExternalLists'),

  async updateExternalList(id: string, payload: UpdateExternalListRequest): Promise<ExternalList> {
    return request('PUT', `/Linlang/ExternalLists/${encodeURIComponent(id)}`, payload)
  },

  async deleteExternalList(id: string, deleteTarget?: boolean): Promise<void> {
    return request(
      'DELETE',
      `/Linlang/ExternalLists/${encodeURIComponent(id)}${queryString({ DeleteTarget: deleteTarget })}`,
    )
  },

  async syncExternalList(id: string): Promise<ExternalListSyncResponse> {
    return request('POST', `/Linlang/ExternalLists/${encodeURIComponent(id)}/Sync`)
  },

  // 媒体库与合集封面生成器
  coverGenerator: {
    getConfig: noBody<UiCoverGeneratorConfigResponse>('GET', '/Linlang/CoverGenerator/Config'),

    saveConfig: postBody<CoverGeneratorConfigUpdateRequest, UiCoverGeneratorConfigResponse>('/Linlang/CoverGenerator/Config'),

    async previewCover(payload: CoverPreviewPayload, signal?: AbortSignal): Promise<Blob> {
      const res = await authenticatedFetch('/Linlang/CoverGenerator/Preview', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify(payload),
        signal,
      })
      return res.blob()
    },

    generateCover: postBody<CoverPreviewPayload & { SaveConfig?: boolean }, UiCoverGenerateResponse>('/Linlang/CoverGenerator/Generate'),

    generateBatch: postBody<UiCoverBatchGenerateRequest, UiCoverBatchGenerateResponse>('/Linlang/CoverGenerator/GenerateBatch'),

    async uploadFont(file: File): Promise<CoverFontInfo> {
      const form = new FormData()
      form.append('file', file, file.name)
      const res = await authenticatedFetch('/Linlang/CoverGenerator/Fonts', {
        method: 'POST',
        body: form,
      })
      const data = (await res.json()) as { Font: CoverFontInfo }
      return data.Font
    },

    async deleteFont(fontId: string): Promise<void> {
      await request<void>('DELETE', `/Linlang/CoverGenerator/Fonts/${encodeURIComponent(fontId)}`)
    },
  } satisfies CoverGeneratorApiAdapter,

  async getItemImages(id: string): Promise<Array<{ ImageType: string; ImageIndex?: number; Width?: number; Height?: number }>> {
    return request('GET', `/Items/${id}/Images`)
  },

  async uploadItemImage(id: string, imageType: string, file: File | Blob) {
    return requestBytes('POST', `/Items/${id}/Images/${imageType}`, file, file.type || 'application/octet-stream')
  },

  async deleteItemImage(id: string, imageType: string, index?: number): Promise<void> {
    const suffix = index === undefined ? '' : `/${index}`
    return request('DELETE', `/Items/${id}/Images/${imageType}${suffix}`)
  },

  getMetadataIssues(params: MetadataIssueQuery) {
    return request<MetadataIssuePage>('GET', `/Linlang/Metadata/Issues${queryString(params)}`)
  },

  retryFailedMetadata: postBody<MetadataRetryRequest, MetadataRetryResult>('/Linlang/Metadata/RetryFailed'),

  async updateItemMetadata(id: string, item: ItemMetadataUpdate): Promise<void> {
    return request('POST', `/Items/${id}`, item)
  },

  // 刮削
  async refreshItemMetadata(id: string, replaceAll = false, recursive = false): Promise<void> {
    const mode = replaceAll ? 'FullRefresh' : 'Default'
    return request('POST', `/Items/${id}/Refresh${queryString({
      Recursive: recursive,
      MetadataRefreshMode: mode,
      ImageRefreshMode: mode,
      ReplaceAllMetadata: replaceAll,
      ReplaceAllImages: replaceAll,
    })}`)
  },

  async searchRemote(
    itemType: 'Movie' | 'Series',
    name: string,
    year?: number,
    itemId?: string,
    searchProviderName?: string,
  ) {
    const endpoint = itemType === 'Series' ? '/Items/RemoteSearch/Series' : '/Items/RemoteSearch/Movie'
    return request<Array<{
      Name: string
      ProductionYear?: number
      ImageUrl?: string
      Overview?: string
      SearchProviderName?: string
      ProviderIds: Record<string, string>
    }>>('POST', endpoint, {
      SearchInfo: { Name: name, Year: year, ItemId: itemId },
      SearchProviderName: searchProviderName || undefined,
      IncludeDisabledProviders: Boolean(searchProviderName),
    })
  },

  async applySearchResult(
    id: string,
    providerIds: Record<string, string>,
    searchResultType?: 'Series',
  ): Promise<void> {
    return request('POST', `/Items/RemoteSearch/Apply/${id}`, {
      ProviderIds: providerIds,
      SearchResultType: searchResultType,
    })
  },

  async getRemoteImages(id: string, imageType?: string) {
    const params = imageType ? `?Type=${imageType}` : ''
    return request<{ Images: Array<{ Url: string; ThumbnailUrl?: string; Type: string; Width?: number; Height?: number; Language?: string; CommunityRating?: number }>; TotalRecordCount: number }>('GET', `/Items/${id}/RemoteImages${params}`)
  },

  async downloadRemoteImage(id: string, url: string, imageType: string, providerName?: string): Promise<void> {
    return request('POST', `/Items/${id}/RemoteImages/Download${queryString({
      Wait: true,
      Type: imageType,
      ProviderName: providerName,
      ImageUrl: url,
    })}`)
  },

  async searchRemoteSubtitles(id: string, language: string): Promise<RemoteSubtitle[]> {
    return request('GET', `/Items/${id}/RemoteSearch/Subtitles/${encodeURIComponent(language)}`)
  },

  async downloadRemoteSubtitle(id: string, subtitleId: string): Promise<void> {
    return request('POST', `/Items/${id}/RemoteSearch/Subtitles/${encodeURIComponent(subtitleId)}`)
  },

  async uploadSubtitle(id: string, file: File, language = 'und'): Promise<void> {
    const bytes = new Uint8Array(await file.arrayBuffer())
    const payload = buildSubtitleUploadPayload(file.name, bytes, language)
    return request('POST', `/Items/${id}/Subtitles`, payload)
  },

  async deleteSubtitle(id: string, index: number): Promise<void> {
    return request('DELETE', `/Items/${id}/Subtitles/${index}`)
  },

  async setFavorite(id: string, favorite: boolean, userId = currentUserId()) {
    return request(favorite ? 'POST' : 'DELETE', `/Users/${userId}/FavoriteItems/${id}`)
  },

  async setPlayed(id: string, played: boolean, userId = currentUserId()) {
    return request(played ? 'POST' : 'DELETE', `/Users/${userId}/PlayedItems/${id}`)
  },

  async addPlaylistItems(playlistId: string, itemIds: string[], userId = currentUserId()) {
    return request('POST', `/Playlists/${playlistId}/Items${queryString({ Ids: itemIds.join(','), UserId: userId })}`)
  },

  async getPlaylists(startIndex = 0, limit = 50): Promise<QueryResult<Playlist>> {
    const result = await api.getItems({
      IncludeItemTypes: 'Playlist', Recursive: true, SortBy: 'SortName', StartIndex: startIndex, Limit: limit,
    })
    return result as QueryResult<Playlist>
  },

  async getPlaylistItems(id: string, startIndex = 0, limit = 50): Promise<QueryResult<BaseItem>> {
    return request('GET', `/Playlists/${id}/Items${queryString({ StartIndex: startIndex, Limit: limit })}`)
  },

  async createPlaylist(name: string, mediaType = 'Video') {
    return request<{ Id?: string }>('POST', `/Playlists${queryString({
      Name: name,
      MediaType: mediaType,
      UserId: currentUserId(),
    })}`)
  },

  async deletePlaylist(id: string) {
    return request('POST', `/Items/${id}/Delete`)
  },

  async removePlaylistItems(id: string, entryIds: string[]) {
    return request('DELETE', `/Playlists/${id}/Items${queryString({ EntryIds: entryIds.join(',') })}`)
  },

  async createCollection(name: string, itemIds: string[], isLocked = false) {
    return request('POST', `/Collections${queryString({ Name: name, Ids: itemIds.join(','), IsLocked: isLocked })}`)
  },

  async getCollections(startIndex = 0, limit = 50): Promise<QueryResult<BaseItem>> {
    return api.getItems({
      UserId: currentUserId(), IncludeItemTypes: 'BoxSet', Recursive: true, Fields: 'CanDelete',
      SortBy: 'SortName', StartIndex: startIndex, Limit: limit,
    })
  },

  async getCollectionItems(id: string, startIndex = 0, limit = 50): Promise<QueryResult<BaseItem>> {
    return api.getItems({
      UserId: currentUserId(), ParentId: id, Recursive: false, SortBy: 'SortName',
      StartIndex: startIndex, Limit: limit, Fields: 'RunTimeTicks,ImageTags',
    })
  },

  async addCollectionItems(id: string, itemIds: string[]) {
    return request('POST', `/Collections/${id}/Items${queryString({ Ids: itemIds.join(',') })}`)
  },

  async removeCollectionItems(id: string, itemIds: string[]) {
    return request('DELETE', `/Collections/${id}/Items${queryString({ Ids: itemIds.join(',') })}`)
  },

  async deleteCollection(id: string) {
    return request('DELETE', `/Items/${id}`)
  },

  // 会话
  getSessions: noBody<Session[]>('GET', '/Sessions'),

  async sendSessionCommand(id: string, name: string, commandArguments: Record<string, unknown> = {}) {
    return request('POST', `/Sessions/${id}/Command`, { Name: name, Arguments: commandArguments })
  },

  async sendSessionPlayState(id: string, command: 'Pause' | 'Unpause' | 'Stop' | 'Seek', body: Record<string, unknown> = {}) {
    return request('POST', `/Sessions/${id}/Playing/${command}`, body)
  },

  async sendSessionMessage(id: string, header: string, text: string, timeoutMs = 5000) {
    return request('POST', `/Sessions/${id}/Message${queryString({
      Header: header,
      Text: text,
      TimeoutMs: timeoutMs,
    })}`)
  },

  // 计划任务
  getScheduledTasks: noBody<ScheduledTask[]>('GET', '/ScheduledTasks'),

  async runTask(id: string) {
    return request('POST', `/ScheduledTasks/Running/${id}`)
  },

  async stopTask(id: string) {
    return request('DELETE', `/ScheduledTasks/Running/${id}`)
  },

  async updateTaskTriggers(id: string, triggers: NonNullable<ScheduledTask['Triggers']>) {
    return request('POST', `/ScheduledTasks/${encodeURIComponent(id)}/Triggers`, triggers)
  },

  // 日志
  getLogs: noBody<QueryResult<LogFile>>('GET', '/System/Logs/Query'),

  async getLogLines(name: string, startIndex: number, limit: number): Promise<QueryResult<string>> {
    return request('GET', `/System/Logs/${encodeURIComponent(name)}/Lines${queryString({
      StartIndex: startIndex,
      Limit: limit,
    })}`)
  },

  // API Keys
  getApiKeys: noBody<{ Items: ApiKey[] }>('GET', '/Auth/Keys'),

  async createApiKey(appName: string): Promise<void> {
    return request('POST', `/Auth/Keys?app=${encodeURIComponent(appName)}`)
  },

  async deleteApiKey(key: string) {
    return request('DELETE', `/Auth/Keys/${key}`)
  },

  // 设备
  async getDevices(params: { startIndex?: number; limit?: number; sortOrder?: string } = {}): Promise<QueryResult<Device>> {
    return request('GET', `/Devices${queryString({
      StartIndex: params.startIndex,
      Limit: params.limit,
      SortOrder: params.sortOrder,
    })}`)
  },

  async deleteDevice(id: string) {
    return request('DELETE', `/Devices?Id=${encodeURIComponent(id)}`)
  },

  async getDeviceOptions(id: string): Promise<{ CustomName?: string }> {
    return request('GET', `/Devices/Options${queryString({ Id: id })}`)
  },

  async updateDeviceOptions(id: string, options: { CustomName?: string }) {
    return request('POST', `/Devices/Options${queryString({ Id: id })}`, options)
  },

  async getDeviceInfo(id: string): Promise<Device> {
    return request('GET', `/Devices/Info${queryString({ Id: id })}`)
  },

  getItemCounts: noBody<ItemCounts>('GET', '/Items/Counts'),

  async getItems(params: Record<string, string | number | boolean | undefined | null>): Promise<QueryResult<BaseItem>> {
    return request('GET', `/Items${queryString(params)}`)
  },

  async getItem(id: string, fields?: string): Promise<BaseItem> {
    return request('GET', `/Users/${currentUserId()}/Items/${id}${queryString({ Fields: fields })}`)
  },

  async getUserViews(userId = currentUserId()): Promise<QueryResult<BaseItem>> {
    return request('GET', `/Users/${userId}/Views`)
  },

  async getLatestItems(userId = currentUserId(), params: Record<string, string | number | boolean | undefined | null> = {}): Promise<BaseItem[]> {
    return request('GET', `/Users/${userId}/Items/Latest${queryString(params)}`)
  },

  async getResumeItems(userId = currentUserId(), limit = 12, fields?: string): Promise<QueryResult<BaseItem>> {
    return request('GET', `/Users/${userId}/Items/Resume${queryString({ Limit: limit, Fields: fields })}`)
  },

  async getNextUp(userId = currentUserId(), limit = 12, fields?: string): Promise<QueryResult<BaseItem>> {
    return request('GET', `/Shows/NextUp${queryString({ UserId: userId, Limit: limit, Fields: fields })}`)
  },

  // 文件浏览器
  async getDirectoryContents(path: string): Promise<{ Name: string; Path: string; Type: 'Directory' | 'File' }[]> {
    return request('GET', `/Environment/DirectoryContents?Path=${encodeURIComponent(path)}&IncludeFiles=false`)
  },

  async getActivityLog(limit = 100): Promise<{ Items: ActivityEntry[]; TotalRecordCount: number }> {
    return request('GET', `/System/ActivityLog/Entries?Limit=${limit}`)
  },

  getLocalizationOptions: noBody<LocalizationOption[]>('GET', '/Localization/Options'),

  getLocalizationCountries: noBody<LocalizationCountry[]>('GET', '/Localization/Countries'),

  // 服务器配置
  getServerConfiguration: noBody<ServerConfiguration>('GET', '/System/Configuration'),

  getMetadataProviderSettings: noBody<MetadataProviderSettings>('GET', '/Linlang/MetadataProviders'),

  getEnhancements: noBody<EnhancementsPayload>('GET', '/Linlang/Enhancements'),

  updateEnhancements: postBody<UpdateEnhancementsRequest, EnhancementsPayload>('/Linlang/Enhancements'),

  rebuildSearchIndex: noBody<BackgroundTriggerResponse>('POST', '/Linlang/Enhancements/RebuildSearchIndex'),

  triggerCatchUpRefresh: noBody<BackgroundTriggerResponse>('POST', '/Linlang/Enhancements/CatchUpRefresh'),

  getCloudDriveConfig: noBody<CloudDriveConfigView>('GET', '/Linlang/CloudDrive/Config'),

  updateCloudDriveConfig: postBody<UpdateCloudDriveConfigPayload, CloudDriveConfigView>('/Linlang/CloudDrive/Config'),

  async testCloudDriveConnection(payload?: UpdateCloudDriveConfigPayload): Promise<CloudDriveTestResult> {
    return request('POST', '/Linlang/CloudDrive/Test', payload || {})
  },

  getCloudDriveInfo: noBody<CloudDriveInfo>('GET', '/CloudDrive/Info'),

  getCloudDrivePathMappings: noBody<CloudDrivePathMappings>('GET', '/CloudDrive/PathMappings'),

  getCloudDriveStatus: noBody<CloudDriveMonitorStatus>('GET', '/CloudDrive/Status'),

  getCloudDrivePrefetchStatus: noBody<CloudDrivePrefetchStatus>('GET', '/CloudDrive/PrefetchStatus'),

  posterizarr: {
    getConfig: noBody<PosterizarrConfigView>('GET', '/Linlang/Posterizarr/Config'),
    updateConfig: postBody<UpdatePosterizarrConfigPayload, PosterizarrConfigView>('/Linlang/Posterizarr/Config'),
    testConnection: postBody<PosterizarrTestRequest, PosterizarrTestResult>('/Linlang/Posterizarr/Test'),
    getLogs: noBody<PosterizarrLogEntry[]>('GET', '/Linlang/Posterizarr/Logs'),
  },

  getDirectLinkConfig: noBody<DirectLinkConfigView>('GET', '/Linlang/DirectLink/Config'),

  updateDirectLinkConfig: postBody<UpdateDirectLinkConfigPayload, DirectLinkConfigView>('/Linlang/DirectLink/Config'),

  testDirectLink: postBody<DirectLinkTestRequest, DirectLinkTestResult>('/Linlang/DirectLink/Test'),

  getDirectLinkLogs: noBody<DirectLinkLogEntry[]>('GET', '/Linlang/DirectLink/Logs'),

  clearDirectLinkCache: noBody<DirectLinkCacheClearResult>('POST', '/Linlang/DirectLink/Cache/Clear'),

  getNotificationTypes: noBody<NotificationCategoryInfo[]>('GET', '/Notifications/Types'),

  getConfiguredNotifications: noBody<UserNotificationInfo[]>('GET', '/Notifications/Services/Configured'),

  saveConfiguredNotification: postBody<UserNotificationInfo, UserNotificationInfo>('/Notifications/Services/Configured'),

  async deleteConfiguredNotification(id: string): Promise<void> {
    return request('DELETE', `/Notifications/Services/Configured?Id=${encodeURIComponent(id)}`)
  },

  testWebhook: postBody<UserNotificationInfo, WebhookTestResult>('/Linlang/Webhooks/Test'),

  async getWebhookSample(enableMultipart: boolean): Promise<NotificationSampleInfo> {
    return request('GET', `/Webhooks/Sample?EnableMultipartFormData=${enableMultipart ? 'true' : 'false'}`)
  },

  getWebhookDeliveries: noBody<WebhookDeliveryRecord[]>('GET', '/Linlang/Webhooks/Deliveries'),

  clearWebhookDeliveries: noBody<void>('DELETE', '/Linlang/Webhooks/Deliveries'),

  async getScrobbleStatus(provider: ScrobbleProviderId): Promise<ScrobbleStatus> {
    return request('GET', `/Linlang/Scrobble/${provider}/Status`)
  },

  async startScrobbleDeviceCode(provider: ScrobbleProviderId): Promise<ScrobbleDeviceCodeStart> {
    return request('POST', `/Linlang/Scrobble/${provider}/DeviceCode`, {})
  },

  async pollScrobbleDeviceCode(provider: ScrobbleProviderId): Promise<ScrobbleDevicePollResult> {
    return request('POST', `/Linlang/Scrobble/${provider}/DevicePoll`, {})
  },

  async disconnectScrobble(provider: ScrobbleProviderId): Promise<void> {
    return request('POST', `/Linlang/Scrobble/${provider}/Disconnect`, {})
  },

  async updateScrobbleOptions(
    provider: ScrobbleProviderId,
    payload: ScrobbleOptionsPayload,
  ): Promise<void> {
    return request('POST', `/Linlang/Scrobble/${provider}/Options`, payload)
  },

  async importScrobble(
    provider: ScrobbleProviderId,
    forceFull: ScrobbleImportQuery['ForceFull'] = false,
  ): Promise<ScrobbleImportReport> {
    return request(
      'POST',
      `/Linlang/Scrobble/${provider}/Sync/Import${queryString({
        ForceFull: forceFull || undefined,
      } satisfies ScrobbleImportQuery)}`,
      {},
    )
  },

  async exportScrobble(provider: ScrobbleProviderId): Promise<ScrobbleExportReport> {
    return request('POST', `/Linlang/Scrobble/${provider}/Sync/Export`, {})
  },

  async getScrobbleLogs(provider: ScrobbleProviderId): Promise<ScrobbleLogEntry[]> {
    return request('GET', `/Linlang/Scrobble/${provider}/Logs`)
  },

  async clearScrobbleLogs(provider: ScrobbleProviderId): Promise<void> {
    return request('DELETE', `/Linlang/Scrobble/${provider}/Logs`)
  },

  // 播放统计
  async getPlaybackStatsSummary(params?: PlaybackParams<PlaybackStatsSummaryQuery>): Promise<PlaybackStatsSummary> {
    return request(
      'GET',
      `/Linlang/PlaybackStats/Summary${queryString({
        Days: params?.days,
        UserId: params?.userId,
        ItemType: params?.itemType,
        TzOffsetMinutes: params?.tzOffsetMinutes,
      } satisfies PlaybackStatsSummaryQuery)}`,
    )
  },

  async getPlaybackStatsHistory(params?: PlaybackParams<PlaybackHistoryQuery>): Promise<PlaybackHistoryPage> {
    return request(
      'GET',
      `/Linlang/PlaybackStats/History${queryString({
        Days: params?.days,
        UserId: params?.userId,
        ItemType: params?.itemType,
        Search: params?.search,
        Client: params?.client,
        Device: params?.device,
        RemoteAddress: params?.remoteAddress,
        TzOffsetMinutes: params?.tzOffsetMinutes,
        StartIndex: params?.startIndex,
        Limit: params?.limit,
      } satisfies PlaybackHistoryQuery)}`,
    )
  },

  async deletePlaybackStatsHistoryItem(id: PlaybackHistoryEntry['Id']): Promise<void> {
    return request('DELETE', `/Linlang/PlaybackStats/History/${id}`)
  },

  getPlaybackStatsSettings: noBody<PlaybackStatsSettings>('GET', '/Linlang/PlaybackStats/Settings'),

  updatePlaybackStatsSettings: postBody<UpdatePlaybackStatsSettingsPayload, PlaybackStatsSettings>('/Linlang/PlaybackStats/Settings'),

  async cleanupPlaybackStats(mode: PlaybackStatsCleanupRequest['Mode']): Promise<PlaybackStatsCleanupResult> {
    return request('POST', '/Linlang/PlaybackStats/Cleanup', { Mode: mode } satisfies PlaybackStatsCleanupRequest)
  },

  updateServerConfiguration: postBody<Partial<ServerConfiguration> & UpdateMetadataProviderSettingsPayload, unknown>('/System/Configuration'),

  restartServer: noBody<unknown>('POST', '/System/Restart'),

  shutdownServer: noBody<unknown>('POST', '/System/Shutdown'),

  async previewEmbyMigration(serverUrl: string, apiKey: string): Promise<EmbyMigrationPreview> {
    return request('POST', '/Linlang/Import/Emby/Preview', {
      ServerUrl: serverUrl,
      ApiKey: apiKey,
    } satisfies EmbyMigrationPreviewRequest)
  },

  importEmbyMigration: postBody<EmbyMigrationRequest, EmbyImportAccepted>('/Linlang/Import/Emby'),

  getEmbyImportJobs: noBody<EmbyImportJob[]>('GET', '/Linlang/Import/Emby'),

  async cancelEmbyImportJob(id: EmbyImportJob['Id']): Promise<EmbyImportAccepted> {
    return request('POST', `/Linlang/Import/Emby/${encodeURIComponent(id)}/Cancel`)
  },

  async deleteEmbyImportJob(id: EmbyImportJob['Id']): Promise<void> {
    return request('DELETE', `/Linlang/Import/Emby/${encodeURIComponent(id)}`)
  },

  getBackups: noBody<BackupListResponse>('GET', '/Linlang/Backups'),

  startBackup: noBody<BackupStatus>('POST', '/Linlang/Backups'),

  async uploadBackup(file: File): Promise<UploadedBackup> {
    const res = await authenticatedFetch('/Linlang/Backups/Upload', {
      method: 'POST',
      headers: { 'Content-Type': 'application/gzip' },
      body: file,
    })
    return res.json() as Promise<UploadedBackup>
  },

  async restoreBackup(name: BackupFile['Name']): Promise<BackupStatus> {
    return request('POST', `/Linlang/Backups/${encodeURIComponent(name)}/Restore`)
  },

  async downloadBackup(name: BackupFile['Name']): Promise<void> {
    const path = `/Linlang/Backups/${encodeURIComponent(name)}`
    const res = await authenticatedFetch(path)
    const url = URL.createObjectURL(await res.blob())
    const link = document.createElement('a')
    link.href = url
    link.download = name
    document.body.appendChild(link)
    link.click()
    link.remove()
    window.setTimeout(() => URL.revokeObjectURL(url), 1000)
  },
}
