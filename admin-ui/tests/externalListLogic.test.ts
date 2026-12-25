import test from 'node:test'
import assert from 'node:assert/strict'
import type { ExternalList } from '../src/api.js'
import {
  applyExternalListPreset,
  AUTO_REFRESH_OPTIONS,
  createExternalListDraft,
  externalListOutputModeLabel,
  externalListProviderLabel,
  externalListStatusBadge,
  extractTmdbListId,
  FALLBACK_EXTERNAL_LIST_PRESETS,
  formatAutoRefreshLabel,
  formatExternalListProgress,
  formatExternalListSource,
  normalizeMdbListSourceUrl,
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
