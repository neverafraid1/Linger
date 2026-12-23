// Linlang API 客户端
import { buildSubtitleUploadPayload } from './lib/subtitleUpload'
import { clearViewCache } from './lib/viewCache'

const BASE = ''  // 相对路径，生产环境和开发代理都能用

export interface CachedUserSummary {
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

export interface CloudDriveConfigView {
  CloudDriveUrl: string
  HasApiToken: boolean
  Username: string
  HasPassword: boolean
  EnableLibraryRefresh: boolean
  EnablePlaybackPrefetch: boolean
  PrefetchHeadMegabytes: number
  PathPrefixOverrides: string
}

export interface UpdateCloudDriveConfigPayload {
  CloudDriveUrl?: string
  ApiToken?: string
  ClearApiToken?: boolean
  Username?: string
  Password?: string
  ClearPassword?: boolean
  EnableLibraryRefresh?: boolean
  EnablePlaybackPrefetch?: boolean
  PrefetchHeadMegabytes?: number
  PathPrefixOverrides?: string
}

export interface CloudDrivePathMapping {
  ServerPrefix: string
  CloudPath: string
  IsMounted: boolean
  LocalMount: boolean
  ReadOnly: boolean
}

export interface CloudDrivePathMappings {
  Mappings: CloudDrivePathMapping[]
  Error?: string
}

export interface CloudDriveTestResult {
  Ok: boolean
  Connected: boolean
  Authenticated: boolean
  SystemReady: boolean
  AccountName: string
  MountCount: number
  Mappings: CloudDrivePathMapping[]
  Error?: string
}

export interface NotificationTypeInfo {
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

export interface UserNotificationInfo {
  NotifierKey: string
  SetupModuleUrl?: string
  ServiceName?: string
  PluginId?: string
  FriendlyName: string
  Id?: string
  Enabled: boolean
  UserIds: string[]
  DeviceIds: string[]
  LibraryIds: string[]
  EventIds: string[]
  UserId?: string
  IsSelfNotification: boolean
  GroupItems: boolean
  Options: Record<string, string>
  HasCustomHeaders?: boolean
  CustomHeaderNames?: string[]
  CustomHeaders?: Record<string, string>
  ClearCustomHeaders?: boolean
}

export interface NotificationSamplePart {
  ContentType: string
  Name?: string
  Body: string
}

export interface NotificationSampleInfo {
  ContentType: string
  Parts: NotificationSamplePart[]
}

export interface WebhookTestResult {
  Ok: boolean
  StatusCode?: number
  LatencyMs: number
  Error?: string
}

export interface WebhookDeliveryRecord {
  Timestamp: string
  EndpointId: string
  EndpointName: string
  TargetHost: string
  Event: string
  StatusCode?: number
  Success: boolean
  LatencyMs: number
  Error?: string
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

export interface EmbyMigrationLibrary {
  Id: string
  Guid?: string | null
  ItemId: string
  PrimaryImageItemId?: string | null
  PrimaryImageTag?: string | null
  PrimaryImageDataUrl?: string | null
  Name: string
  CollectionType: string
  Locations: string[]
  LibraryOptions: Record<string, unknown>
  Supported: boolean
}

export interface EmbyMigrationUser {
  Id: string
  Name: string
  HasPassword: boolean
  PrimaryImageTag?: string | null
  Policy: UserPolicy
  Configuration: UserConfiguration
}

export interface EmbyMigrationTargetUser {
  Id: string
  Name: string
  IsAdministrator: boolean
  IsDisabled: boolean
  SourceServerId?: string | null
  SourceUserId?: string | null
}

export interface EmbyMigrationPreview {
  ServerName: string
  ServerVersion: string
  ServerId: string
  Libraries: EmbyMigrationLibrary[]
  Users: EmbyMigrationUser[]
  ExistingUsers: EmbyMigrationTargetUser[]
  PlaybackReportingAvailable: boolean
  CurrentPlaybackRetentionDays: number
}

export interface EmbyMigrationModuleSummary {
  Imported: number
  Linked: number
  Deferred: number
  Skipped: number
  Failed: number
}

export interface EmbyMigrationSummary {
  Libraries?: EmbyMigrationModuleSummary
  Collections?: EmbyMigrationModuleSummary
  Users?: EmbyMigrationModuleSummary
  UserData?: EmbyMigrationModuleSummary
  Playlists?: EmbyMigrationModuleSummary
  PlaybackHistory?: EmbyMigrationModuleSummary
}

export interface EmbyImportJob {
  Id: string
  Scope: string
  SourceUrl: string
  State: 'Queued' | 'Running' | 'Completed' | 'Failed'
  Phase: string
  CurrentName?: string | null
  CurrentType?: string | null
  Processed: number
  Total: number
  Imported: number
  Skipped: number
  Failed: number
  Message: string
  Error?: string | null
  SummaryJson?: EmbyMigrationSummary | null
  CreatedAt: string
  StartedAt?: string | null
  CompletedAt?: string | null
  Libraries?: EmbyImportJobLibrary[]
}

export interface EmbyImportJobLibrary {
  SourceLibraryId: string
  Name: string
  CollectionType: string
  State: 'Pending' | 'Running' | 'Completed' | 'Failed'
  Error?: string | null
}

export interface EmbyImportAccepted {
  Id: string
  State: 'Queued'
}

export interface EmbyMigrationUserMapping {
  SourceUserId: string
  TargetUserId: string | null
}

export interface EmbyMigrationRequest {
  ServerUrl: string
  ApiKey: string
  ExpectedServerId?: string
  LibraryIds: string[]
  UserIds: string[]
  ImportAllLibraries: boolean
  ImportAllUsers: boolean
  PathMappings: Array<{ From: string; To: string }>
  UserMappings?: EmbyMigrationUserMapping[]
  ImportUserData?: boolean
  ImportPlaylists?: boolean
  ReplaceExistingPlaylists?: boolean
  ImportPlaybackHistory?: boolean
  PlaybackHistoryDays?: number
  SourceTzOffsetMinutes?: number
}

export interface BackupStatus {
  Running: boolean
  Operation?: string | null
  StartedAt?: string | null
  CompletedAt?: string | null
  BackupName?: string | null
  Message?: string | null
}

export interface BackupFile {
  Name: string
  Size: number
  ModifiedAt?: string | null
}

export interface BackupListResponse {
  Status: BackupStatus
  Backups: BackupFile[]
}

export interface InitialSetupStatus {
  NeedsInitialAdmin: boolean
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
}

export interface LibraryDisplayPreferences {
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

export interface PlayState {
  CanSeek: boolean
  IsPaused: boolean
  IsMuted: boolean
  RepeatMode: string
  PositionTicks?: number
}

export interface NowPlayingItem {
  Name: string
  Type: string
  Id?: string
  SeriesName?: string
  SeasonName?: string
  RunTimeTicks?: number
  ProductionYear?: number
}

export interface UserData {
  PlaybackPositionTicks?: number
  PlayCount?: number
  IsFavorite?: boolean
  Played?: boolean
  PlayedPercentage?: number
  LastPlayedDate?: string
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
  MediaStreams?: Array<Record<string, unknown>>
  Path?: string
  Container?: string
  Width?: number
  Height?: number
  Size?: number
  ChildCount?: number
  RecursiveItemCount?: number
  PlaylistItemId?: string
}

export type ItemMetadataUpdate = Partial<Pick<BaseItem,
  | 'Name' | 'OriginalTitle' | 'SortName' | 'OfficialRating' | 'Tagline' | 'Taglines'
  | 'Overview' | 'Genres' | 'Tags' | 'ProviderIds' | 'LockData' | 'LockedFields'
>> & {
  ProductionYear?: number | null
  CommunityRating?: number | null
}

export interface QueryResult<T> {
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

export interface ServerConfiguration {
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
  EnableLanDiscovery?: boolean
  LanDiscoveryAdvertiseUrl?: string
  ScanDeleteProtectMinItems?: number
  ScanDeleteProtectMaxRatioPercent?: number
  SortRemoveWords?: string[]
  EnableCaseSensitiveItemIds?: boolean
  DownloadImagesInAdvance?: boolean
  SaveLocalMetadata?: boolean
  // TMDB/TVDB keys — 写入时传明文，读取时返回脱敏值
  TmdbApiKey?: string
  TvdbApiKey?: string
  FanartApiKey?: string
  TmdbApiKeyConfigured?: boolean
  TvdbApiKeyConfigured?: boolean
  FanartApiKeyConfigured?: boolean
  OpenSubtitlesApiKey?: string
  OpenSubtitlesUsername?: string
  OpenSubtitlesPassword?: string
  OpenSubtitlesApiKeyConfigured?: boolean
  OpenSubtitlesUsernameConfigured?: boolean
  OpenSubtitlesPasswordConfigured?: boolean
  // HTTP 代理
  HttpProxy?: string
  [key: string]: unknown
}

/** Linlang 管理界面使用的扩展配置，不属于 Emby System/Configuration 响应。 */
export interface MetadataProviderSettings {
  TmdbApiKey?: string
  TvdbApiKey?: string
  FanartApiKey?: string
  TmdbApiKeyConfigured?: boolean
  TvdbApiKeyConfigured?: boolean
  FanartApiKeyConfigured?: boolean
  OpenSubtitlesApiKey?: string
  OpenSubtitlesUsername?: string
  OpenSubtitlesPassword?: string
  OpenSubtitlesApiKeyConfigured?: boolean
  OpenSubtitlesUsernameConfigured?: boolean
  OpenSubtitlesPasswordConfigured?: boolean
  HttpProxy?: string
}

export type MediaInfoPersistMode = 'off' | 'central' | 'alongside'

export interface EnhancementGlobalConfig {
  MediaInfoConcurrency: number
  MetadataScrapeConcurrency: number
  MarkerDetectionConcurrency: number
  ExtractRemoteStrmMediaInfo: boolean
  RemoteStrmProbeIntervalMs: number
  PreferStrmMediainfoSidecar: boolean
  PersistMediaInfoMode: MediaInfoPersistMode
  EnableChineseSearch: boolean
  EnablePinyinSort: boolean
  EnableEpisodeCatchUp: boolean
  EpisodeCatchUpLookbackDays: number
  EpisodeCatchUpRefreshNonChineseTitles: boolean
}

export interface LibraryEnhancementEntry {
  Id: string
  Name: string
  CollectionType: string
  ExtractMediaInfo: boolean
  RefreshMetadata: boolean
  MarkerDetection: boolean
  MarkerDetectionOnScan: boolean
  ChapterImageExtraction: boolean
  ChapterImageExtractionOnScan: boolean
  ThumbnailIntervalSeconds: number
}

export interface EnhancementsPayload {
  Global: EnhancementGlobalConfig
  Libraries: LibraryEnhancementEntry[]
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

export interface AdminWsEvent {
  MessageType: string
  Data?: Record<string, unknown>
  MessageId?: string
}

export type ScrobbleProviderId = 'trakt' | 'ducklog'

export interface ScrobbleAvailableLibrary {
  Id: string
  Name: string
}

export interface ScrobbleStatus {
  Provider: ScrobbleProviderId
  DisplayName: string
  Configured: boolean
  Connected: boolean
  Enabled: boolean
  RemoteUsername?: string | null
  SupportsCollection: boolean
  ScrobbleEnabled: boolean
  SyncManualPlaystate: boolean
  SyncFavorites: boolean
  SyncCollection: boolean
  ImportWatchedEnabled: boolean
  ImportPlaybackProgress: boolean
  SkipUnwatchedImport: boolean
  ExcludedLibraryIds: string[]
  AvailableLibraries: ScrobbleAvailableLibrary[]
  LastSyncAt?: string | null
  LastError?: string | null
}

export interface ScrobbleDeviceCodeStart {
  UserCode: string
  VerificationUrl: string
  ActivateUrl: string
  ExpiresIn: number
  Interval: number
}

export interface ScrobbleDevicePollResult {
  Status: 'pending' | 'authorized' | 'expired' | 'denied' | 'not_found' | 'error'
  Interval: number
  RemoteUsername?: string | null
  Error?: string | null
}

export interface ScrobbleOptionsPayload {
  Enabled: boolean
  ScrobbleEnabled: boolean
  SyncManualPlaystate: boolean
  SyncFavorites: boolean
  SyncCollection: boolean
  ImportWatchedEnabled: boolean
  ImportPlaybackProgress: boolean
  SkipUnwatchedImport: boolean
  ExcludedLibraryIds: string[]
}

export interface ScrobbleImportReport {
  MoviesMarked: number
  EpisodesMarked: number
  Unmarked: number
  ProgressUpdated: number
  SkippedUnchanged: boolean
}

export interface ScrobbleExportReport {
  MoviesExported: number
  EpisodesExported: number
  CollectionExported: number
}

export interface ScrobbleLogEntry {
  Timestamp: string
  Provider: string
  Action: string
  Success: boolean
  Detail: string
}

export interface PlaybackStatsUserOption {
  Id: string
  Name: string
}

export interface PlaybackStatsTotals {
  TotalPlays: number
  TotalDurationSecs: number
  ActiveUsers: number
  DirectPlayCount: number
  DirectStreamCount: number
  TranscodeCount: number
  OtherMethodCount: number
}

export interface PlaybackDailyPoint {
  Date: string
  PlayCount: number
  DurationSecs: number
}

export interface PlaybackMediaRank {
  Label: string
  ItemId: string
  Count: number
  DurationSecs: number
}

export interface PlaybackUserRank {
  UserId: string
  UserName: string
  PlayCount: number
  DurationSecs: number
  LastPlayedAt: string
  LastItemName: string
}

export interface PlaybackBreakdownItem {
  Label: string
  Count: number
  DurationSecs: number
}

export interface LibraryAssetBucket {
  Label: string
  Count: number
}

export interface LibraryAssetSummary {
  MovieCount: number
  SeriesCount: number
  EpisodeCount: number
  TotalRuntimeTicks: number
  LocalStorageBytes: number
  ByResolution: LibraryAssetBucket[]
  ByVideoCodec: LibraryAssetBucket[]
}

export interface PlaybackStatsSummary {
  Enabled: boolean
  Totals: PlaybackStatsTotals
  DailyTrend: PlaybackDailyPoint[]
  HourlyHeatmap: Record<string, number>
  TopMovies: PlaybackMediaRank[]
  TopShows: PlaybackMediaRank[]
  TopUsers: PlaybackUserRank[]
  ByClient: PlaybackBreakdownItem[]
  ByDevice: PlaybackBreakdownItem[]
  ByMethod: PlaybackBreakdownItem[]
  ByItemType: PlaybackBreakdownItem[]
  LibraryAssets: LibraryAssetSummary
  Users: PlaybackStatsUserOption[]
  ItemTypes: string[]
}

export interface PlaybackHistoryEntry {
  Id: number
  StartedAt: string
  UserId: string
  UserName: string
  ItemId: string
  ItemType: string
  ItemName: string
  SeriesName?: string | null
  PlaybackMethod: string
  ClientName: string
  DeviceName: string
  RemoteAddress: string
  PlayDurationSecs: number
  PauseDurationSecs: number
  NetDurationSecs: number
}

export interface PlaybackHistoryPage {
  Items: PlaybackHistoryEntry[]
  TotalRecordCount: number
}

export interface PlaybackStatsSettings {
  Enabled: boolean
  RetentionDays: number
  IgnoreShortPlays: boolean
  MinDurationSecs: number
  IgnoredUserIds: string[]
  AvailableUsers?: PlaybackStatsUserOption[]
}

type AdminEventListener = (event: AdminWsEvent) => void

const adminEventListeners = new Set<AdminEventListener>()
let adminWs: WebSocket | null = null
let adminWsReconnectTimer: number | undefined
let adminWsIdleCloseTimer: number | undefined
let adminWsAttempts = 0

function closeAdminEventsSocket(immediate = false) {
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
    if (!immediate && ws.readyState === WebSocket.CONNECTING) {
      ws.onopen = () => ws.close()
      ws.onmessage = null
      ws.onerror = null
      ws.onclose = null
    } else {
      ws.close()
    }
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
          closeAdminEventsSocket(false)
        }
      }, 300)
    }
  }
}

export function isAdminEventsConnected(): boolean {
  return adminWs?.readyState === WebSocket.OPEN
}

function getAuthHeader(): string {
  const token = localStorage.getItem('token')
  const deviceId = getOrCreateDeviceId()
  const base = `MediaBrowser Client="Linlang Admin", Device="Browser", DeviceId="${deviceId}", Version="1.0"`
  return token ? `${base}, Token="${token}"` : base
}

function clearStoredAuth() {
  closeAdminEventsSocket()
  clearViewCache()
  localStorage.removeItem('token')
  localStorage.removeItem('userId')
  localStorage.removeItem('serverId')
  localStorage.removeItem(USER_SUMMARY_KEY)
}

async function responseError(res: Response): Promise<Error> {
  const text = await res.text().catch(() => '')
  if (text) {
    try {
      const body = JSON.parse(text) as Record<string, unknown>
      const message = body.message ?? body.Message ?? body.error ?? body.Error
      if (typeof message === 'string' && message.trim()) return new Error(message)
    } catch {
      return new Error(text)
    }
  }
  return new Error(res.statusText || `HTTP ${res.status}`)
}

function handleUnauthorized(res: Response, path: string) {
  if (res.status !== 401 || path === '/Users/AuthenticateByName' || !localStorage.getItem('token')) return
  clearStoredAuth()
  if (window.location.pathname !== '/web/login') window.location.assign('/web/login')
}

async function request<T>(method: string, path: string, body?: unknown): Promise<T> {
  const headers: Record<string, string> = {
    Accept: 'application/json',
    'X-Emby-Authorization': getAuthHeader(),
  }
  if (body !== undefined) headers['Content-Type'] = 'application/json'
  const res = await fetch(`${BASE}${path}`, {
    method,
    headers,
    body: body === undefined ? undefined : JSON.stringify(body),
  })
  if (!res.ok) {
    handleUnauthorized(res, path)
    throw await responseError(res)
  }
  if (res.status === 204) return undefined as T
  const text = await res.text()
  if (!text) return undefined as T
  try {
    return JSON.parse(text) as T
  } catch {
    throw new Error(`服务器为 ${path} 返回了无效的 JSON`)
  }
}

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
  const res = await fetch(`${BASE}${path}`, {
    method,
    headers: {
      'Content-Type': contentType,
      'X-Emby-Authorization': getAuthHeader(),
    },
    body,
  })
  if (!res.ok) {
    handleUnauthorized(res, path)
    throw await responseError(res)
  }
}

export const api = {
  // 认证
  async login(username: string, password: string) {
    const result = await request<{ AccessToken: string; User: User; ServerId: string }>(
      'POST', '/Users/AuthenticateByName', { Username: username, Pw: password }
    )
    clearViewCache()
    localStorage.setItem('token', result.AccessToken)
    localStorage.setItem('userId', result.User.Id)
    localStorage.setItem('serverId', result.ServerId)
    writeCachedUserSummary(result.User)
    return result
  },

  async logout() {
    try {
      await request('POST', '/Sessions/Logout')
    } finally {
      clearStoredAuth()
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

  getAuthHeader,

  async getInitialSetupStatus(): Promise<InitialSetupStatus> {
    return request('GET', '/Setup/Status')
  },

  async createInitialAdministrator(username: string, password: string): Promise<void> {
    return request('POST', '/Setup/InitialAdmin', { Username: username, Password: password })
  },

  // 系统
  async getSystemInfo(): Promise<SystemInfo> {
    return request('GET', '/System/Info')
  },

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
    return request('POST', `/Users/${id}/Configuration`, configuration)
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

  async getParentalRatings(): Promise<ParentalRatingOption[]> {
    return request('GET', '/Localization/ParentalRatings')
  },

  async updateUser(id: string, data: Partial<User>) {
    return request('POST', `/Users/${id}`, data)
  },

  async changePassword(id: string, currentPw: string, newPw: string) {
    return request('POST', `/Users/${id}/Password`, { CurrentPw: currentPw, NewPw: newPw })
  },

  // 媒体库
  async getLibraries(): Promise<{ Items: Library[] }> {
    return request('GET', '/Library/VirtualFolders/Query')
  },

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

  async uploadLibraryImage(id: string, imageType: string, file: File | Blob) {
    return requestBytes('POST', `/Items/${id}/Images/${imageType}`, file, file.type || 'application/octet-stream')
  },

  async deleteLibraryImage(id: string, imageType: string) {
    return request('DELETE', `/Items/${id}/Images/${imageType}`)
  },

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

  async searchRemote(itemType: 'Movie' | 'Series', name: string, year?: number, itemId?: string) {
    const endpoint = itemType === 'Series' ? '/Items/RemoteSearch/Series' : '/Items/RemoteSearch/Movie'
    return request<Array<{
      Name: string
      ProductionYear?: number
      ImageUrl?: string
      Overview?: string
      ProviderIds: Record<string, string>
    }>>('POST', endpoint, {
      SearchInfo: { Name: name, Year: year, ItemId: itemId },
      IncludeDisabledProviders: false,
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
  async getSessions(): Promise<Session[]> {
    return request('GET', '/Sessions')
  },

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
  async getScheduledTasks(): Promise<ScheduledTask[]> {
    return request('GET', '/ScheduledTasks')
  },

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
  async getLogs(): Promise<QueryResult<LogFile>> {
    return request('GET', '/System/Logs/Query')
  },

  async getLogLines(name: string, startIndex: number, limit: number): Promise<QueryResult<string>> {
    return request('GET', `/System/Logs/${encodeURIComponent(name)}/Lines${queryString({
      StartIndex: startIndex,
      Limit: limit,
    })}`)
  },

  // API Keys
  async getApiKeys(): Promise<{ Items: ApiKey[] }> {
    return request('GET', '/Auth/Keys')
  },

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

  async getItemCounts(): Promise<ItemCounts> {
    return request('GET', '/Items/Counts')
  },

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

  async getLocalizationOptions(): Promise<LocalizationOption[]> {
    return request('GET', '/Localization/Options')
  },

  async getLocalizationCountries(): Promise<LocalizationCountry[]> {
    return request('GET', '/Localization/Countries')
  },

  // 服务器配置
  async getServerConfiguration(): Promise<ServerConfiguration> {
    return request('GET', '/System/Configuration')
  },

  async getMetadataProviderSettings(): Promise<MetadataProviderSettings> {
    return request('GET', '/Linlang/MetadataProviders')
  },

  async getEnhancements(): Promise<EnhancementsPayload> {
    return request('GET', '/Linlang/Enhancements')
  },

  async updateEnhancements(payload: {
    Global?: EnhancementGlobalConfig
    Libraries?: Array<Partial<LibraryEnhancementEntry> & { Id: string }>
  }): Promise<EnhancementsPayload> {
    return request('POST', '/Linlang/Enhancements', payload)
  },

  async rebuildSearchIndex(): Promise<{ Started: boolean; Reason?: string }> {
    return request('POST', '/Linlang/Enhancements/RebuildSearchIndex')
  },

  async triggerCatchUpRefresh(): Promise<{ Started: boolean; Reason?: string }> {
    return request('POST', '/Linlang/Enhancements/CatchUpRefresh')
  },

  async getCloudDriveConfig(): Promise<CloudDriveConfigView> {
    return request('GET', '/Linlang/CloudDrive/Config')
  },

  async updateCloudDriveConfig(payload: UpdateCloudDriveConfigPayload): Promise<CloudDriveConfigView> {
    return request('POST', '/Linlang/CloudDrive/Config', payload)
  },

  async testCloudDriveConnection(payload?: UpdateCloudDriveConfigPayload): Promise<CloudDriveTestResult> {
    return request('POST', '/Linlang/CloudDrive/Test', payload || {})
  },

  async getCloudDriveInfo(): Promise<CloudDriveInfo> {
    return request('GET', '/CloudDrive/Info')
  },

  async getCloudDrivePathMappings(): Promise<CloudDrivePathMappings> {
    return request('GET', '/CloudDrive/PathMappings')
  },

  async getCloudDriveStatus(): Promise<CloudDriveMonitorStatus> {
    return request('GET', '/CloudDrive/Status')
  },

  async getCloudDrivePrefetchStatus(): Promise<CloudDrivePrefetchStatus> {
    return request('GET', '/CloudDrive/PrefetchStatus')
  },

  async getNotificationTypes(): Promise<NotificationCategoryInfo[]> {
    return request('GET', '/Notifications/Types')
  },

  async getConfiguredNotifications(): Promise<UserNotificationInfo[]> {
    return request('GET', '/Notifications/Services/Configured')
  },

  async saveConfiguredNotification(payload: UserNotificationInfo): Promise<UserNotificationInfo> {
    return request('POST', '/Notifications/Services/Configured', payload)
  },

  async deleteConfiguredNotification(id: string): Promise<void> {
    return request('DELETE', `/Notifications/Services/Configured?Id=${encodeURIComponent(id)}`)
  },

  async testWebhook(payload: UserNotificationInfo): Promise<WebhookTestResult> {
    return request('POST', '/Linlang/Webhooks/Test', payload)
  },

  async getWebhookSample(enableMultipart: boolean): Promise<NotificationSampleInfo> {
    return request('GET', `/Webhooks/Sample?EnableMultipartFormData=${enableMultipart ? 'true' : 'false'}`)
  },

  async getWebhookDeliveries(): Promise<WebhookDeliveryRecord[]> {
    return request('GET', '/Linlang/Webhooks/Deliveries')
  },

  async clearWebhookDeliveries(): Promise<void> {
    return request('DELETE', '/Linlang/Webhooks/Deliveries')
  },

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
    forceFull = false,
  ): Promise<ScrobbleImportReport> {
    return request(
      'POST',
      `/Linlang/Scrobble/${provider}/Sync/Import${queryString({
        ForceFull: forceFull ? 'true' : undefined,
      })}`,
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
  async getPlaybackStatsSummary(params?: {
    days?: number
    userId?: string
    itemType?: string
    tzOffsetMinutes?: number
  }): Promise<PlaybackStatsSummary> {
    return request(
      'GET',
      `/Linlang/PlaybackStats/Summary${queryString({
        Days: params?.days,
        UserId: params?.userId,
        ItemType: params?.itemType,
        TzOffsetMinutes: params?.tzOffsetMinutes,
      })}`,
    )
  },

  async getPlaybackStatsHistory(params?: {
    days?: number
    userId?: string
    itemType?: string
    search?: string
    client?: string
    device?: string
    remoteAddress?: string
    tzOffsetMinutes?: number
    startIndex?: number
    limit?: number
  }): Promise<PlaybackHistoryPage> {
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
      })}`,
    )
  },

  async deletePlaybackStatsHistoryItem(id: number): Promise<void> {
    return request('DELETE', `/Linlang/PlaybackStats/History/${id}`)
  },

  async getPlaybackStatsSettings(): Promise<PlaybackStatsSettings> {
    return request('GET', '/Linlang/PlaybackStats/Settings')
  },

  async updatePlaybackStatsSettings(payload: {
    Enabled: boolean
    RetentionDays: number
    IgnoreShortPlays: boolean
    MinDurationSecs: number
    IgnoredUserIds: string[]
  }): Promise<PlaybackStatsSettings> {
    return request('POST', '/Linlang/PlaybackStats/Settings', payload)
  },

  async cleanupPlaybackStats(mode: 'expired' | 'unknown_users'): Promise<{ DeletedCount: number }> {
    return request('POST', '/Linlang/PlaybackStats/Cleanup', { Mode: mode })
  },

  async updateServerConfiguration(config: Partial<ServerConfiguration>) {
    return request('POST', '/System/Configuration', config)
  },

  async restartServer() {
    return request('POST', '/System/Restart')
  },

  async shutdownServer() {
    return request('POST', '/System/Shutdown')
  },

  async previewEmbyMigration(serverUrl: string, apiKey: string): Promise<EmbyMigrationPreview> {
    return request('POST', '/Linlang/Import/Emby/Preview', {
      ServerUrl: serverUrl,
      ApiKey: apiKey,
    })
  },

  async importEmbyMigration(payload: EmbyMigrationRequest): Promise<EmbyImportAccepted> {
    return request('POST', '/Linlang/Import/Emby', payload)
  },

  async getEmbyImportJobs(): Promise<EmbyImportJob[]> {
    return request('GET', '/Linlang/Import/Emby')
  },

  async deleteEmbyImportJob(id: string): Promise<void> {
    return request('DELETE', `/Linlang/Import/Emby/${encodeURIComponent(id)}`)
  },

  async getBackups(): Promise<BackupListResponse> {
    return request('GET', '/Linlang/Backups')
  },

  async startBackup(): Promise<BackupStatus> {
    return request('POST', '/Linlang/Backups')
  },

  async uploadBackup(file: File): Promise<{ Name: string; Size: number }> {
    const res = await fetch(`${BASE}/Linlang/Backups/Upload`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/gzip', 'X-Emby-Authorization': getAuthHeader() },
      body: file,
    })
    if (!res.ok) {
      handleUnauthorized(res, '/Linlang/Backups/Upload')
      throw await responseError(res)
    }
    return res.json() as Promise<{ Name: string; Size: number }>
  },

  async restoreBackup(name: string): Promise<BackupStatus> {
    return request('POST', `/Linlang/Backups/${encodeURIComponent(name)}/Restore`)
  },

  async downloadBackup(name: string): Promise<void> {
    const path = `/Linlang/Backups/${encodeURIComponent(name)}`
    const res = await fetch(`${BASE}${path}`, { headers: { 'X-Emby-Authorization': getAuthHeader() } })
    if (!res.ok) {
      handleUnauthorized(res, path)
      throw await responseError(res)
    }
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
