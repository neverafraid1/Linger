import test from 'node:test'
import assert from 'node:assert/strict'
import {
  clearViewCache,
  deleteCachedView,
  getCachedView,
  invalidateCoverTargetCaches,
  invalidateDashboardCache,
  invalidateLibraryRelatedCaches,
  invalidateMigrationCaches,
  invalidateUserMediaStateCaches,
  invalidateViewCache,
  setCachedView,
} from '../src/lib/viewCache.js'

test('viewCache stores, invalidates by prefix, deletes, and clears entries', () => {
  clearViewCache()
  setCachedView('page:collections', { total: 3 })
  setCachedView('page:media:lib-1', { items: ['a'] })
  setCachedView('page:media:lib-2', { items: ['b'] })
  setCachedView('page:tasks', ['t1'])

  assert.deepEqual(getCachedView('page:collections'), { total: 3 })
  invalidateViewCache(['page:media:'])
  assert.equal(getCachedView('page:media:lib-1'), undefined)
  assert.equal(getCachedView('page:media:lib-2'), undefined)
  assert.deepEqual(getCachedView('page:collections'), { total: 3 })
  assert.deepEqual(getCachedView('page:tasks'), ['t1'])

  deleteCachedView('page:tasks')
  assert.equal(getCachedView('page:tasks'), undefined)

  clearViewCache()
  assert.equal(getCachedView('page:collections'), undefined)
})

test('domain invalidation helpers evict all cross-page dependent caches', () => {
  clearViewCache()
  setCachedView('page:dashboard', { name: 'Old' })
  setCachedView('page:settings', { name: 'Old' })
  invalidateDashboardCache()
  assert.equal(getCachedView('page:dashboard'), undefined)
  assert.deepEqual(getCachedView('page:settings'), { name: 'Old' })

  setCachedView('page:home', { resume: [] })
  setCachedView('page:media:root', { libraries: [] })
  setCachedView('page:media:snapshots', new Map())
  setCachedView('page:collections', { total: 1 })
  invalidateUserMediaStateCaches()
  assert.equal(getCachedView('page:home'), undefined)
  assert.equal(getCachedView('page:media:root'), undefined)
  assert.equal(getCachedView('page:media:snapshots'), undefined)
  assert.deepEqual(getCachedView('page:collections'), { total: 1 })

  setCachedView('page:libraries', ['lib1'])
  setCachedView('page:home', { resume: [] })
  setCachedView('page:media:root', { libraries: [] })
  invalidateCoverTargetCaches()
  assert.equal(getCachedView('page:collections'), undefined)
  assert.equal(getCachedView('page:libraries'), undefined)
  assert.equal(getCachedView('page:home'), undefined)
  assert.equal(getCachedView('page:media:root'), undefined)

  setCachedView('page:collections', { total: 2 })
  setCachedView('page:enhancements', {})
  setCachedView('page:metadata:default', {})
  setCachedView('page:dashboard', {})
  invalidateLibraryRelatedCaches()
  assert.equal(getCachedView('page:collections'), undefined)
  assert.equal(getCachedView('page:enhancements'), undefined)
  assert.equal(getCachedView('page:metadata:default'), undefined)
  assert.equal(getCachedView('page:dashboard'), undefined)

  for (const key of [
    'page:libraries',
    'page:external-lists',
    'page:collections',
    'page:playlists',
    'page:users',
    'page:home',
    'page:media:root',
    'page:dashboard',
    'page:metadata:default',
    'page:enhancements',
    'page:tasks',
  ]) {
    setCachedView(key, true)
  }
  invalidateMigrationCaches()
  assert.equal(getCachedView('page:libraries'), undefined)
  assert.equal(getCachedView('page:collections'), undefined)
  assert.equal(getCachedView('page:playlists'), undefined)
  assert.equal(getCachedView('page:users'), undefined)
  assert.equal(getCachedView('page:home'), undefined)
  assert.equal(getCachedView('page:media:root'), undefined)
  assert.equal(getCachedView('page:dashboard'), undefined)
  assert.equal(getCachedView('page:tasks'), true)
})
