// 完整的 LibraryOptions 结构，对照 Emby API

export interface ImageOption {
  Type: string
  Limit: number
  MinWidth: number
}

export interface TypeOption {
  Type: string
  MetadataFetchers: string[]
  MetadataFetcherOrder: string[]
  ImageFetchers: string[]
  ImageFetcherOrder: string[]
  ImageOptions: ImageOption[]
}

export interface LibraryOptions {
  // 基础
  EnableArchiveMediaFiles: boolean
  EnablePhotos: boolean
  EnableRealtimeMonitor: boolean
  EnableMarkerDetection: boolean
  EnableMarkerDetectionDuringLibraryScan: boolean
  IntroDetectionFingerprintLength: number
  // Linlang-specific post-scan automation flags (managed on 「媒体增强」 page).
  LinlangExtractMediaInfoDuringLibraryScan: boolean
  LinlangRefreshMetadataDuringLibraryScan: boolean
  // When deleting a .strm item, also delete its resolved local target file.
  // URLs are never fetched or deleted.
  LinlangDeepDelete: boolean
  EnableChapterImageExtraction: boolean
  ExtractChapterImagesDuringLibraryScan: boolean
  DownloadImagesInAdvance: boolean
  CacheImages: boolean
  ExcludeFromSearch: boolean
  EnablePlexIgnore: boolean

  // 路径
  PathInfos: { Path: string; NetworkPath?: string; Username?: string; Password?: string }[]

  // 文件处理
  IgnoreHiddenFiles: boolean
  IgnoreFileExtensions: string[]
  SampleIgnoreSize: number // bytes，默认 314572800 (300MB)

  // 元数据存储
  SaveLocalMetadata: boolean
  SaveArtworkIntoMediaFolders: boolean
  SaveMetadataHidden: boolean
  ImportPlaylists: boolean

  // 自动组合
  EnableAutomaticSeriesGrouping: boolean
  ShareEmbeddedMusicAlbumImages: boolean
  EnableEmbeddedTitles: boolean
  EnableAudioResume: boolean
  AutoGenerateChapters: boolean
  MergeTopLevelFolders: boolean
  CollapseSingleItemFolders: boolean
  ForceCollapseSingleItemFolders: boolean
  AutoGenerateChapterIntervalMinutes: number
  EnableMultiVersionByFiles: boolean
  EnableMultiVersionByMetadata: boolean
  EnableMultiPartItems: boolean

  // 刷新
  AutomaticRefreshIntervalDays: number
  PlaceholderMetadataRefreshIntervalDays: number

  // 元数据语言与分级地区
  PreferredMetadataLanguage: string
  PreferredImageLanguage: string
  ContentType: string
  MetadataCountryCode: string

  // 元数据保存器
  MetadataSavers: string[]

  // 本地元数据读取器
  DisabledLocalMetadataReaders: string[]
  LocalMetadataReaderOrder: string[]

  // 歌词
  DisabledLyricsFetchers: string[]
  SaveLyricsWithMedia: boolean
  LyricsDownloadMaxAgeDays: number
  LyricsFetcherOrder: string[]
  LyricsDownloadLanguages: string[]

  // 字幕
  DisabledSubtitleFetchers: string[]
  SubtitleFetcherOrder: string[]
  SkipSubtitlesIfEmbeddedSubtitlesPresent: boolean
  SkipSubtitlesIfAudioTrackMatches: boolean
  SubtitleDownloadLanguages: string[]
  SubtitleDownloadMaxAgeDays: number
  RequirePerfectSubtitleMatch: boolean
  SaveSubtitlesWithMedia: boolean
  ForcedSubtitlesOnly: boolean
  HearingImpairedSubtitlesOnly: boolean

  // 合集与成人内容
  EnableAdultMetadata: boolean
  ImportCollections: boolean
  MinCollectionItems: number

  // 播放
  MinResumePct: number
  MaxResumePct: number
  MinResumeDurationSeconds: number

  // 缩略图
  ThumbnailImagesIntervalSeconds: number

  // 按类型的元数据/图像配置
  TypeOptions: TypeOption[]
}

export const DEFAULT_LIBRARY_OPTIONS: LibraryOptions = {
  EnableArchiveMediaFiles: false,
  EnablePhotos: true,
  EnableRealtimeMonitor: false,
  EnableMarkerDetection: false,
  EnableMarkerDetectionDuringLibraryScan: false,
  IntroDetectionFingerprintLength: 10,
  LinlangExtractMediaInfoDuringLibraryScan: false,
  LinlangRefreshMetadataDuringLibraryScan: true,
  LinlangDeepDelete: false,
  EnableChapterImageExtraction: false,
  ExtractChapterImagesDuringLibraryScan: false,
  DownloadImagesInAdvance: false,
  CacheImages: false,
  ExcludeFromSearch: false,
  EnablePlexIgnore: false,
  PathInfos: [],
  IgnoreHiddenFiles: false,
  IgnoreFileExtensions: [],
  SampleIgnoreSize: 314572800,
  SaveLocalMetadata: false,
  SaveArtworkIntoMediaFolders: false,
  SaveMetadataHidden: false,
  ImportPlaylists: true,
  EnableAutomaticSeriesGrouping: true,
  ShareEmbeddedMusicAlbumImages: true,
  EnableEmbeddedTitles: false,
  EnableAudioResume: false,
  AutoGenerateChapters: false,
  MergeTopLevelFolders: false,
  CollapseSingleItemFolders: false,
  ForceCollapseSingleItemFolders: false,
  AutoGenerateChapterIntervalMinutes: 5,
  EnableMultiVersionByFiles: true,
  EnableMultiVersionByMetadata: true,
  EnableMultiPartItems: true,
  AutomaticRefreshIntervalDays: 0,
  PlaceholderMetadataRefreshIntervalDays: 0,
  PreferredMetadataLanguage: '',
  PreferredImageLanguage: '',
  ContentType: '',
  MetadataCountryCode: '',
  MetadataSavers: [],
  DisabledLocalMetadataReaders: [],
  LocalMetadataReaderOrder: [],
  DisabledLyricsFetchers: [],
  SaveLyricsWithMedia: true,
  LyricsDownloadMaxAgeDays: 180,
  LyricsFetcherOrder: [],
  LyricsDownloadLanguages: [],
  DisabledSubtitleFetchers: [],
  SubtitleFetcherOrder: [],
  SkipSubtitlesIfEmbeddedSubtitlesPresent: false,
  SkipSubtitlesIfAudioTrackMatches: false,
  SubtitleDownloadLanguages: [],
  SubtitleDownloadMaxAgeDays: 180,
  RequirePerfectSubtitleMatch: true,
  SaveSubtitlesWithMedia: false,
  ForcedSubtitlesOnly: true,
  HearingImpairedSubtitlesOnly: false,
  EnableAdultMetadata: false,
  ImportCollections: false,
  MinCollectionItems: 2,
  MinResumePct: 3,
  MaxResumePct: 90,
  MinResumeDurationSeconds: 120,
  ThumbnailImagesIntervalSeconds: 10,
  TypeOptions: [],
}

export const DEFAULT_IMAGE_OPTIONS_BY_TYPE: Record<string, ImageOption[]> = {
  Movie: [
    { Type: 'Primary', Limit: 1, MinWidth: 0 },
    { Type: 'Backdrop', Limit: 1, MinWidth: 1280 },
    { Type: 'Logo', Limit: 1, MinWidth: 0 },
    { Type: 'Thumb', Limit: 1, MinWidth: 0 },
    { Type: 'Banner', Limit: 0, MinWidth: 0 },
    { Type: 'Disc', Limit: 0, MinWidth: 0 },
    { Type: 'Art', Limit: 0, MinWidth: 0 },
  ],
  Series: [
    { Type: 'Primary', Limit: 1, MinWidth: 0 },
    { Type: 'Backdrop', Limit: 1, MinWidth: 1280 },
    { Type: 'Logo', Limit: 1, MinWidth: 0 },
    { Type: 'Thumb', Limit: 1, MinWidth: 0 },
    { Type: 'Banner', Limit: 0, MinWidth: 0 },
    { Type: 'Art', Limit: 0, MinWidth: 0 },
  ],
  Season: [
    { Type: 'Primary', Limit: 1, MinWidth: 0 },
    { Type: 'Backdrop', Limit: 0, MinWidth: 1280 },
    { Type: 'Thumb', Limit: 0, MinWidth: 0 },
    { Type: 'Banner', Limit: 0, MinWidth: 0 },
  ],
  Episode: [
    { Type: 'Primary', Limit: 1, MinWidth: 0 },
  ],
}

export const IMAGE_TYPE_LABELS: Record<string, string> = {
  Primary: '主图 / 海报',
  Backdrop: '背景图',
  Logo: 'Logo',
  Thumb: '缩略图',
  Banner: '横幅',
  Disc: '光盘图',
  Art: '艺术图',
}

// 默认启用的元数据提供者（按内容类型）
export const METADATA_FETCHERS: Record<string, Record<string, string[]>> = {
  movies: {
    Movie: ['TheMovieDb', 'TheTVDB'],
  },
  tvshows: {
    Series: ['TheMovieDb', 'TheTVDB'],
    Season: ['TheMovieDb', 'TheTVDB'],
    Episode: ['TheMovieDb', 'TheTVDB'],
  },
}

// 全部可选的元数据提供者（含默认关闭的提供方）
export const AVAILABLE_METADATA_FETCHERS: Record<string, Record<string, string[]>> = Object.fromEntries(
  Object.entries(METADATA_FETCHERS).map(([collection, types]) => [
    collection,
    Object.fromEntries(Object.entries(types).map(([type, providers]) => [
      type,
      [...providers, 'Bangumi'],
    ])),
  ]),
)

export const DEFAULT_IMAGE_FETCHERS: Record<string, Record<string, string[]>> = {
  movies: {
    Movie: ['TheMovieDb', 'FanArt', 'TheTVDB'],
  },
  tvshows: {
    Series: ['TheMovieDb', 'FanArt', 'TheTVDB'],
    Season: ['TheMovieDb', 'TheTVDB', 'FanArt'],
    Episode: ['TheMovieDb', 'TheTVDB'],
  },
}

export const AVAILABLE_IMAGE_FETCHERS: Record<string, Record<string, string[]>> = Object.fromEntries(
  Object.entries(DEFAULT_IMAGE_FETCHERS).map(([collection, types]) => [
    collection,
    Object.fromEntries(Object.entries(types).map(([type, providers]) => [
      type,
      type === 'Episode' ? [...providers, 'Posterizarr'] : [...providers, 'Bangumi', 'Posterizarr'],
    ])),
  ]),
)

function defaultTypeOptions(collection: string): TypeOption[] {
  return Object.entries(METADATA_FETCHERS[collection]).map(([type, fetchers]) => ({
    Type: type,
    MetadataFetchers: [...fetchers],
    MetadataFetcherOrder: [],
    ImageFetchers: [...DEFAULT_IMAGE_FETCHERS[collection][type]],
    ImageFetcherOrder: [],
    ImageOptions: [],
  }))
}

export const DEFAULT_TYPE_OPTIONS: Record<string, TypeOption[]> = {
  movies: defaultTypeOptions('movies'),
  tvshows: defaultTypeOptions('tvshows'),
}

export const LOCAL_METADATA_READERS = ['Nfo']

export const METADATA_LANGUAGES = [
  { value: 'zh-CN', label: '简体中文 (zh-CN)' },
  { value: 'zh-TW', label: '繁体中文 (zh-TW)' },
  { value: 'en', label: 'English' },
  { value: 'ja', label: '日本語' },
  { value: 'ko', label: '한국어' },
  { value: 'fr', label: 'Français' },
  { value: 'de', label: 'Deutsch' },
  { value: 'es', label: 'Español' },
  { value: 'it', label: 'Italiano' },
  { value: 'pt', label: 'Português' },
  { value: 'ru', label: 'Русский' },
]

export const IMAGE_LANGUAGE_OPTIONS = [
  { value: '', label: '跟随元数据语言' },
  { value: 'none', label: '优先无字图' },
  { value: 'zh-CN', label: '简体中文' },
  { value: 'zh-TW', label: '繁体中文' },
  { value: 'en', label: 'English' },
  { value: 'ja', label: '日本語' },
  { value: 'ko', label: '한국어' },
]

export const AUTO_REFRESH_INTERVAL_OPTIONS = [
  { value: '0', label: '从不' },
  { value: '30', label: '每 30 天' },
  { value: '60', label: '每 60 天' },
  { value: '90', label: '每 90 天' },
]

export const COLLECTION_TYPES = [
  { value: 'movies', label: '电影' },
  { value: 'tvshows', label: '电视剧' },
  { value: 'music', label: '音乐', unsupported: true },
  { value: 'books', label: '图书', unsupported: true },
  { value: 'audiobooks', label: '有声书', unsupported: true },
  { value: 'musicvideos', label: '音乐视频', unsupported: true },
  { value: 'homevideos', label: '家庭视频', unsupported: true },
  { value: 'mixed', label: '混合内容', unsupported: true },
]
