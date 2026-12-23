import test from 'node:test'
import assert from 'node:assert/strict'
import {
  applyMigrationProgressEvent,
  buildMigrationRequestPayload,
  buildSubmittedPathMappings,
  defaultPreviewOptions,
  getDefaultHistoryDays,
  getHistoryDaysOptions,
  getMigrationJobBadge,
  getSourceLibraryDisplayMeta,
  hasUnmappedSameNameWarning,
  isLibraryMigrationJob,
  isMigrationJobActive,
  isMigrationJobFinished,
  isPathCoveredByMappings,
  collectSelectedPathStatus,
  nextSelectionsAfterSubmit,
  parseTimezoneOffsetInput,
  shouldAutoExpandPathMapping,
  validateUserMappingsForSubmit,
} from '../src/pages/embyMigrationLogic.js'

test('rejects explicit user mapping colliding with an auto-resumed source user', () => {
  const preview = {
    ServerId: 'srv-1',
    ExistingUsers: [
      {
        Id: 'local-x',
        Name: 'UserA',
        IsAdministrator: false,
        IsDisabled: true,
        SourceServerId: 'srv-1',
        SourceUserId: 'src-a',
      },
    ],
  }
  const res = validateUserMappingsForSubmit(preview, ['src-a', 'src-b'], {
    'src-a': '',
    'src-b': 'local-x',
  })
  assert.equal(res.ok, false)
})

test('defaultPreviewOptions resets destructive playlist overwrite and clamps timezone', () => {
  const next = defaultPreviewOptions(480)
  assert.equal(next.importPlaybackHistory, false)
  assert.equal(next.replaceExistingPlaylists, false)
  assert.equal(next.sourceTzOffsetMinutes, 480)
  assert.equal(defaultPreviewOptions(-999).sourceTzOffsetMinutes, -720)
})

test('parseTimezoneOffsetInput supports negative offsets and rejects partial or out-of-range text', () => {
  assert.equal(parseTimezoneOffsetInput('-300'), -300)
  assert.equal(parseTimezoneOffsetInput('480'), 480)
  assert.equal(parseTimezoneOffsetInput('0'), 0)
  assert.equal(parseTimezoneOffsetInput('-'), null)
  assert.equal(parseTimezoneOffsetInput(''), null)
  assert.equal(parseTimezoneOffsetInput('-900'), null)
  assert.equal(parseTimezoneOffsetInput('900'), null)
  assert.equal(parseTimezoneOffsetInput('12.5'), null)
})

test('hasUnmappedSameNameWarning suppresses warning when a renamed previously-migrated account exists', () => {
  const preview = {
    ServerId: 'srv-1',
    ExistingUsers: [
      {
        Id: 'local-migrated',
        Name: 'AliceRenamed',
        IsAdministrator: false,
        IsDisabled: false,
        SourceServerId: 'srv-1',
        SourceUserId: 'src-alice',
      },
      {
        Id: 'local-other',
        Name: 'Alice',
        IsAdministrator: false,
        IsDisabled: false,
        SourceServerId: null,
        SourceUserId: null,
      },
    ],
  }
  // src-alice has a renamed previously-migrated account -> will auto-resume, NOT skip
  assert.equal(
    hasUnmappedSameNameWarning(preview, { Id: 'src-alice', Name: 'Alice' }, true, ''),
    false,
  )
  // src-bob has NO previously-migrated account, collides by name with local-other -> warn!
  assert.equal(
    hasUnmappedSameNameWarning(preview, { Id: 'src-bob', Name: 'alice' }, true, ''),
    true,
  )
})

test('short playback retention keeps controlled default value inside select options', () => {
  const days = getDefaultHistoryDays(30)
  const options = getHistoryDaysOptions(30)
  assert.ok(
    options.some(opt => opt.days === days),
    `default history days (${days}) must exist in select options: ${JSON.stringify(options)}`,
  )
})

test('omits unchanged paths of unselected libraries and omits history fields when disabled', () => {
  const preview = {
    ServerId: 'srv-1',
    PlaybackReportingAvailable: true,
    Libraries: [
      {
        Id: 'lib-music',
        ItemId: 'lib-music',
        Name: 'Music',
        CollectionType: 'music',
        Locations: ['Z:/music'],
        LibraryOptions: {},
        Supported: false,
      },
      {
        Id: 'lib-movies',
        ItemId: 'lib-movies',
        Name: 'Movies',
        CollectionType: 'movies',
        Locations: ['/src/movies'],
        LibraryOptions: {},
        Supported: true,
      },
    ],
  }
  const pathRes = buildSubmittedPathMappings(
    [
      { from: 'Z:/music', to: 'Z:/music' },
      { from: '/src/movies', to: '/mnt/movies' },
    ],
    preview,
    new Set(),
  )
  assert.equal(pathRes.ok, true)
  if (pathRes.ok) {
    assert.deepEqual(pathRes.mappings, [{ From: '/src/movies', To: '/mnt/movies' }])
  }

  const payload = buildMigrationRequestPayload({
    serverUrl: 'http://emby:8096',
    apiKey: 'secret',
    preview,
    libraryIds: [],
    userIds: ['u1'],
    pathMappings: [],
    userMappings: [{ SourceUserId: 'u1', TargetUserId: null }],
    importUserData: true,
    importPlaylists: false,
    replaceExistingPlaylists: true,
    importPlaybackHistory: false,
    playbackHistoryDays: 90,
    sourceTzOffsetMinutes: 480,
  })
  assert.equal(payload.PlaybackHistoryDays, undefined)
  assert.equal(payload.SourceTzOffsetMinutes, undefined)
})

test('classifies library migration jobs, partial-failure badges, and WS progress patches consistently', () => {
  assert.equal(isLibraryMigrationJob({ Scope: 'Users' }), false)
  assert.equal(isLibraryMigrationJob({ Scope: 'UsersAndData' }), false)
  assert.equal(isLibraryMigrationJob({ Scope: 'Libraries' }), true)
  assert.equal(isLibraryMigrationJob({ Scope: 'LibrariesAndUsers' }), true)
  assert.equal(isLibraryMigrationJob({ Scope: 'Full' }), true)

  assert.equal(getMigrationJobBadge({ State: 'Queued', Failed: 0 }).tone, 'neutral')
  assert.equal(getMigrationJobBadge({ State: 'Completed', Failed: 2 }).tone, 'warning')
  assert.equal(getMigrationJobBadge({ State: 'Completed', Failed: 0 }).tone, 'success')
  assert.equal(getMigrationJobBadge({ State: 'Running', Failed: 0 }).tone, 'accent')
  assert.equal(getMigrationJobBadge({ State: 'Failed', Failed: 1 }).tone, 'danger')

  const updated = applyMigrationProgressEvent(
    {
      Id: 'job-1',
      Scope: 'Full',
      SourceUrl: 'http://emby:8096',
      State: 'Running',
      Phase: 'libraries',
      CurrentName: 'Movies',
      CurrentType: 'Library',
      Processed: 0,
      Total: 10,
      Imported: 0,
      Skipped: 0,
      Failed: 0,
      Message: '',
      Error: null,
      CreatedAt: '2026-12-23T00:00:00Z',
    },
    {
      State: 'Completed',
      Phase: 'complete',
      CurrentName: null,
      CurrentType: null,
      Processed: 10,
      Imported: 9,
      Failed: 1,
      SummaryJson: {
        Libraries: { Imported: 1, Linked: 0, Deferred: 0, Skipped: 0, Failed: 0 },
      },
    },
  )
  assert.equal(updated.State, 'Completed')
  assert.equal(updated.CurrentName, null)
  assert.equal(updated.CurrentType, null)
  assert.equal(updated.Imported, 9)
  assert.equal(updated.SummaryJson?.Libraries?.Imported, 1)

  // Subsequent progress patch without SummaryJson must preserve existing SummaryJson
  const afterPartialPatch = applyMigrationProgressEvent(updated, { Message: 'done' })
  assert.equal(afterPartialPatch.SummaryJson?.Libraries?.Imported, 1)
  assert.equal(afterPartialPatch.Message, 'done')
})

test('getSourceLibraryDisplayMeta directs playlists to step 3 instead of showing unsupported', () => {
  const playlists = getSourceLibraryDisplayMeta({
    CollectionType: 'playlists',
    Locations: ['/config/data/playlists'],
    Supported: false,
  })
  assert.ok(playlists.subtitle.includes('步骤 3'))
  assert.ok(!playlists.subtitle.includes('暂不支持'))
  assert.equal(playlists.badge?.label, '见步骤 3')
  assert.equal(playlists.badge?.tone, 'accent')

  const music = getSourceLibraryDisplayMeta({
    CollectionType: 'music',
    Locations: ['/media/music'],
    Supported: false,
  })
  assert.equal(music.badge?.label, '暂不支持')

  const boxsets = getSourceLibraryDisplayMeta({
    CollectionType: 'boxsets',
    Locations: [],
    Supported: true,
  })
  assert.ok(boxsets.subtitle.includes('合集库'))
  assert.equal(boxsets.badge, undefined)
})

test('collectSelectedPathStatus and auto-expand logic collapse when all paths exist and expand on missing paths', () => {
  const libraries = [
    {
      Id: 'lib-movies',
      Locations: ['/CloudNAS/Movies'],
      MissingLocations: [],
      Supported: true,
    },
    {
      Id: 'lib-tv',
      Locations: ['/mnt/emby/TV', '/CloudNAS/Movies'],
      MissingLocations: ['/mnt/emby/TV'],
      Supported: true,
    },
    {
      Id: 'lib-music',
      Locations: ['/old/music'],
      MissingLocations: ['/old/music'],
      Supported: false,
    },
  ]

  const allMatched = collectSelectedPathStatus(libraries, new Set(['lib-movies']))
  assert.equal(allMatched.totalLocations, 1)
  assert.deepEqual(allMatched.missingLocations, [])
  assert.equal(shouldAutoExpandPathMapping(allMatched, []), false)

  const withMissing = collectSelectedPathStatus(libraries, new Set(['lib-movies', 'lib-tv', 'lib-music']))
  assert.equal(withMissing.totalLocations, 2)
  assert.deepEqual(withMissing.missingLocations, ['/mnt/emby/TV'])
  assert.equal(shouldAutoExpandPathMapping(withMissing, []), true)

  const noneSelected = collectSelectedPathStatus(libraries, new Set())
  assert.equal(noneSelected.totalLocations, 0)
  assert.deepEqual(noneSelected.missingLocations, [])
  assert.equal(shouldAutoExpandPathMapping(noneSelected, []), false)
  assert.equal(
    shouldAutoExpandPathMapping(noneSelected, [{ from: '/src', to: '/dst' }]),
    true,
  )

  assert.equal(
    isPathCoveredByMappings('/mnt/emby/TV', [{ from: '/mnt/emby', to: '/CloudNAS' }]),
    true,
  )
  assert.equal(
    isPathCoveredByMappings('/mnt/emby2/TV', [{ from: '/mnt/emby', to: '/CloudNAS' }]),
    false,
  )
  assert.equal(
    isPathCoveredByMappings('/mnt/emby/TV', [{ from: '/mnt/emby', to: '' }]),
    false,
  )
})

test('nextSelectionsAfterSubmit unchecks submitted libraries and users while keeping remaining selections ready', () => {
  const next = nextSelectionsAfterSubmit(
    new Set(['lib-anime', 'lib-movies', 'lib-tv']),
    ['lib-anime'],
    new Set(['u1', 'u2']),
    ['u1'],
  )
  assert.deepEqual(Array.from(next.selectedLibraries), ['lib-movies', 'lib-tv'])
  assert.deepEqual(Array.from(next.selectedUsers), ['u2'])

  const allSubmitted = nextSelectionsAfterSubmit(
    new Set(['lib-anime']),
    ['lib-anime'],
    new Set(),
    [],
  )
  assert.deepEqual(Array.from(allSubmitted.selectedLibraries), [])
  assert.deepEqual(Array.from(allSubmitted.selectedUsers), [])
})

test('recognises Cancelled jobs as finished with a distinct stopped badge', () => {
  assert.equal(isMigrationJobActive({ State: 'Queued' }), true)
  assert.equal(isMigrationJobActive({ State: 'Running' }), true)
  assert.equal(isMigrationJobActive({ State: 'Completed' }), false)
  assert.equal(isMigrationJobActive({ State: 'Failed' }), false)
  assert.equal(isMigrationJobActive({ State: 'Cancelled' }), false)

  assert.equal(isMigrationJobFinished({ State: 'Queued' }), false)
  assert.equal(isMigrationJobFinished({ State: 'Running' }), false)
  assert.equal(isMigrationJobFinished({ State: 'Completed' }), true)
  assert.equal(isMigrationJobFinished({ State: 'Failed' }), true)
  assert.equal(isMigrationJobFinished({ State: 'Cancelled' }), true)

  const badge = getMigrationJobBadge({ State: 'Cancelled', Failed: 0 })
  assert.equal(badge.label, '已停止')
  assert.equal(badge.tone, 'warning')
})
