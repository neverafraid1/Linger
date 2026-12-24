import test from 'node:test'
import assert from 'node:assert/strict'
import { formatVersionBadge, type DirectLinkConfigView } from '../src/api.js'
import {
  buildDirectLinkTest,
  buildDirectLinkUpdate,
  directLinkLibraries,
  directLinkTargetHost,
  resolverOriginChanged,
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

test('direct-link updates omit untouched secrets, view fields and the redacted resolver URL', () => {
  assert.deepEqual(buildDirectLinkUpdate(saved, {}), {})
  assert.deepEqual(buildDirectLinkUpdate(saved, { AllowFallback: false }), { AllowFallback: false })
  assert.deepEqual(buildDirectLinkUpdate(saved, {
    ResolverUrl: ` ${saved.ResolverUrl} `,
    AuthToken: '  ',
    CustomHeaders: '\r\n\t',
    EnableForDownload: false,
    MaxCacheTtlSeconds: 0,
  }), { EnableForDownload: false, MaxCacheTtlSeconds: 0 })
})

test('direct-link clear actions are independent and never submit replacement values for cleared fields', () => {
  assert.deepEqual(buildDirectLinkUpdate(saved, { AuthToken: null }), { ClearAuthToken: true })
  assert.deepEqual(buildDirectLinkUpdate(saved, { CustomHeaders: null }), { ClearCustomHeaders: true })
  assert.deepEqual(buildDirectLinkUpdate(saved, { AuthToken: null, CustomHeaders: null }), {
    ClearAuthToken: true, ClearCustomHeaders: true,
  })
  assert.deepEqual(buildDirectLinkUpdate(saved, { AuthToken: ' new ', CustomHeaders: null }), {
    AuthToken: 'new', ClearCustomHeaders: true,
  })
})

test('direct-link secret warnings follow origin changes, ignoring paths and default ports', () => {
  const url = saved.ResolverUrl
  assert.equal(resolverOriginChanged(url), false)
  assert.equal(resolverOriginChanged(url, 'https://RESOLVER.example:443/new?key=new'), false)
  for (const changed of ['http://resolver.example', 'https://other.example', 'https://resolver.example:9443', '']) {
    assert.equal(resolverOriginChanged(url, changed), true)
  }
})

test('direct-link origin changes only send newly supplied credentials and split headers at the first colon', () => {
  const resolverUrl = 'https://other.example:9443/resolve'
  assert.deepEqual(buildDirectLinkUpdate(saved, { ResolverUrl: resolverUrl }), { ResolverUrl: resolverUrl })
  assert.deepEqual(buildDirectLinkUpdate(saved, {
    ResolverUrl: ` ${resolverUrl} `,
    AuthToken: 'replacement',
    CustomHeaders: ' X-Api-Key: new-key \r\n\r\nX-Source : https://example.org:443/a:b ',
  }), {
    ResolverUrl: resolverUrl,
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
  }), { LibraryIds: [largeId, '42'], PathPrefixes: ['/media/movies', '/mnt/tv shows'] })
  assert.deepEqual(buildDirectLinkUpdate(saved, { LibraryIds: [], PathPrefixes: ' \n' }), {
    LibraryIds: [], PathPrefixes: [],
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
