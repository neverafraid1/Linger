import test from 'node:test'
import assert from 'node:assert/strict'
import { api, ApiError, formatVersionBadge, type DirectLinkConfigView } from '../src/api.js'
import { commitNumericDraft, parseLiveIntegerDraft } from '../src/lib/numericInput.js'
import {
  buildDirectLinkTest,
  buildDirectLinkUpdate,
  createDirectLinkForm,
  DIRECT_LINK_TIMEOUT_MAX_MS,
  DIRECT_LINK_TIMEOUT_MIN_MS,
  directLinkLibraries,
  directLinkTargetHost,
  finishDirectLinkTest,
  refreshDirectLinkConfig,
  resolverNeedsSync,
  resolverOriginChanged,
  syncDirectLinkResolver,
} from '../src/pages/directLinkLogic.js'

const saved: DirectLinkConfigView = {
  Enabled: true,
  ResolverUrl: 'https://resolver.example/resolve',
  HasAuthToken: true,
  HasCustomHeaders: true,
  CustomHeaderNames: ['X-Example'],
  TimeoutMs: 3000,
  DefaultCacheTtlSeconds: 300,
  MaxCacheTtlSeconds: 3600,
  NetworkPolicy: 'wan_only',
  EnableForDownload: true,
  AllowFallback: true,
  LibraryIds: ['42'],
  PathPrefixes: ['/media'],
  CacheEntryCount: 3,
}
const expected = { ExpectedResolverOrigin: 'https://resolver.example' }

test('direct-link timeouts accept 500 and 15000 ms and reject 15001 ms', () => {
  const min = DIRECT_LINK_TIMEOUT_MIN_MS
  const max = DIRECT_LINK_TIMEOUT_MAX_MS
  for (const value of [500, 15000]) {
    assert.equal(parseLiveIntegerDraft(String(value), min, max), value)
    assert.equal(commitNumericDraft(String(value), min, max, saved.TimeoutMs), value)
    assert.equal(buildDirectLinkUpdate(saved, { TimeoutMs: value }).TimeoutMs, value)
  }
  for (const [value, bound] of [[499, 500], [15001, 15000]]) {
    assert.equal(parseLiveIntegerDraft(String(value), min, max), null)
    assert.equal(commitNumericDraft(String(value), min, max, saved.TimeoutMs), bound)
    assert.throws(() => buildDirectLinkUpdate(saved, { TimeoutMs: value }), /超时/)
  }
})

test('direct-link updates omit untouched secrets, view fields and the redacted resolver URL', () => {
  assert.deepEqual(buildDirectLinkUpdate(saved, {}), expected)
  assert.deepEqual(buildDirectLinkUpdate(saved, { AllowFallback: false }), { ...expected, AllowFallback: false })
  assert.deepEqual(buildDirectLinkUpdate(saved, {
    ResolverUrl: ` ${saved.ResolverUrl} `,
    AuthToken: '  ',
    CustomHeaders: '\r\n\t',
    EnableForDownload: false,
    MaxCacheTtlSeconds: 0,
  }), { ...expected, EnableForDownload: false, MaxCacheTtlSeconds: 0 })
})

test('direct-link clear actions are independent and never submit replacement values for cleared fields', () => {
  assert.deepEqual(buildDirectLinkUpdate(saved, { AuthToken: null }), { ...expected, ClearAuthToken: true })
  assert.deepEqual(buildDirectLinkUpdate(saved, { CustomHeaders: null }), { ...expected, ClearCustomHeaders: true })
  assert.deepEqual(buildDirectLinkUpdate(saved, { AuthToken: null, CustomHeaders: null }), {
    ...expected, ClearAuthToken: true, ClearCustomHeaders: true,
  })
  assert.deepEqual(buildDirectLinkUpdate(saved, { AuthToken: ' new ', CustomHeaders: null }), {
    ...expected, AuthToken: 'new', ClearCustomHeaders: true,
  })
})

test('direct-link updates guard the original empty or canonical saved origin even when replacing the URL', () => {
  const draft = { ResolverUrl: 'https://next.example/resolve', AuthToken: 'replacement' }
  for (const [ResolverUrl, ExpectedResolverOrigin] of [
    ['', ''],
    ['https://RESOLVER.example:443/a', 'https://resolver.example'],
    ['http://[::1]:9090/r', 'http://[::1]:9090'],
  ]) {
    assert.deepEqual(buildDirectLinkUpdate({ ...saved, ResolverUrl }, draft), {
      ...draft, ExpectedResolverOrigin,
    })
  }
})

test('a stale credential-only save exposes HTTP 409 and refresh preserves the draft for reconciliation', async () => {
  const originalFetch = globalThis.fetch
  const storage = Object.getOwnPropertyDescriptor(globalThis, 'localStorage')
  const latest = { ...saved, ResolverUrl: 'https://other.example/new' }
  const draft = { AuthToken: 'replacement' }
  try {
    Object.defineProperty(globalThis, 'localStorage', {
      configurable: true, value: { getItem: () => 'test' },
    })
    globalThis.fetch = async (_, init) => {
      if (init?.method === 'GET') return new Response(JSON.stringify(latest))
      assert.deepEqual(JSON.parse(String(init?.body)), { ...expected, ...draft })
      return new Response(JSON.stringify({ error_code: 'Conflict', message: 'changed' }), { status: 409 })
    }
    await assert.rejects(api.updateDirectLinkConfig(buildDirectLinkUpdate(saved, draft)),
      reason => reason instanceof ApiError && reason.status === 409 && reason.message === 'changed')
    const form = refreshDirectLinkConfig({ ...createDirectLinkForm(saved), draft }, await api.getDirectLinkConfig())
    assert.deepEqual(form.draft, draft)
    assert.equal(form.saved.ResolverUrl, latest.ResolverUrl)
    assert.ok(resolverNeedsSync(form.saved, form.draft, form.baseResolverUrl))
    assert.throws(() => buildDirectLinkUpdate(form.saved, form.draft, form.baseResolverUrl), /同步最新地址/)
    const synced = syncDirectLinkResolver(form)
    assert.deepEqual(buildDirectLinkUpdate(synced.saved, synced.draft, synced.baseResolverUrl), {
      ExpectedResolverOrigin: 'https://other.example', ...draft,
    })
  } finally {
    globalThis.fetch = originalFetch
    if (storage) Object.defineProperty(globalThis, 'localStorage', storage)
    else Reflect.deleteProperty(globalThis, 'localStorage')
  }
})

test('direct-link secret warnings follow origin changes, ignoring paths and default ports', () => {
  const url = saved.ResolverUrl
  assert.equal(resolverOriginChanged(url), false)
  assert.equal(resolverOriginChanged(url, 'https://RESOLVER.example:443/new?key=new'), false)
  for (const changed of ['http://resolver.example', 'https://other.example', 'https://resolver.example:9443', '']) {
    assert.equal(resolverOriginChanged(url, changed), true)
  }
})

test('direct-link origin drift preserves edits and blocks credentials until sync', () => {
  const draft = { AuthToken: 'replacement', CustomHeaders: 'X-Source: media', AllowFallback: false }
  const latest = { ...saved, ResolverUrl: 'https://other.example/resolve', CacheEntryCount: 0 }
  const form = refreshDirectLinkConfig({ ...createDirectLinkForm(saved), draft }, latest)
  assert.deepEqual(form.saved, latest)
  assert.deepEqual(form.draft, draft)
  assert.equal(form.baseResolverUrl, saved.ResolverUrl)
  const again = refreshDirectLinkConfig(form, { ...latest, CacheEntryCount: 2 })
  assert.ok(resolverNeedsSync(again.saved, again.draft, again.baseResolverUrl))
  for (const patch of [{ AuthToken: 'new' }, { CustomHeaders: 'X-Key: new' }, draft]) {
    assert.throws(() => buildDirectLinkUpdate(again.saved, patch, again.baseResolverUrl), /同步最新地址/)
  }
  const synced = syncDirectLinkResolver(again)
  assert.equal(resolverNeedsSync(synced.saved, synced.draft, synced.baseResolverUrl), false)
  assert.deepEqual(buildDirectLinkUpdate(synced.saved, synced.draft, synced.baseResolverUrl), {
    ExpectedResolverOrigin: 'https://other.example',
    AuthToken: 'replacement', CustomHeaders: { 'X-Source': 'media' }, AllowFallback: false,
  })
})

test('direct-link refresh respects clean forms, same-origin changes and explicit destinations', () => {
  const latest = { ...saved, ResolverUrl: 'https://other.example/resolve' }
  const clean = refreshDirectLinkConfig(createDirectLinkForm(saved), latest)
  assert.equal(clean.baseResolverUrl, latest.ResolverUrl)
  const form = { ...createDirectLinkForm(saved), draft: { AllowFallback: false } }
  const same = refreshDirectLinkConfig(form, { ...saved, ResolverUrl: 'https://resolver.example:443/new' })
  assert.equal(resolverNeedsSync(same.saved, same.draft, same.baseResolverUrl), false)
  const drift = refreshDirectLinkConfig(form, latest)
  assert.ok(resolverNeedsSync(drift.saved, { ResolverUrl: ` ${saved.ResolverUrl} ` }, drift.baseResolverUrl))
  const explicit = { ...form.draft, ResolverUrl: 'https://chosen.example/resolve', AuthToken: 'new' }
  assert.deepEqual(buildDirectLinkUpdate(drift.saved, explicit, drift.baseResolverUrl), {
    ExpectedResolverOrigin: 'https://other.example', ...explicit,
  })
})

test('direct-link origin changes only send newly supplied credentials and split headers at the first colon', () => {
  const resolverUrl = 'https://other.example:9443/resolve'
  assert.deepEqual(buildDirectLinkUpdate(saved, { ResolverUrl: resolverUrl }), {
    ...expected, ResolverUrl: resolverUrl,
  })
  assert.deepEqual(buildDirectLinkUpdate(saved, {
    ResolverUrl: ` ${resolverUrl} `,
    AuthToken: 'replacement',
    CustomHeaders: ' X-Api-Key: new-key \r\n\r\nX-Source : https://example.org:443/a:b ',
  }), {
    ...expected, ResolverUrl: resolverUrl,
    AuthToken: 'replacement',
    CustomHeaders: { 'X-Api-Key': 'new-key', 'X-Source': 'https://example.org:443/a:b' },
  })
})

test('direct-link invalid or duplicate header errors identify the line without echoing values', () => {
  for (const line of ['missing-colon', ': private', 'Invalid Name: private', 'x-key: private']) {
    assert.throws(
      () => buildDirectLinkUpdate(saved, { CustomHeaders: `X-Key: first\n\n${line}` }),
      error => error instanceof Error && error.message.includes('第 3 行') && !error.message.includes(line),
    )
  }
})

test('direct-link scope preserves decimal string IDs, trims each path and can reset both filters', () => {
  const largeId = '9007199254740993'
  const names = directLinkLibraries([
    { Id: 'guid', ItemId: largeId, Name: '电影' },
    { Id: '42', Name: '剧集' },
    { Id: 'not-a-decimal-id', Name: '其他' },
  ])
  assert.deepEqual([...names], [[largeId, '电影'], ['42', '剧集']])
  assert.deepEqual(buildDirectLinkUpdate(saved, {
    LibraryIds: [...names.keys()], PathPrefixes: '  /media/movies  \r\n\n /mnt/tv shows \n',
  }), { ...expected, LibraryIds: [largeId, '42'], PathPrefixes: ['/media/movies', '/mnt/tv shows'] })
  assert.deepEqual(buildDirectLinkUpdate(saved, { LibraryIds: [], PathPrefixes: ' \n' }), {
    ...expected, LibraryIds: [], PathPrefixes: [],
  })
})

test('direct-link tests send exactly one source with the requested operation', () => {
  assert.deepEqual(buildDirectLinkTest(' 9007199254740993 ', 'stream'), {
    ItemId: '9007199254740993', RequestType: 'stream',
  })
  assert.deepEqual(buildDirectLinkTest(' /media/42.mkv ', 'download'), {
    Path: '/media/42.mkv', RequestType: 'download',
  })
  assert.throws(() => buildDirectLinkTest(' ', 'stream'), /条目 ID 或路径/)
})

const pending = { pending: true }
const testing = { ...createDirectLinkForm(saved), test: pending }
const completed = { result: { Ok: true, Outcome: 'redirected', LatencyMs: 12 } }
const cleared = { ...saved, CacheEntryCount: 0 }

test('log refresh updates cache counts while preserving credentials and pending or completed tests', () => {
  const draft = { AuthToken: 'unsaved', CustomHeaders: 'X-Source: pending' }
  for (const run of [pending, completed]) {
    const form = refreshDirectLinkConfig({ ...testing, draft, test: run }, { ...saved, CacheEntryCount: 9 })
    assert.equal(form.saved.CacheEntryCount, 9)
    assert.equal(form.draft, draft)
    assert.equal(form.test, run)
    assert.equal(form.baseResolverUrl, saved.ResolverUrl)
  }
})

test('direct-link cache clear finishing first preserves the pending resolver test', () => {
  const refreshed = refreshDirectLinkConfig(testing, cleared)
  assert.equal(refreshed.test, pending)
  const finished = finishDirectLinkTest(refreshed, pending, completed)
  assert.deepEqual(finished.test, completed)
  assert.equal(finished.saved.CacheEntryCount, 0)
})

test('direct-link resolver test finishing first keeps its result after cache clear', () => {
  const finished = finishDirectLinkTest(testing, pending, completed)
  const refreshed = refreshDirectLinkConfig(finished, cleared)
  assert.deepEqual(refreshed.test, completed)
  assert.equal(refreshed.saved.CacheEntryCount, 0)
})

test('direct-link config changes invalidate completed and in-flight resolver tests', () => {
  const changed = { ...saved, TimeoutMs: 500 }
  const finished = finishDirectLinkTest(testing, pending, completed)
  assert.equal(refreshDirectLinkConfig(finished, changed).test, undefined)
  const refreshed = refreshDirectLinkConfig(testing, changed)
  assert.equal(finishDirectLinkTest(refreshed, pending, completed).test, undefined)
  const replacement = { ...refreshed, test: { pending: true } }
  assert.equal(finishDirectLinkTest(replacement, pending, completed), replacement)
  // A credential-only save can return exactly the same redacted view.
  assert.equal(finishDirectLinkTest(createDirectLinkForm(saved), pending, completed).test, undefined)
})

test('direct-link targets expose only the host and optional port', () => {
  assert.equal(directLinkTargetHost('https://cdn.example:8443/file?signature=private#part'), 'cdn.example:8443')
  assert.equal(directLinkTargetHost('cdn.example'), 'cdn.example')
  assert.equal(directLinkTargetHost(), '—')
})

test('version badge adds exactly one lowercase v and leaves empty versions blank', () => {
  for (const version of ['v0.0.5', 'V0.0.5', '0.0.5', ' vV0.0.5 ']) {
    assert.equal(formatVersionBadge(version), 'v0.0.5')
  }
  assert.equal(formatVersionBadge('0.1.0'), 'v0.1.0')
  assert.equal(formatVersionBadge(''), '')
  assert.equal(formatVersionBadge('  '), '')
})
