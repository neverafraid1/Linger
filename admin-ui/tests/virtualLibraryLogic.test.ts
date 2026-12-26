import test from 'node:test'
import assert from 'node:assert/strict'
import {
  applyVirtualOutputModeConstraints,
  buildVirtualLibraryConfig,
  createVirtualLibraryDraft,
  DEFAULT_VIRTUAL_LIBRARY_CONFIG,
  formatVirtualLibrarySummary,
  normalizeExternalIdToken,
  normalizeVirtualOutputMode,
  parseCsvTokens,
  parseExternalIdTokens,
  parseIdTokens,
  parseOptionalFloat,
  parseOptionalInt,
  virtualCollectionTypeLabel,
  virtualOutputModeLabel,
} from '../src/pages/virtualLibraryLogic.js'

test('parseCsvTokens splits ASCII and Chinese delimiters, trims, and deduplicates case-insensitively', () => {
  assert.deepEqual(
    parseCsvTokens(' 科幻, 悬疑，Sci-Fi、sci-fi ,  , 动画，悬疑 '),
    ['科幻', '悬疑', 'Sci-Fi', '动画'],
  )
  assert.deepEqual(parseCsvTokens('   ,,, ，、 '), [])
})

test('parseIdTokens keeps only positive numeric IDs and deduplicates in order', () => {
  assert.deepEqual(
    parseIdTokens('1024, 2048，1024  0 -5 3.14 abc 007 4096\n2048'),
    ['1024', '2048', '4096'],
  )
  assert.deepEqual(parseIdTokens('0, -1, foo'), [])
})

test('parseOptionalInt and parseOptionalFloat handle blanks, valid numbers, and malformed input', () => {
  assert.equal(parseOptionalInt(''), null)
  assert.equal(parseOptionalInt('   '), null)
  assert.equal(parseOptionalInt('2024'), 2024)
  assert.equal(parseOptionalInt(' 120 '), 120)
  assert.equal(parseOptionalInt('12.5'), null)
  assert.equal(parseOptionalInt('12px'), null)

  assert.equal(parseOptionalFloat(''), null)
  assert.equal(parseOptionalFloat('8'), 8)
  assert.equal(parseOptionalFloat(' 7.5 '), 7.5)
  assert.equal(parseOptionalFloat('.5'), 0.5)
  assert.equal(parseOptionalFloat('8.5分'), null)
  assert.equal(parseOptionalFloat('NaN'), null)
})

test('virtualCollectionTypeLabel maps known collection types and preserves unknown labels', () => {
  assert.equal(virtualCollectionTypeLabel('movies'), '电影')
  assert.equal(virtualCollectionTypeLabel('tvshows'), '电视剧')
  assert.equal(virtualCollectionTypeLabel('mixed'), '电影与剧集')
  assert.equal(virtualCollectionTypeLabel('custom'), 'custom')
})

test('formatVirtualLibrarySummary returns empty list for default rules config', () => {
  assert.deepEqual(formatVirtualLibrarySummary(DEFAULT_VIRTUAL_LIBRARY_CONFIG, {}), [])
  assert.deepEqual(formatVirtualLibrarySummary(undefined, {}), [])
})

test('formatVirtualLibrarySummary summarizes taste_recommend mode and active rule pills', () => {
  assert.deepEqual(
    formatVirtualLibrarySummary(
      {
        ...DEFAULT_VIRTUAL_LIBRARY_CONFIG,
        Mode: 'taste_recommend',
        TasteSeedDays: 60,
        WatchedFilter: 'unplayed',
        MaxItems: 24,
      },
      {},
    ),
    ['猜你喜欢（近 60 天偏好）', '仅未看', '上限 24 条'],
  )
})

test('formatVirtualLibrarySummary formats all rule filter categories accurately', () => {
  const summary = formatVirtualLibrarySummary(
    {
      ...DEFAULT_VIRTUAL_LIBRARY_CONFIG,
      SourceLibraryIds: ['1', '99'],
      Genres: ['科幻', '悬疑'],
      ExcludeGenres: ['恐怖'],
      Tags: ['IMAX'],
      ExcludeTags: ['试看'],
      ProductionLocations: ['中国', '日本'],
      Studios: ['A24'],
      People: ['Christopher Nolan', '宫崎骏'],
      MinCommunityRating: 7.5,
      MaxCommunityRating: 9,
      MinYear: 2020,
      MaxYear: 2025,
      MinRuntimeMinutes: 75,
      MaxRuntimeMinutes: 120,
      Resolution: '4k',
      HdrMode: 'dolby_vision',
      AddedWithinDays: 30,
      WatchedFilter: 'favorite',
      RandomPickEvery: 'week',
      MaxItems: 50,
      PinnedItemIds: ['10', '20', '30'],
    },
    { '1': '电影库' },
  )

  assert.deepEqual(summary, [
    '来源：电影库、#99',
    '类型：科幻 / 悬疑',
    '排除类型：恐怖',
    '标签：IMAX',
    '排除标签：试看',
    '地区：中国 / 日本',
    '出品：A24',
    '人物：Christopher Nolan / 宫崎骏',
    '评分 7.5–9.0',
    '2020–2025',
    '时长 75–120 分钟',
    '4K',
    '杜比视界',
    '近 30 天入库',
    '仅收藏',
    '每周随机',
    '上限 50 条',
    '置顶 3 条',
  ])
})

test('formatVirtualLibrarySummary handles single-bound ranges and secondary enum variants', () => {
  assert.deepEqual(
    formatVirtualLibrarySummary(
      {
        ...DEFAULT_VIRTUAL_LIBRARY_CONFIG,
        MinCommunityRating: 8,
        MinYear: 2024,
        MaxRuntimeMinutes: 120,
        Resolution: 'hd',
        HdrMode: 'hdr10',
        WatchedFilter: 'played',
        RandomPickEvery: 'day',
      },
      {},
    ),
    ['评分 ≥ 8.0', '2024+', '时长 ≤ 120 分钟', 'HD', 'HDR10', '仅已看', '每日随机'],
  )

  assert.deepEqual(
    formatVirtualLibrarySummary(
      {
        ...DEFAULT_VIRTUAL_LIBRARY_CONFIG,
        MaxCommunityRating: 6.5,
        MinYear: 2023,
        MaxYear: 2023,
        MinRuntimeMinutes: 90,
        HdrMode: 'hdr',
      },
      {},
    ),
    ['评分 ≤ 6.5', '2023 年', '时长 ≥ 90 分钟', 'HDR'],
  )
})

test('createVirtualLibraryDraft and buildVirtualLibraryConfig round-trip and validate boundaries', () => {
  const draft = createVirtualLibraryDraft({
    Name: '两小时内高分电影',
    CollectionType: 'movies',
    Config: {
      ...DEFAULT_VIRTUAL_LIBRARY_CONFIG,
      Genres: ['科幻', '剧情'],
      People: ['Christopher Nolan', 'Denis Villeneuve'],
      MinCommunityRating: 7.8,
      MaxRuntimeMinutes: 120,
      PinnedItemIds: ['101', '202'],
    },
  })
  const built = buildVirtualLibraryConfig(draft)
  assert.equal(built.error, undefined)
  assert.deepEqual(built.config?.Genres, ['科幻', '剧情'])
  assert.deepEqual(built.config?.People, ['Christopher Nolan', 'Denis Villeneuve'])
  assert.equal(built.config?.MinCommunityRating, 7.8)
  assert.equal(built.config?.MaxRuntimeMinutes, 120)
  assert.deepEqual(built.config?.PinnedItemIds, ['101', '202'])

  assert.equal(buildVirtualLibraryConfig({ ...draft, minYear: '1869' }).error, '起始年份须为 1870 至 2150 的整数')
  assert.ok(buildVirtualLibraryConfig({ ...draft, maxYear: '2151' }).error)
  assert.ok(buildVirtualLibraryConfig({ ...draft, minYear: '2025', maxYear: '2020' }).error)
  assert.equal(buildVirtualLibraryConfig({ ...draft, minCommunityRating: '10.5' }).error, '最低评分须为 0 至 10 的数字')
  assert.ok(buildVirtualLibraryConfig({ ...draft, maxItems: '501' }).error)
  assert.ok(buildVirtualLibraryConfig({ ...draft, mode: 'taste_recommend', tasteSeedDays: '0' }).error)
  assert.equal(buildVirtualLibraryConfig({ ...draft, mode: 'rules', tasteSeedDays: '0' }).config?.TasteSeedDays, 90)
  assert.ok(buildVirtualLibraryConfig({ ...draft, minRuntimeMinutes: '0' }).error)
  assert.equal(buildVirtualLibraryConfig({ ...draft, maxRuntimeMinutes: '1441' }).error, '最大时长须为 1 至 1440 分钟的整数')
  assert.ok(buildVirtualLibraryConfig({ ...draft, minRuntimeMinutes: '90', maxRuntimeMinutes: '60' }).error)
})

test('OutputMode normalization enforces global BoxSet constraints for smart collections', () => {
  assert.equal(normalizeVirtualOutputMode(undefined), 'virtual_library')
  assert.equal(normalizeVirtualOutputMode('virtual_library'), 'virtual_library')
  assert.equal(normalizeVirtualOutputMode('collection'), 'collection')
  assert.equal(virtualOutputModeLabel('virtual_library'), '虚拟媒体库')
  assert.equal(virtualOutputModeLabel('collection'), '智能合集 (BoxSet)')

  // Creating a virtual_library draft preserves taste_recommend and per-user watchedFilter
  const virtualDraft = createVirtualLibraryDraft({
    Name: '猜你喜欢',
    OutputMode: 'virtual_library',
    Config: {
      ...DEFAULT_VIRTUAL_LIBRARY_CONFIG,
      Mode: 'taste_recommend',
      WatchedFilter: 'unplayed',
    },
  })
  assert.equal(virtualDraft.outputMode, 'virtual_library')
  assert.equal(virtualDraft.mode, 'taste_recommend')
  assert.equal(virtualDraft.watchedFilter, 'unplayed')

  // Switching OutputMode to collection resets taste_recommend -> rules and watchedFilter -> any
  const switchedToCollection = applyVirtualOutputModeConstraints(virtualDraft, 'collection')
  assert.equal(switchedToCollection.outputMode, 'collection')
  assert.equal(switchedToCollection.mode, 'rules')
  assert.equal(switchedToCollection.watchedFilter, 'any')

  // Creating a collection draft directly from a template with WatchedFilter/taste_recommend normalizes both
  const collectionDraft = createVirtualLibraryDraft({
    Name: '高分科幻合集',
    CollectionType: 'movies',
    OutputMode: 'collection',
    Config: {
      ...DEFAULT_VIRTUAL_LIBRARY_CONFIG,
      Mode: 'taste_recommend',
      WatchedFilter: 'favorite',
      Genres: ['科幻'],
      MinCommunityRating: 8.2,
    },
  })
  assert.equal(collectionDraft.outputMode, 'collection')
  assert.equal(collectionDraft.mode, 'rules')
  assert.equal(collectionDraft.watchedFilter, 'any')

  const built = buildVirtualLibraryConfig({
    ...collectionDraft,
    mode: 'taste_recommend',
    watchedFilter: 'unplayed',
  })
  assert.equal(built.error, undefined)
  assert.equal(built.config?.Mode, 'rules')
  assert.equal(built.config?.WatchedFilter, 'any')
  assert.deepEqual(built.config?.Genres, ['科幻'])
  assert.equal(built.config?.MinCommunityRating, 8.2)
})

test('ExternalIds normalize IMDb/TMDB/TVDB tokens, validate errors, summarize, and round-trip', () => {
  assert.equal(normalizeExternalIdToken('tt0029583'), 'imdb:tt0029583')
  assert.equal(normalizeExternalIdToken('IMDB:TT0120762'), 'imdb:tt0120762')
  assert.equal(normalizeExternalIdToken('imdb:0120762'), 'imdb:tt0120762')
  assert.equal(normalizeExternalIdToken('441705'), 'tmdb:441705')
  assert.equal(normalizeExternalIdToken('tmdb:441705'), 'tmdb:441705')
  assert.equal(normalizeExternalIdToken('TVDB:199360'), 'tvdb:199360')
  assert.equal(normalizeExternalIdToken('0'), null)
  assert.equal(normalizeExternalIdToken('tmdb:0'), null)
  assert.equal(normalizeExternalIdToken('tvdb:abc'), null)
  assert.equal(normalizeExternalIdToken('foo:123'), null)
  assert.equal(normalizeExternalIdToken('ttxyz'), null)

  const parsed = parseExternalIdTokens(
    'tt0029583, imdb:tt0029583\n441705 tmdb:441705，tvdb:199360、tt0120762',
  )
  assert.deepEqual(parsed.invalidTokens, [])
  assert.deepEqual(parsed.ids, [
    'imdb:tt0029583',
    'tmdb:441705',
    'tvdb:199360',
    'imdb:tt0120762',
  ])

  const draft = createVirtualLibraryDraft({
    Name: '迪士尼经典合集',
    Overview: '按 IMDb / TMDB 指定片单自动维护',
    CollectionType: 'movies',
    OutputMode: 'collection',
    Config: {
      ...DEFAULT_VIRTUAL_LIBRARY_CONFIG,
      ExternalIds: ['imdb:tt0029583', 'tmdb:441705'],
    },
  })
  assert.equal(draft.overview, '按 IMDb / TMDB 指定片单自动维护')
  assert.equal(draft.externalIdsText, 'imdb:tt0029583, tmdb:441705')

  const built = buildVirtualLibraryConfig({
    ...draft,
    externalIdsText: 'tt0029583, tt0120762\ntmdb:441705 tvdb:199360',
  })
  assert.equal(built.error, undefined)
  assert.deepEqual(built.config?.ExternalIds, [
    'imdb:tt0029583',
    'imdb:tt0120762',
    'tmdb:441705',
    'tvdb:199360',
  ])
  assert.deepEqual(formatVirtualLibrarySummary(built.config, {}), ['指定 ID 4 项'])

  const invalidResult = buildVirtualLibraryConfig({
    ...draft,
    externalIdsText: 'tt0029583, bad-token',
  })
  assert.equal(invalidResult.config, undefined)
  assert.ok(invalidResult.error?.includes('bad-token'))
})
