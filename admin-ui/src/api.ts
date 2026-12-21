// Linger API 客户端

const BASE = ''  // 相对路径，生产环境和开发代理都能用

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
  WanAddress?: string
  HasUpdateAvailable?: boolean
  OperatingSystemDisplayName?: string
  CanSelfRestart?: boolean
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

export interface EmbyMigrationPreview {
  ServerName: string
  ServerVersion: string
  ServerId: string
  Libraries: EmbyMigrationLibrary[]
  Users: EmbyMigrationUser[]
}

export interface EmbyMigrationProgress {
  Phase: string
  CurrentName?: string | null
  CurrentType?: string | null
  Processed: number
  Total: number
  Imported: number
  Skipped: number
  Failed: number
  Message: string
  Done: boolean
  Error?: string | null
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

export interface EmbyMigrationRequest {
  ServerUrl: string
  ApiKey: string
  LibraryIds: string[]
  UserIds: string[]
  ImportAllLibraries: boolean
  ImportAllUsers: boolean
  PathMappings: Array<{ From: string; To: string }>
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

export interface LibraryDetail extends Library {
  LibraryOptions: Record<string, unknown>
  ItemId: string
}

export interface MediaPathInfo {
  Path: string
  NetworkPath?: string
  Username?: string
  Password?: string
}

export interface EnhancedSubtitleScanResult {
  ScannedItems: number
  UpdatedItems: number
  AddedSubtitles: number
  RemovedSubtitles: number
  SkippedItems: number
  FailedItems: number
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
  EnableHardwareEncoding?: boolean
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
  TmdbApiKeyOverrideConfigured?: boolean
  TvdbApiKeyOverrideConfigured?: boolean
  FanartApiKeyOverrideConfigured?: boolean
  TmdbUsingApplicationDefault?: boolean
  TvdbUsingApplicationDefault?: boolean
  FanartUsingApplicationDefault?: boolean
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

/** Linger 管理界面使用的扩展配置，不属于 Emby System/Configuration 响应。 */
export interface MetadataProviderSettings {
  TmdbApiKey?: string
  TvdbApiKey?: string
  FanartApiKey?: string
  TmdbApiKeyConfigured?: boolean
  TvdbApiKeyConfigured?: boolean
  FanartApiKeyConfigured?: boolean
  TmdbApiKeyOverrideConfigured?: boolean
  TvdbApiKeyOverrideConfigured?: boolean
  FanartApiKeyOverrideConfigured?: boolean
  TmdbUsingApplicationDefault?: boolean
  TvdbUsingApplicationDefault?: boolean
  FanartUsingApplicationDefault?: boolean
  OpenSubtitlesApiKey?: string
  OpenSubtitlesUsername?: string
  OpenSubtitlesPassword?: string
  OpenSubtitlesApiKeyConfigured?: boolean
  OpenSubtitlesUsernameConfigured?: boolean
  OpenSubtitlesPasswordConfigured?: boolean
  HttpProxy?: string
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

function getAuthHeader(): string {
  const token = localStorage.getItem('token')
  const storageKey = 'linger-admin-device-id'
  let deviceId = localStorage.getItem(storageKey)
  if (!deviceId) {
    deviceId = typeof globalThis.crypto?.randomUUID === 'function'
      ? globalThis.crypto.randomUUID()
      : `${Date.now().toString(36)}-${Math.random().toString(36).slice(2)}`
    localStorage.setItem(storageKey, deviceId)
  }
  const base = `MediaBrowser Client="Linger Admin", Device="Browser", DeviceId="${deviceId}", Version="1.0"`
  return token ? `${base}, Token="${token}"` : base
}

function clearStoredAuth() {
  localStorage.removeItem('token')
  localStorage.removeItem('userId')
  localStorage.removeItem('serverId')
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

async function requestText(path: string): Promise<string> {
  const res = await fetch(`${BASE}${path}`, {
    headers: { 'X-Emby-Authorization': getAuthHeader() },
  })
  if (!res.ok) {
    handleUnauthorized(res, path)
    throw await responseError(res)
  }
  return res.text()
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
    localStorage.setItem('token', result.AccessToken)
    localStorage.setItem('userId', result.User.Id)
    localStorage.setItem('serverId', result.ServerId)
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

  async getPublicSystemInfo() {
    return request<SystemInfo>('GET', '/System/Info/Public')
  },

  // 用户
  async getUsers(startIndex = 0, limit = 50): Promise<{ Items: User[]; TotalRecordCount: number }> {
    return request('GET', `/Users/Query${queryString({ StartIndex: startIndex, Limit: limit })}`)
  },

  async getUser(id: string): Promise<User> {
    return request('GET', `/Users/${id}`)
  },

  async createUser(name: string, password: string): Promise<User> {
    const user = await request<User>('POST', '/Users/New', { Name: name })
    if (password) {
      await request('POST', `/Users/${user.Id}/Password`, { NewPw: password })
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

  async uploadUserImage(id: string, file: File | Blob) {
    return requestBytes('POST', `/Users/${id}/Images/Primary`, file, file.type || 'application/octet-stream')
  },

  async deleteUserImage(id: string) {
    return request('DELETE', `/Users/${id}/Images/Primary`)
  },

  async updateItemsAccess(itemIds: string[], userIds: string[], itemAccess: 'None' | 'Read' | 'Write' | 'Manage' | 'ManageDelete' = 'Read') {
    return request('POST', '/Items/Access', { ItemIds: itemIds, UserIds: userIds, ItemAccess: itemAccess })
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

  async copyLibrary(id: string) {
    return request('POST', '/Library/VirtualFolders/Copy', { Id: id })
  },

  async refreshEnhancedLibraries(libraryIds: string[]) {
    return request('POST', '/Linger/Enhanced/Libraries/Refresh', { LibraryIds: libraryIds })
  },

  async runEnhancedMarkerDetection(libraryIds: string[]) {
    return request('POST', '/Linger/Enhanced/MarkerDetection', { LibraryIds: libraryIds })
  },

  async scanEnhancedExternalSubtitles(libraryIds: string[], maxConcurrency: number): Promise<EnhancedSubtitleScanResult> {
    return request('POST', '/Linger/Enhanced/ExternalSubtitles/Scan', {
      LibraryIds: libraryIds,
      MaxConcurrency: maxConcurrency,
    })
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

  async deleteItemImage(id: string, imageType: string, index?: number) {
    const suffix = index === undefined ? '' : `/${index}`
    return request('DELETE', `/Items/${id}/Images/${imageType}${suffix}`)
  },

  async updateItemMetadata(id: string, item: Partial<BaseItem> & Record<string, unknown>) {
    return request('POST', `/Items/${id}`, item)
  },

  async setItemLock(id: string, locked: boolean) {
    return request('POST', `/Items/${id}/Lock${queryString({ LockData: locked })}`)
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
      Type: imageType,
      ProviderName: providerName,
      ImageUrl: url,
    })}`, { ImageIndex: 0 })
  },

  async searchRemoteSubtitles(id: string, language: string): Promise<RemoteSubtitle[]> {
    return request('GET', `/Items/${id}/RemoteSearch/Subtitles/${encodeURIComponent(language)}`)
  },

  async downloadRemoteSubtitle(id: string, subtitleId: string): Promise<void> {
    return request('POST', `/Items/${id}/RemoteSearch/Subtitles/${encodeURIComponent(subtitleId)}`)
  },

  async uploadSubtitle(id: string, file: File): Promise<void> {
    return requestBytes('POST', `/Items/${id}/Subtitles`, file, file.type || 'application/x-subrip')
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
      UserId: currentUserId(), IncludeItemTypes: 'BoxSet', Recursive: true,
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
    return request('POST', `/Sessions/${id}/Command`, { Name: name, ...commandArguments })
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

  async sendSessionViewing(id: string, item: Pick<BaseItem, 'Id' | 'Name' | 'Type'>) {
    return request('POST', `/Sessions/${id}/Viewing${queryString({ ItemId: item.Id, ItemName: item.Name, ItemType: item.Type })}`)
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

  async getLogContent(name: string): Promise<string> {
    return requestText(`/System/Logs/${encodeURIComponent(name)}`)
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

  async createApiKey(appName: string): Promise<ApiKey> {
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

  async getDrives(): Promise<{ Name: string; Path: string }[]> {
    return request('GET', '/Environment/Drives')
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
    return request('GET', '/Linger/MetadataProviders')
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
    return request('POST', '/Linger/Import/Emby/Preview', {
      ServerUrl: serverUrl,
      ApiKey: apiKey,
    })
  },

  async importEmbyMigration(payload: EmbyMigrationRequest): Promise<EmbyImportAccepted> {
    return request('POST', '/Linger/Import/Emby', payload)
  },

  async getEmbyImportJobs(): Promise<EmbyImportJob[]> {
    return request('GET', '/Linger/Import/Emby')
  },

  async deleteEmbyImportJob(id: string): Promise<void> {
    return request('DELETE', `/Linger/Import/Emby/${encodeURIComponent(id)}`)
  },

  async getBackups(): Promise<BackupListResponse> {
    return request('GET', '/Linger/Backups')
  },

  async startBackup(): Promise<BackupStatus> {
    return request('POST', '/Linger/Backups')
  },

  async uploadBackup(file: File): Promise<{ Name: string; Size: number }> {
    const res = await fetch(`${BASE}/Linger/Backups/Upload`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/gzip', 'X-Emby-Authorization': getAuthHeader() },
      body: file,
    })
    if (!res.ok) {
      handleUnauthorized(res, '/Linger/Backups/Upload')
      throw await responseError(res)
    }
    return res.json() as Promise<{ Name: string; Size: number }>
  },

  async restoreBackup(name: string): Promise<BackupStatus> {
    return request('POST', `/Linger/Backups/${encodeURIComponent(name)}/Restore`)
  },

  async downloadBackup(name: string): Promise<void> {
    const path = `/Linger/Backups/${encodeURIComponent(name)}`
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
