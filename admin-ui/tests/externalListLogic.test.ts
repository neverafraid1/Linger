import test from 'node:test'
import assert from 'node:assert/strict'
import type { ExternalList } from '../src/api.js'
import {
  applyExternalListPreset,
  applyExternalListSourceInput,
  AUTO_REFRESH_OPTIONS,
  createExternalListDraft,
  detectExternalListProvider,
  externalListOutputModeLabel,
  externalListProviderLabel,
  externalListStatusBadge,
  extractTmdbListId,
  FALLBACK_EXTERNAL_LIST_PRESETS,
  formatAutoRefreshLabel,
  formatExternalListProgress,
  formatExternalListSource,
  inferTraktChartCollectionType,
  normalizeMdbListSourceUrl,
  normalizeTraktListSourceUrl,
  parseTraktListSource,
  validateExternalListDraft,
} from '../src/pages/externalListLogic.js'

function makeList(overrides: Partial<ExternalList> = {}): ExternalList {
  return {
    Id: 'list-1',
    Name: 'IMDb Top 250',
    Provider: 'mdblist',
    SourceUrl: 'https://mdblist.com/lists/linaspurinis/top-250-movies/json',
    SourceListId: '',
    OutputMode: 'virtual_library',
    TargetLibraryId: 'lib-100',
    TargetCollectionId: null,
    ShowMissingItems: true,
    CollectionType: 'movies',
    SourceLibraryIds: [],
    PinnedItemIds: [],
    MaxItems: null,
    AutoRefreshHours: 24,
    Enabled: true,
    LastSyncedAt: null,
    LastSyncStatus: 'never',
    LastError: null,
    TotalEntries: 0,
    MatchedEntries: 0,
    CreatedAt: '2026-01-01T00:00:00Z',
    ...overrides,
  }
}

test('fallback presets cover IMDb Top 250, MCU, and DC and validate cleanly', () => {
  assert.equal(FALLBACK_EXTERNAL_LIST_PRESETS.length, 3)
  assert.ok(FALLBACK_EXTERNAL_LIST_PRESETS.some(item => item.Name.includes('IMDb Top 250')))
  assert.ok(FALLBACK_EXTERNAL_LIST_PRESETS.some(item => item.Name.includes('MCU')))
  assert.ok(FALLBACK_EXTERNAL_LIST_PRESETS.some(item => item.Name.includes('DC')))

  for (const preset of FALLBACK_EXTERNAL_LIST_PRESETS) {
    const draft = applyExternalListPreset(createExternalListDraft(), preset)
    const validated = validateExternalListDraft(draft)
    assert.equal(validated.ok, true)
    if (validated.ok) {
      assert.equal(validated.payload.Name, preset.Name)
      assert.equal(validated.payload.Provider, preset.Provider)
      assert.equal(validated.payload.ShowMissingItems, preset.ShowMissingItems)
    }
  }
})

test('provider, output mode, and auto refresh labels format accurately', () => {
  assert.equal(externalListProviderLabel('mdblist'), 'MDBList')
  assert.equal(externalListProviderLabel('tmdb_list'), 'TMDB 片单')
  assert.equal(externalListProviderLabel('trakt_list'), 'Trakt')
  assert.equal(externalListOutputModeLabel('virtual_library'), '虚拟媒体库')
  assert.equal(externalListOutputModeLabel('collection'), '智能合集')

  assert.deepEqual(
    AUTO_REFRESH_OPTIONS.map(option => option.value),
    [0, 6, 12, 24, 72],
  )
  assert.equal(formatAutoRefreshLabel(0), '仅手动刷新')
  assert.equal(formatAutoRefreshLabel(24), '每天（24 小时）')
  assert.equal(formatAutoRefreshLabel(48), '每 48 小时')
})

test('externalListStatusBadge maps sync states to expected labels and tones', () => {
  assert.deepEqual(
    externalListStatusBadge(makeList({ LastSyncStatus: 'ok', LastSyncedAt: '2026-02-01T00:00:00Z' })),
    { label: '已同步', tone: 'success' },
  )
  assert.deepEqual(
    externalListStatusBadge(makeList({ LastSyncStatus: 'synced' })),
    { label: '已同步', tone: 'success' },
  )
  assert.deepEqual(
    externalListStatusBadge(makeList({ LastSyncStatus: 'failed', LastError: 'HTTP 502' })),
    { label: '同步失败', tone: 'danger' },
  )
  assert.deepEqual(
    externalListStatusBadge(makeList({ LastSyncStatus: 'syncing' })),
    { label: '同步中', tone: 'warning' },
  )
  assert.deepEqual(
    externalListStatusBadge(makeList({ LastSyncStatus: 'partial' })),
    { label: '部分同步', tone: 'warning' },
  )
  assert.deepEqual(
    externalListStatusBadge(makeList({ LastSyncStatus: 'never', LastSyncedAt: null })),
    { label: '未同步', tone: 'neutral' },
  )
})

test('formatExternalListProgress and formatExternalListSource render user-friendly summaries', () => {
  assert.equal(formatExternalListProgress(makeList()), '尚未同步')
  assert.equal(
    formatExternalListProgress(
      makeList({ LastSyncedAt: '2026-02-01T00:00:00Z', MatchedEntries: 182, TotalEntries: 250 }),
    ),
    '已入库 182 / 250 条',
  )
  assert.equal(
    formatExternalListProgress(
      makeList({ LastSyncedAt: '2026-02-01T00:00:00Z', MatchedEntries: 0, TotalEntries: 0 }),
    ),
    '已入库 0 / 0 条',
  )

  assert.equal(
    formatExternalListSource(makeList()),
    'https://mdblist.com/lists/linaspurinis/top-250-movies/json',
  )
  assert.equal(
    formatExternalListSource(makeList({ Provider: 'tmdb_list', SourceUrl: '', SourceListId: '8254123' })),
    'TMDB #8254123',
  )
  assert.equal(
    formatExternalListSource(
      makeList({
        Provider: 'trakt_list',
        SourceUrl: 'https://trakt.tv/movies/trending',
        SourceListId: 'movies/trending',
      }),
    ),
    'https://trakt.tv/movies/trending',
  )
  assert.equal(
    formatExternalListSource(
      makeList({
        Provider: 'trakt_list',
        SourceUrl: '',
        SourceListId: 'users/alex/lists/top-sci-fi',
      }),
    ),
    'https://trakt.tv/users/alex/lists/top-sci-fi',
  )
})

test('normalizeMdbListSourceUrl accepts full URLs, list pages, and user/slug shorthands', () => {
  assert.equal(
    normalizeMdbListSourceUrl('https://mdblist.com/lists/linaspurinis/top-250-movies/json'),
    'https://mdblist.com/lists/linaspurinis/top-250-movies/json',
  )
  assert.equal(
    normalizeMdbListSourceUrl('https://www.mdblist.com/lists/linaspurinis/top-250-movies/'),
    'https://mdblist.com/lists/linaspurinis/top-250-movies/json',
  )
  assert.equal(
    normalizeMdbListSourceUrl('linaspurinis/top-250-movies'),
    'https://mdblist.com/lists/linaspurinis/top-250-movies/json',
  )
  assert.equal(
    normalizeMdbListSourceUrl('lists/garycrawfordgc/marvel-cinematic-universe'),
    'https://mdblist.com/lists/garycrawfordgc/marvel-cinematic-universe/json',
  )
  assert.equal(
    normalizeMdbListSourceUrl('https://proxy.example.com/imdb.json'),
    'https://proxy.example.com/imdb.json',
  )
  assert.equal(normalizeMdbListSourceUrl(''), null)
  assert.equal(normalizeMdbListSourceUrl('not-a-valid-slug'), null)
  assert.equal(normalizeMdbListSourceUrl('javascript:alert(1)'), null)
  assert.equal(normalizeMdbListSourceUrl('https://mdblist.com/lists/only-user'), null)
})

test('extractTmdbListId extracts numeric IDs from raw numbers and TMDB URLs', () => {
  assert.equal(extractTmdbListId('8254123'), '8254123')
  assert.equal(extractTmdbListId('https://www.themoviedb.org/list/8254123'), '8254123')
  assert.equal(
    extractTmdbListId('https://www.themoviedb.org/list/8254123-marvel-cinematic-universe?language=zh-CN'),
    '8254123',
  )
  assert.equal(extractTmdbListId('themoviedb.org/list/42-top-picks'), '42')
  assert.equal(extractTmdbListId('0'), null)
  assert.equal(extractTmdbListId('-10'), null)
  assert.equal(extractTmdbListId('https://www.themoviedb.org/movie/550'), null)
  assert.equal(extractTmdbListId('https://example.com/list/8254123'), null)
})

test('validateExternalListDraft validates name, source, maxItems, pinned IDs, and round-trips drafts', () => {
  const base = createExternalListDraft(
    makeList({
      SourceLibraryIds: ['1', '2'],
      PinnedItemIds: ['101', '202'],
      MaxItems: 100,
    }),
  )
  const okResult = validateExternalListDraft({
    ...base,
    name: '  IMDb Top 250  ',
    sourceUrl: 'linaspurinis/top-250-movies',
    pinnedItemIdsText: '101, 202，101 bad 0',
    maxItems: '250',
  })
  assert.equal(okResult.ok, true)
  if (okResult.ok) {
    assert.equal(okResult.payload.Name, 'IMDb Top 250')
    assert.equal(okResult.payload.SourceUrl, 'https://mdblist.com/lists/linaspurinis/top-250-movies/json')
    assert.equal(okResult.payload.SourceListId, '')
    assert.equal(okResult.payload.MaxItems, 250)
    assert.deepEqual(okResult.payload.PinnedItemIds, ['101', '202'])
    assert.deepEqual(okResult.payload.SourceLibraryIds, ['1', '2'])
    assert.equal(okResult.payload.OutputMode, 'virtual_library')
    assert.equal(okResult.payload.SyncNow, true)
    assert.equal('OutputMode' in okResult.updatePayload, false)
    assert.equal('SyncNow' in okResult.updatePayload, false)
  }

  const tmdbResult = validateExternalListDraft({
    ...base,
    provider: 'tmdb_list',
    sourceListId: 'https://www.themoviedb.org/list/8254123-mcu',
    outputMode: 'collection',
    maxItems: '',
  })
  assert.equal(tmdbResult.ok, true)
  if (tmdbResult.ok) {
    assert.equal(tmdbResult.payload.Provider, 'tmdb_list')
    assert.equal(tmdbResult.payload.SourceListId, '8254123')
    assert.equal(tmdbResult.payload.SourceUrl, '')
    assert.equal(tmdbResult.payload.MaxItems, null)
    assert.equal(tmdbResult.payload.OutputMode, 'collection')
  }

  assert.equal(validateExternalListDraft({ ...base, name: '   ' }).ok, false)
  assert.equal(validateExternalListDraft({ ...base, provider: 'mdblist', sourceUrl: 'bad' }).ok, false)
  assert.equal(validateExternalListDraft({ ...base, provider: 'tmdb_list', sourceListId: 'abc' }).ok, false)
  assert.equal(validateExternalListDraft({ ...base, maxItems: '0' }).ok, false)
  assert.equal(validateExternalListDraft({ ...base, maxItems: '501' }).ok, false)
  assert.equal(validateExternalListDraft({ ...base, maxItems: '12.5' }).ok, false)
  assert.equal(validateExternalListDraft({ ...base, autoRefreshHours: -1 }).ok, false)
})

test('trakt_list URL normalization, auto-detection, overview, and adoptCollectionId validate cleanly', () => {
  assert.deepEqual(
    parseTraktListSource('https://app.trakt.tv/users/giladg/lists/latest-4k-releases/items?sort=rank'),
    {
      sourceUrl: 'https://trakt.tv/users/giladg/lists/latest-4k-releases',
      sourceListId: 'users/giladg/lists/latest-4k-releases',
    },
  )
  assert.equal(
    normalizeTraktListSourceUrl('trakt.tv/movies/trending/'),
    'https://trakt.tv/movies/trending',
  )
  assert.equal(
    normalizeTraktListSourceUrl('shows/anticipated'),
    'https://trakt.tv/shows/anticipated',
  )
  assert.equal(
    normalizeTraktListSourceUrl('https://trakt.tv/lists/98765'),
    'https://trakt.tv/lists/98765',
  )
  assert.equal(normalizeTraktListSourceUrl('98765'), 'https://trakt.tv/lists/98765')
  assert.equal(normalizeTraktListSourceUrl('https://trakt.tv/movies/unknown-chart'), null)
  assert.equal(normalizeTraktListSourceUrl('https://trakt.tv/users/../lists/foo'), null)
  assert.equal(normalizeTraktListSourceUrl('https://example.com/movies/trending'), null)
  assert.equal(normalizeTraktListSourceUrl('javascript:alert(1)'), null)

  // Provider URL auto-detection switches provider and updates the matching field
  assert.equal(detectExternalListProvider('https://trakt.tv/movies/trending'), 'trakt_list')
  assert.equal(detectExternalListProvider('https://www.themoviedb.org/list/8254123'), 'tmdb_list')
  assert.equal(detectExternalListProvider('https://mdblist.com/lists/a/b'), 'mdblist')

  const initialDraft = createExternalListDraft()
  const switchedToTrakt = applyExternalListSourceInput(
    initialDraft,
    'https://trakt.tv/users/alex/lists/sci-fi',
  )
  assert.equal(switchedToTrakt.provider, 'trakt_list')
  assert.equal(switchedToTrakt.sourceUrl, 'https://trakt.tv/users/alex/lists/sci-fi')

  const switchedToTmdb = applyExternalListSourceInput(
    switchedToTrakt,
    'https://www.themoviedb.org/list/8254123',
  )
  assert.equal(switchedToTmdb.provider, 'tmdb_list')
  assert.equal(switchedToTmdb.sourceListId, 'https://www.themoviedb.org/list/8254123')

  // Adopt target locks outputMode to collection, pre-fills name & overview, and passes AdoptCollectionId
  const adoptedDraft = createExternalListDraft(null, {
    id: 'col-42',
    name: '热门科幻片单',
    overview: '已有静态合集简介',
  })
  assert.equal(adoptedDraft.outputMode, 'collection')
  assert.equal(adoptedDraft.name, '热门科幻片单')
  assert.equal(adoptedDraft.overview, '已有静态合集简介')
  assert.equal(adoptedDraft.adoptCollectionId, 'col-42')

  const validatedAdopt = validateExternalListDraft({
    ...adoptedDraft,
    provider: 'trakt_list',
    sourceUrl: 'https://trakt.tv/movies/trending',
    overview: '  更新后的合集简介  ',
  })
  assert.equal(validatedAdopt.ok, true)
  if (validatedAdopt.ok) {
    assert.equal(validatedAdopt.payload.Provider, 'trakt_list')
    assert.equal(validatedAdopt.payload.SourceUrl, 'https://trakt.tv/movies/trending')
    assert.equal(validatedAdopt.payload.SourceListId, 'movies/trending')
    assert.equal(validatedAdopt.payload.OutputMode, 'collection')
    assert.equal(validatedAdopt.payload.AdoptCollectionId, 'col-42')
    assert.equal(validatedAdopt.payload.Overview, '更新后的合集简介')
    assert.equal('AdoptCollectionId' in validatedAdopt.updatePayload, false)
    assert.equal(validatedAdopt.updatePayload.Overview, '更新后的合集简介')
  }
})

test('inferTraktChartCollectionType auto-switches collectionType and rejects mismatched Trakt charts', () => {
  assert.equal(inferTraktChartCollectionType('https://trakt.tv/shows/trending'), 'tvshows')
  assert.equal(inferTraktChartCollectionType('https://www.trakt.tv/shows/popular/'), 'tvshows')
  assert.equal(inferTraktChartCollectionType('https://app.trakt.tv/shows/anticipated?page=1'), 'tvshows')
  assert.equal(inferTraktChartCollectionType('trakt.tv/shows/boxoffice'), 'tvshows')
  assert.equal(inferTraktChartCollectionType('shows/trending'), 'tvshows')
  assert.equal(inferTraktChartCollectionType('shows/popular'), 'tvshows')
  assert.equal(inferTraktChartCollectionType('shows/anticipated'), 'tvshows')

  assert.equal(inferTraktChartCollectionType('https://trakt.tv/movies/trending'), 'movies')
  assert.equal(inferTraktChartCollectionType('trakt.tv/movies/popular'), 'movies')
  assert.equal(inferTraktChartCollectionType('movies/trending'), 'movies')
  assert.equal(inferTraktChartCollectionType('movies/popular'), 'movies')
  assert.equal(inferTraktChartCollectionType('movies/anticipated'), 'movies')

  assert.equal(inferTraktChartCollectionType('https://trakt.tv/users/alex/lists/sci-fi'), null)
  assert.equal(inferTraktChartCollectionType('users/alex/lists/shows'), null)
  assert.equal(inferTraktChartCollectionType('https://trakt.tv/lists/98765'), null)
  assert.equal(inferTraktChartCollectionType('https://example.com/shows/trending'), null)
  assert.equal(inferTraktChartCollectionType('shows/not-a-chart'), null)

  // Pasting an official Trakt TV chart URL into a new draft (defaulting to 'movies') auto-switches both provider & collectionType
  const baseDraft = createExternalListDraft()
  assert.equal(baseDraft.collectionType, 'movies')

  const afterShowsChart = applyExternalListSourceInput(baseDraft, 'https://trakt.tv/shows/trending')
  assert.equal(afterShowsChart.provider, 'trakt_list')
  assert.equal(afterShowsChart.collectionType, 'tvshows')

  // Pasting a user list preserves the current collectionType
  const afterUserList = applyExternalListSourceInput(
    afterShowsChart,
    'https://trakt.tv/users/alex/lists/sci-fi',
  )
  assert.equal(afterUserList.provider, 'trakt_list')
  assert.equal(afterUserList.collectionType, 'tvshows')

  // Pasting an official Trakt movie chart switches collectionType back to 'movies'
  const afterMoviesChart = applyExternalListSourceInput(
    afterUserList,
    'https://trakt.tv/movies/popular',
  )
  assert.equal(afterMoviesChart.provider, 'trakt_list')
  assert.equal(afterMoviesChart.collectionType, 'movies')

  // Preset application also auto-infers Trakt chart collectionType
  const presetApplied = applyExternalListPreset(baseDraft, {
    Id: 'trakt_trending_shows',
    Name: 'Trakt 热门剧集',
    Description: 'Trakt 实时热门剧集榜单',
    Provider: 'trakt_list',
    SourceUrl: 'https://trakt.tv/shows/trending',
    SourceListId: 'shows/trending',
    CollectionType: 'movies',
    ShowMissingItems: true,
  })
  assert.equal(presetApplied.collectionType, 'tvshows')

  // Validation rejects mismatched Trakt official chart & collectionType, while allowing exact match or 'mixed'
  const mismatchedShows = validateExternalListDraft({
    ...afterShowsChart,
    name: 'Trakt 热门剧集',
    collectionType: 'movies',
  })
  assert.equal(mismatchedShows.ok, false)
  if (!mismatchedShows.ok) {
    assert.ok(mismatchedShows.error.includes('剧集'))
  }

  const mismatchedMovies = validateExternalListDraft({
    ...afterMoviesChart,
    name: 'Trakt 热门电影',
    collectionType: 'tvshows',
  })
  assert.equal(mismatchedMovies.ok, false)
  if (!mismatchedMovies.ok) {
    assert.ok(mismatchedMovies.error.includes('电影'))
  }

  assert.equal(
    validateExternalListDraft({
      ...afterShowsChart,
      name: 'Trakt 热门剧集',
      collectionType: 'tvshows',
    }).ok,
    true,
  )
  assert.equal(
    validateExternalListDraft({
      ...afterShowsChart,
      name: 'Trakt 热门剧集（混合）',
      collectionType: 'mixed',
    }).ok,
    true,
  )
})
