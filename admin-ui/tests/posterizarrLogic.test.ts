import test from 'node:test'
import assert from 'node:assert/strict'
import { draftOf, editDraft, originOf, testPayload, updatePayload } from '../src/pages/posterizarrLogic.js'
import { AVAILABLE_IMAGE_FETCHERS, DEFAULT_IMAGE_FETCHERS } from '../src/types/library.js'

const base = {
  Enabled: true, ServerUrl: 'https://EXAMPLE.com:443/base', HasApiKey: true,
  TimeoutMs: 5000, AutoDispatch: false, EnableWsSync: false, WsStatus: 'disabled' as const, LastError: null,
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
