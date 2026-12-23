import test from 'node:test'
import assert from 'node:assert/strict'
import {
  clearViewCache,
  deleteCachedView,
  getCachedView,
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
