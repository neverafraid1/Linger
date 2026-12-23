import test from 'node:test'
import assert from 'node:assert/strict'
import {
  formatBytes,
  formatDateTime,
  formatDuration,
  formatElapsedDuration,
  formatRelativeTime,
  formatRuntime,
  itemImageUrl,
} from '../src/lib/format.js'

function withMockLocalStorage(entries: Record<string, string>, fn: () => void) {
  const prev = (globalThis as { localStorage?: unknown }).localStorage
  const store = new Map(Object.entries(entries))
  ;(globalThis as { localStorage?: unknown }).localStorage = {
    getItem: (key: string) => store.get(key) ?? null,
    setItem: (key: string, value: string) => {
      store.set(key, String(value))
    },
    removeItem: (key: string) => {
      store.delete(key)
    },
    clear: () => {
      store.clear()
    },
  }
  try {
    fn()
  } finally {
    if (prev === undefined) {
      delete (globalThis as { localStorage?: unknown }).localStorage
    } else {
      ;(globalThis as { localStorage?: unknown }).localStorage = prev
    }
  }
}

test('formatBytes formats sub-KiB values in bytes even in binary mode', () => {
  assert.equal(formatBytes(0, { binary: true }), '0 B')
  assert.equal(formatBytes(400, { binary: true }), '400 B')
  assert.equal(formatBytes(1023, { binary: true }), '1023 B')
  assert.equal(formatBytes(1024, { binary: true }), '1 KiB')
  assert.equal(formatBytes(1536 * 1024, { binary: true }), '1.5 MiB')
  assert.equal(formatBytes(2 * 1024 * 1024 * 1024, { binary: true }), '2.00 GiB')
  assert.equal(formatBytes(400), '400 B')
  assert.equal(formatBytes(0, { zeroAsEmpty: true, empty: '无' }), '无')
  assert.equal(formatBytes(-5), '-')
  assert.equal(formatBytes(Number.NaN), '-')
})

test('formatElapsedDuration, formatRelativeTime, and formatDateTime reject invalid date strings cleanly', () => {
  assert.equal(formatElapsedDuration('not-a-date', '2026-01-01T00:00:00Z'), '')
  assert.equal(formatElapsedDuration('2026-01-01T00:00:00Z', 'bad'), '')
  assert.equal(formatElapsedDuration('2026-01-01T00:00:00Z', '2026-01-01T00:01:05Z'), '1m 5s')
  assert.equal(formatElapsedDuration('2026-01-01T00:00:00Z', '2026-01-01T00:00:00.250Z'), '250ms')

  assert.equal(formatRelativeTime('invalid-date', { empty: '从未运行' }), '从未运行')
  assert.equal(formatRelativeTime(undefined, { empty: '从未运行' }), '从未运行')

  assert.equal(formatDateTime('invalid-date', '-'), '-')
  assert.equal(formatDateTime(undefined, '无'), '无')
  assert.equal(formatDateTime(null, { empty: '从未同步', includeSeconds: true }), '从未同步')
  assert.equal(
    formatDateTime('raw-invalid', { empty: '—', includeSeconds: true, rawOnInvalid: true }),
    'raw-invalid',
  )
  assert.ok(
    /:\d{2}:\d{2}$/.test(formatDateTime('2026-01-02T03:04:05Z', { includeSeconds: true })),
  )
})

test('formatRuntime and formatDuration reject negative, zero, and non-finite ticks', () => {
  assert.equal(formatRuntime(0), '')
  assert.equal(formatRuntime(-600_000_000), '')
  assert.equal(formatRuntime(Number.NaN), '')
  assert.equal(formatRuntime(54_000_000_000), '1h 30m')
  assert.equal(formatRuntime(54_000_000_000, 'zh'), '1小时 30分钟')

  assert.equal(formatDuration(0), '')
  assert.equal(formatDuration(-10_000_000), '')
  assert.equal(formatDuration(Number.POSITIVE_INFINITY), '')
  assert.equal(formatDuration(3_661 * 10_000_000), '1:01:01')
  assert.equal(formatDuration(65 * 10_000_000), '1:05')
})

test('itemImageUrl URL-encodes item ID and image type segments safely', () => {
  withMockLocalStorage({ token: 'tok+1/2' }, () => {
    const url = itemImageUrl('item/id?a=1', 'Primary/Custom', { tag: 'v1', maxWidth: 320 })
    assert.equal(
      url,
      '/Items/item%2Fid%3Fa%3D1/Images/Primary%2FCustom?tag=v1&maxWidth=320&api_key=tok%2B1%2F2',
    )
  })
})
