import test from 'node:test'
import assert from 'node:assert/strict'
import { collectAllPages, pageAfterRemoval } from '../src/lib/pagination.js'

test('collectAllPages advances by actual page lengths and stops on an empty page', async () => {
  const offsets: number[] = []
  const pages = [[1, 2], [3], []]
  const rows = await collectAllPages(async (offset, limit) => {
    offsets.push(offset)
    assert.equal(limit, 10)
    return { Items: pages.shift()!, TotalRecordCount: 5 }
  }, 10)
  assert.deepEqual(rows, [1, 2, 3])
  assert.deepEqual(offsets, [0, 2, 3])
})

test('collectAllPages avoids a second request after an empty or complete first page', async () => {
  for (const items of [[], [1]]) {
    const rows = await collectAllPages(async offset => {
      assert.equal(offset, 0)
      return { Items: items, TotalRecordCount: 1 }
    }, 1)
    assert.deepEqual(rows, items)
  }
})

test('pageAfterRemoval goes back only when removing the final member of a later page', () => {
  assert.equal(pageAfterRemoval(0, 1), 0)
  assert.equal(pageAfterRemoval(3, 1), 2)
  assert.equal(pageAfterRemoval(3, 2), 3)
})
