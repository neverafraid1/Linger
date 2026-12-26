import test from 'node:test'
import assert from 'node:assert/strict'
import { api, type PlaybackStatsSettings } from '../src/api.js'
import {
  aggregatePlaybackMethods,
  expiredCleanupCutoff,
  playbackSettingsDraft,
  playbackSettingsState,
} from '../src/pages/playbackStatsLogic.js'

const persisted: PlaybackStatsSettings = {
  Enabled: true,
  RetentionDays: 7,
  IgnoreShortPlays: true,
  MinDurationSecs: 30,
  IgnoredUserIds: ['a', 'b'],
  AvailableUsers: [{ Id: 'a', Name: 'Alice' }],
}

test('changing retention from 7 to 365 days blocks expired cleanup until saved or reverted', () => {
  const draft = playbackSettingsDraft(persisted)
  draft.RetentionDays = 365
  const pending = playbackSettingsState(persisted, draft, null)
  assert.equal(pending.hasUnsavedSettings, true)
  assert.equal(pending.canCleanExpired, false)
  assert.equal(persisted.RetentionDays, 7)

  const saved = { ...persisted, RetentionDays: 365 }
  assert.equal(playbackSettingsState(saved, draft, null).canCleanExpired, true)
  draft.RetentionDays = 7
  assert.equal(playbackSettingsState(persisted, draft, null).canCleanExpired, true)
})

test('all editable settings affect cleanup eligibility and ignored user order is immaterial', () => {
  const draft = playbackSettingsDraft(persisted)
  assert.equal('AvailableUsers' in draft, false)
  draft.IgnoredUserIds.reverse()
  assert.deepEqual(persisted.IgnoredUserIds, ['a', 'b'])
  assert.equal(playbackSettingsState(persisted, draft, null).hasUnsavedSettings, false)
  for (const change of [
    { Enabled: false },
    { IgnoreShortPlays: false },
    { MinDurationSecs: 45 },
    { IgnoredUserIds: ['a', 'c'] },
    { IgnoredUserIds: ['a'] },
  ]) {
    const state = playbackSettingsState(persisted, { ...draft, ...change }, null)
    assert.equal(state.hasUnsavedSettings, true)
    assert.equal(state.canCleanExpired, false)
  }
})

test('no expired cleanup is possible during refresh, save, or either cleanup operation', () => {
  const draft = playbackSettingsDraft(persisted)
  assert.equal(playbackSettingsState(null, null, null).canCleanExpired, false)
  for (const operation of ['loading', 'saving', 'expired', 'unknown_users'] as const) {
    assert.equal(playbackSettingsState(persisted, draft, operation).canCleanExpired, false)
  }
})

test('the cutoff subtracts persisted retention in whole UTC days, preserving the time of day', () => {
  const now = Date.parse('2024-03-08T01:30:45+08:00')
  const draft = playbackSettingsDraft(persisted)
  draft.RetentionDays = 365
  assert.equal(expiredCleanupCutoff(persisted, now), '2024-02-29 17:30:45')
  assert.equal(expiredCleanupCutoff({ ...persisted, ...draft }, now), '2023-03-08 17:30:45')
})

test('permanent retention has no cutoff and disables expired cleanup', () => {
  const permanent = { ...persisted, RetentionDays: 0 }
  assert.equal(expiredCleanupCutoff(permanent, Date.now()), null)
  assert.equal(playbackSettingsState(permanent, playbackSettingsDraft(permanent), null).canCleanExpired, false)
})

test('refresh and save own mutually exclusive settings indicators', () => {
  const draft = { ...playbackSettingsDraft(persisted), RetentionDays: 30 }
  const states = (['loading', 'saving', null] as const).map(operation => {
    const state = playbackSettingsState(persisted, draft, operation)
    return [state.settingsLoading, state.savingSettings, state.settingsBusy]
  })
  assert.deepEqual(states, [[true, false, true], [false, true, true], [false, false, false]])
})

test('aggregatePlaybackMethods merges multiple Transcode* methods under a single unique label sorted descending', () => {
  const aggregated = aggregatePlaybackMethods([
    { Label: 'DirectPlay', Count: 10 },
    { Label: 'TranscodeVideo', Count: 8 },
    { Label: 'DirectStream', Count: 4 },
    { Label: 'TranscodeAudio', Count: 5 },
    { Label: 'TranscodeRemux', Count: 2 },
  ])
  assert.deepEqual(aggregated, [
    { Label: '转码播放', Count: 15 },
    { Label: '直接播放', Count: 10 },
    { Label: '直接串流', Count: 4 },
  ])
})

test('playback queries keep zero values, omit empty filters and use generated field names', async () => {
  const storage = Object.getOwnPropertyDescriptor(globalThis, 'localStorage')
  const originalFetch = globalThis.fetch
  const urls: string[] = []
  try {
    Object.defineProperty(globalThis, 'localStorage', {
      configurable: true,
      value: { getItem: () => 'test' },
    })
    globalThis.fetch = async url => {
      urls.push(String(url))
      return new Response('{}')
    }
    await api.getPlaybackStatsSummary({ Days: 7, UserId: '', TzOffsetMinutes: 0 })
    await api.getPlaybackStatsHistory({ Search: 'a b', StartIndex: 0, Limit: null, Device: undefined })
    assert.deepEqual(urls, [
      '/Linlang/PlaybackStats/Summary?Days=7&TzOffsetMinutes=0',
      '/Linlang/PlaybackStats/History?Search=a+b&StartIndex=0',
    ])
  } finally {
    globalThis.fetch = originalFetch
    if (storage) Object.defineProperty(globalThis, 'localStorage', storage)
    else Reflect.deleteProperty(globalThis, 'localStorage')
  }
})
