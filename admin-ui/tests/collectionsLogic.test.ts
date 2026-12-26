import test from 'node:test'
import assert from 'node:assert/strict'
import { api, type BaseItem } from '../src/api.js'
import {
  classifyAdminCollections,
  getCollectionActionPermissions,
  getTmdbCollectionId,
} from '../src/pages/collectionsLogic.js'

function makeCollection(overrides: Partial<BaseItem> = {}): BaseItem {
  return {
    Id: '100',
    Name: 'The Matrix Collection',
    Type: 'BoxSet',
    CanDelete: true,
    LinlangIsPrivateCollection: false,
    ProviderIds: { Tmdb: '2344' },
    ...overrides,
  }
}

test('getTmdbCollectionId extracts case-insensitive trimmed TMDB collection IDs', () => {
  assert.equal(getTmdbCollectionId(makeCollection({ ProviderIds: { Tmdb: ' 2344 ' } })), '2344')
  assert.equal(getTmdbCollectionId(makeCollection({ ProviderIds: { tmdb: '86311' } })), '86311')
  assert.equal(getTmdbCollectionId(makeCollection({ ProviderIds: { Tmdb: '   ' } })), null)
  assert.equal(getTmdbCollectionId(makeCollection({ ProviderIds: undefined })), null)
})

test('manual creation sends selected media in order and requests ownership on refresh', async () => {
  const originalFetch = globalThis.fetch
  const storage = Object.getOwnPropertyDescriptor(globalThis, 'localStorage')
  const calls: URL[] = []
  try {
    Object.defineProperty(globalThis, 'localStorage', {
      configurable: true,
      value: { getItem: (key: string) => key === 'userId' ? 'viewer' : 'test' },
    })
    globalThis.fetch = async (path, init) => {
      const url = new URL(String(path), 'http://localhost')
      calls.push(url)
      if (url.pathname === '/Collections') {
        assert.equal(init?.method, 'POST')
        return new Response(JSON.stringify({ Id: '100' }))
      }
      assert.equal(init?.method, 'GET')
      return new Response(JSON.stringify({ Items: [], TotalRecordCount: 0 }))
    }

    await api.createCollection('科幻 & 奇幻', ['42', '11'])
    await api.getCollections()
    assert.deepEqual(calls.map(url => url.pathname), ['/Collections', '/Items'])
    assert.equal(calls[0].searchParams.get('Name'), '科幻 & 奇幻')
    assert.equal(calls[0].searchParams.get('Ids'), '42,11')
    assert.equal(calls[1].searchParams.get('UserId'), 'viewer')
    assert.ok(calls[1].searchParams.get('Fields')?.split(',').includes('LinlangIsPrivateCollection'))
  } finally {
    globalThis.fetch = originalFetch
    if (storage) Object.defineProperty(globalThis, 'localStorage', storage)
    else Reflect.deleteProperty(globalThis, 'localStorage')
  }
})

test('curationLookupFailed blocks adopt, delete, edit metadata, and item mutations even for TMDB collections', () => {
  const tmdbBoxSet = makeCollection({
    Id: '101',
    CanDelete: true,
    ProviderIds: { Tmdb: '2344' },
  })
  const staticBoxSet = makeCollection({
    Id: '102',
    CanDelete: true,
    ProviderIds: {},
  })

  assert.deepEqual(
    getCollectionActionPermissions({
      collection: tmdbBoxSet,
      isAdmin: true,
      curationLookupLoaded: true,
      curationLookupFailed: true,
    }),
    {
      canAdopt: false,
      canDelete: false,
      canEditMetadata: false,
      canManageItems: false,
    },
  )

  assert.deepEqual(
    getCollectionActionPermissions({
      collection: staticBoxSet,
      isAdmin: true,
      curationLookupLoaded: true,
      curationLookupFailed: true,
      isUnadoptedSection: true,
    }),
    {
      canAdopt: false,
      canDelete: false,
      canEditMetadata: false,
      canManageItems: false,
    },
  )
})

test('admin permissions remain disabled until curation lookup has loaded, then enable when lookup succeeds', () => {
  const tmdbBoxSet = makeCollection({
    Id: '201',
    CanDelete: true,
    ProviderIds: { Tmdb: '10' },
  })
  const unadoptedStatic = makeCollection({
    Id: '202',
    CanDelete: false,
    ProviderIds: {},
  })

  assert.deepEqual(
    getCollectionActionPermissions({
      collection: tmdbBoxSet,
      isAdmin: true,
      curationLookupLoaded: false,
      curationLookupFailed: false,
    }),
    {
      canAdopt: false,
      canDelete: false,
      canEditMetadata: false,
      canManageItems: false,
    },
  )

  assert.deepEqual(
    getCollectionActionPermissions({
      collection: tmdbBoxSet,
      isAdmin: true,
      curationLookupLoaded: true,
      curationLookupFailed: false,
    }),
    {
      canAdopt: false,
      canDelete: true,
      canEditMetadata: true,
      canManageItems: true,
    },
  )

  assert.deepEqual(
    getCollectionActionPermissions({
      collection: unadoptedStatic,
      isAdmin: true,
      curationLookupLoaded: true,
      curationLookupFailed: false,
      isUnadoptedSection: true,
    }),
    {
      canAdopt: true,
      canDelete: true,
      canEditMetadata: true,
      canManageItems: false,
    },
  )
})

test('admin private and unknown-scope collections stay manageable outside the adoption section', () => {
  const own = makeCollection({ Id: '401', LinlangIsPrivateCollection: true, ProviderIds: {} })
  const legacy = makeCollection({ Id: '402', LinlangIsPrivateCollection: undefined, ProviderIds: {} })
  const shared = makeCollection({ Id: '403', ProviderIds: {} })
  const split = classifyAdminCollections([own, legacy, shared], new Set(), false)
  assert.deepEqual(split.autoCollections, [own, legacy])
  assert.deepEqual(split.unadoptedCollections, [shared])

  for (const collection of [own, legacy]) {
    for (const isUnadoptedSection of [false, true]) {
      assert.deepEqual(getCollectionActionPermissions({
        collection,
        isAdmin: true,
        curationLookupLoaded: true,
        curationLookupFailed: false,
        isUnadoptedSection,
      }), { canAdopt: false, canDelete: true, canEditMetadata: true, canManageItems: true })
    }
  }
})

test('non-admin users can delete and manage items only on their own deletable private collections', () => {
  const privateBoxSet = makeCollection({ Id: '301', CanDelete: true, LinlangIsPrivateCollection: true, ProviderIds: {} })
  const sharedBoxSet = makeCollection({ Id: '302', CanDelete: false, ProviderIds: { Tmdb: '10' } })

  assert.deepEqual(
    getCollectionActionPermissions({
      collection: privateBoxSet,
      isAdmin: false,
      curationLookupLoaded: false,
      curationLookupFailed: false,
    }),
    {
      canAdopt: false,
      canDelete: true,
      canEditMetadata: false,
      canManageItems: true,
    },
  )

  assert.deepEqual(
    getCollectionActionPermissions({
      collection: sharedBoxSet,
      isAdmin: false,
      curationLookupLoaded: false,
      curationLookupFailed: false,
    }),
    {
      canAdopt: false,
      canDelete: false,
      canEditMetadata: false,
      canManageItems: false,
    },
  )
})

test('classifyAdminCollections suppresses unadopted bucket on lookup failure and filters cached managed IDs', () => {
  const managed = makeCollection({ Id: '10', Name: 'Managed Rule', ProviderIds: {} })
  const tmdb = makeCollection({ Id: '20', Name: 'TMDB Trilogy', ProviderIds: { Tmdb: '999' } })
  const staticCol = makeCollection({ Id: '30', Name: 'Static BoxSet', ProviderIds: {} })
  const all = [managed, tmdb, staticCol]

  const normal = classifyAdminCollections(all, new Set(['10']), false)
  assert.deepEqual(
    normal.autoCollections.map(item => item.Id),
    ['20'],
  )
  assert.deepEqual(
    normal.unadoptedCollections.map(item => item.Id),
    ['30'],
  )

  const failedWithCache = classifyAdminCollections(all, new Set(['10']), true)
  assert.deepEqual(
    failedWithCache.autoCollections.map(item => item.Id),
    ['20', '30'],
  )
  assert.deepEqual(failedWithCache.unadoptedCollections, [])

  const failedWithoutCache = classifyAdminCollections(all, null, true)
  assert.deepEqual(
    failedWithoutCache.autoCollections.map(item => item.Id),
    ['10', '20', '30'],
  )
  assert.deepEqual(failedWithoutCache.unadoptedCollections, [])
})
