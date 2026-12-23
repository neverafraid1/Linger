import test from 'node:test'
import assert from 'node:assert/strict'
import { forEachWithConcurrency, mapSettledWithConcurrency } from '../src/concurrency.js'

test('mapSettledWithConcurrency bounds parallelism, preserves order, and isolates failures', async () => {
  let active = 0
  let maxActive = 0
  const inputs = [1, 2, 3, 4, 5, 6]

  const results = await mapSettledWithConcurrency(inputs, 2, async (value) => {
    active += 1
    maxActive = Math.max(maxActive, active)
    await new Promise(resolve => setTimeout(resolve, 10))
    active -= 1
    if (value === 3) throw new Error('boom-3')
    return value * 10
  })

  assert.ok(maxActive <= 2, `expected max concurrency <= 2, got ${maxActive}`)
  assert.equal(results.length, 6)
  assert.deepEqual(results[0], { status: 'fulfilled', value: 10 })
  assert.deepEqual(results[1], { status: 'fulfilled', value: 20 })
  assert.equal(results[2].status, 'rejected')
  assert.deepEqual(results[5], { status: 'fulfilled', value: 60 })
})

test('forEachWithConcurrency handles empty input and rethrows first rejection', async () => {
  await forEachWithConcurrency([], 4, async () => {
    throw new Error('should not run')
  })

  await assert.rejects(
    forEachWithConcurrency([1, 2, 3], 2, async value => {
      if (value === 2) throw new Error('failed-item-2')
    }),
    /failed-item-2/,
  )
})
