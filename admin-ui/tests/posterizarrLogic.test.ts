import test from 'node:test'
import assert from 'node:assert/strict'
import { draftOf, editDraft, isConfigStale, originOf, testPayload, updatePayload } from '../src/pages/posterizarrLogic.js'
import { AVAILABLE_IMAGE_FETCHERS, DEFAULT_IMAGE_FETCHERS } from '../src/types/library.js'

const base = {
  Enabled: true, ServerUrl: 'https://EXAMPLE.com:443/base', HasApiKey: true,
  TimeoutMs: 5000, AutoDispatch: false, DispatchEpisodes: false, EnableWsSync: false,
  WsStatus: 'disabled' as const, LastError: null,
}

test('draft key is scoped and saves use the original origin', () => {
  const draft = { ...draftOf(base), ApiKey: 'draft' }
  const same = editDraft(draft, { ServerUrl: 'https://example.com/other' })
  assert.equal(testPayload(base, same).ApiKey, 'draft')
  const other = editDraft(same, { ServerUrl: 'https://example.com:8443' })
  assert.equal(other.ApiKey, '')
  assert.equal(updatePayload(base, other).ExpectedServerOrigin, 'https://example.com')
  assert.equal(testPayload(base, other).ClearApiKey, true)
  assert.equal(testPayload(base, { ...other, ApiKey: 'new' }).ClearApiKey, false)
  assert.equal(testPayload(base, editDraft(draft, { ClearApiKey: true })).ApiKey, undefined)
  for (const raw of ['ftp://host', 'http://user@host', 'https://host?a', 'https://host\n']) {
    assert.equal(originOf(raw), null)
  }
})

test('DispatchEpisodes defaults false and is sent only on config update', () => {
  const draft = draftOf(base)
  assert.equal(draft.DispatchEpisodes, false)
  assert.equal(updatePayload(base, draft).DispatchEpisodes, false)

  const toggled = editDraft(draft, { AutoDispatch: true, DispatchEpisodes: true })
  assert.equal(updatePayload(base, toggled).AutoDispatch, true)
  assert.equal(updatePayload(base, toggled).DispatchEpisodes, true)
  assert.equal('DispatchEpisodes' in testPayload(base, toggled), false)
})

test('Posterizarr and Bangumi are available but unchecked by default', () => {
  for (const [lib, types] of Object.entries(DEFAULT_IMAGE_FETCHERS)) {
    for (const [kind, defaults] of Object.entries(types)) {
      assert.equal(defaults.includes('Posterizarr'), false)
      assert.equal(defaults.includes('Bangumi'), false)
      const expected = kind === 'Episode'
        ? [...defaults, 'Posterizarr']
        : [...defaults, 'Bangumi', 'Posterizarr']
      assert.deepEqual(AVAILABLE_IMAGE_FETCHERS[lib][kind], expected)
    }
  }
})

test('isConfigStale detects concurrent changes across all persisted config fields and ignores runtime status', () => {
  assert.equal(isConfigStale(base, { ...base, WsStatus: 'connected', LastError: 'transient' }), false)
  assert.equal(isConfigStale(base, { ...base, ServerUrl: 'https://EXAMPLE.com:443/other' }), true)
  assert.equal(isConfigStale(base, { ...base, TimeoutMs: 10_000 }), true)
  assert.equal(isConfigStale(base, { ...base, AutoDispatch: true }), true)
  assert.equal(isConfigStale(base, { ...base, DispatchEpisodes: true }), true)
  assert.equal(isConfigStale(base, { ...base, EnableWsSync: true }), true)
  assert.equal(isConfigStale(base, { ...base, Enabled: false }), true)
  assert.equal(isConfigStale(base, { ...base, HasApiKey: false }), true)
})
