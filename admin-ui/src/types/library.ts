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
  // Linger-specific post-scan automation. The prefix prevents collisions with
  // Emby's LibraryOptions contract while remaining safe for Emby clients to ignore.
  LingerExtractMediaInfoDuringLibraryScan: boolean
  LingerRefreshMetadataDuringLibraryScan: boolean
  LingerPostScanTaskConcurrency: number
  // When deleting a .strm item, also delete its resolved local target file.
  // URLs are never fetched or deleted.
  LingerDeepDelete: boolean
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
  SampleIgnoreSize: number  // bytes，默认 314572800 (300MB)

  // 元数据存储
  SaveLocalMetadata: boolean
  SaveMetadataHidden: boolean
  SaveLocalThumbnailSets: boolean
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

  // 元数据语言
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

  // 合集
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
  LingerExtractMediaInfoDuringLibraryScan: true,
  LingerRefreshMetadataDuringLibraryScan: true,
  LingerPostScanTaskConcurrency: 2,
  LingerDeepDelete: false,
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
  SaveMetadataHidden: false,
  SaveLocalThumbnailSets: false,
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
  PreferredMetadataLanguage: 'zh-CN',
  PreferredImageLanguage: 'zh-CN',
  ContentType: '',
  MetadataCountryCode: 'US',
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
  ImportCollections: true,
  MinCollectionItems: 2,
  MinResumePct: 3,
  MaxResumePct: 90,
  MinResumeDurationSeconds: 120,
  ThumbnailImagesIntervalSeconds: 10,
  TypeOptions: [],
}

// 按内容类型的默认 TypeOptions
export const DEFAULT_TYPE_OPTIONS: Record<string, TypeOption[]> = {
  movies: [
    {
      Type: 'Movie',
      MetadataFetchers: ['TheMovieDb', 'TheTVDB'],
      MetadataFetcherOrder: [],
      ImageFetchers: ['TheMovieDb', 'FanArt', 'TheTVDB'],
      ImageFetcherOrder: [],
      ImageOptions: [],
    },
  ],
  tvshows: [
    {
      Type: 'Series',
      MetadataFetchers: ['TheMovieDb', 'TheTVDB'],
      MetadataFetcherOrder: [],
      ImageFetchers: ['TheMovieDb', 'FanArt', 'TheTVDB'],
      ImageFetcherOrder: [],
      ImageOptions: [],
    },
    {
      Type: 'Season',
      MetadataFetchers: ['TheMovieDb', 'TheTVDB'],
      MetadataFetcherOrder: [],
      ImageFetchers: ['TheMovieDb', 'TheTVDB', 'FanArt'],
      ImageFetcherOrder: [],
      ImageOptions: [],
    },
    {
      Type: 'Episode',
      MetadataFetchers: ['TheMovieDb', 'TheTVDB'],
      MetadataFetcherOrder: [],
      ImageFetchers: ['TheMovieDb', 'TheTVDB'],
      ImageFetcherOrder: [],
      ImageOptions: [],
    },
  ],
}

// 可用的元数据提供者（按内容类型）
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

export const IMAGE_FETCHERS: Record<string, Record<string, string[]>> = {
  movies: {
    Movie: ['TheMovieDb', 'FanArt', 'TheTVDB'],
  },
  tvshows: {
    Series: ['TheMovieDb', 'FanArt', 'TheTVDB'],
    Season: ['TheMovieDb', 'TheTVDB', 'FanArt'],
    Episode: ['TheMovieDb', 'TheTVDB'],
  },
}

export const LOCAL_METADATA_READERS = ['Nfo']
export const SUBTITLE_FETCHERS = ['Open Subtitles']

export const METADATA_LANGUAGES = [
  { value: 'zh-CN', label: 'Chinese Simplified' },
  { value: 'zh-TW', label: 'Chinese Traditional' },
  { value: 'en', label: 'English' },
  { value: 'ja', label: 'Japanese' },
  { value: 'ko', label: 'Korean' },
  { value: 'fr', label: 'French' },
  { value: 'de', label: 'German' },
  { value: 'es', label: 'Spanish' },
  { value: 'it', label: 'Italian' },
  { value: 'pt', label: 'Portuguese' },
  { value: 'ru', label: 'Russian' },
]

export const COUNTRY_CODES = [
  { value: 'US', label: '美国' },
  { value: 'CN', label: '中国' },
  { value: 'JP', label: '日本' },
  { value: 'KR', label: '韩国' },
  { value: 'GB', label: '英国' },
  { value: 'FR', label: '法国' },
  { value: 'DE', label: '德国' },
]

export const SUBTITLE_LANGUAGES = [
  { value: 'zho', label: '中文' },
  { value: 'eng', label: '英语' },
  { value: 'jpn', label: '日语' },
  { value: 'kor', label: '韩语' },
]

export const SUBTITLE_MAX_AGE_OPTIONS = [
  { value: 30, label: '30天' },
  { value: 60, label: '60天' },
  { value: 90, label: '90天' },
  { value: 180, label: '180天' },
  { value: 365, label: '365天' },
  { value: 0, label: '从不' },
]

export const THUMBNAIL_INTERVAL_OPTIONS = [
  { value: 10, label: '每10秒' },
  { value: -1, label: '章节标记' },
]

export const COLLECTION_TYPES = [
  { value: 'movies', label: '电影', icon: '🎬' },
  { value: 'tvshows', label: '电视剧', icon: '📺' },
  { value: 'music', label: '音乐', icon: '🎵', unsupported: true },
  { value: 'books', label: '图书', icon: '📚', unsupported: true },
  { value: 'audiobooks', label: '有声书', icon: '🎧', unsupported: true },
  { value: 'musicvideos', label: '音乐视频', icon: '🎸', unsupported: true },
  { value: 'homevideos', label: '家庭视频', icon: '🏠', unsupported: true },
  { value: 'mixed', label: '混合内容', icon: '📦', unsupported: true },
]
