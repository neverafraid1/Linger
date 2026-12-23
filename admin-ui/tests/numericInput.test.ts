import test from 'node:test'
import assert from 'node:assert/strict'
import { commitNumericDraft, parseLiveIntegerDraft } from '../src/lib/numericInput.js'

test('parseLiveIntegerDraft allows empty or partial edits without snapping back and commits in-range integers', () => {
  // Backspace to empty must return null so input stays empty while typing
  assert.equal(parseLiveIntegerDraft('', 1, 256), null)
  assert.equal(parseLiveIntegerDraft('   ', 1, 256), null)
  // Out-of-range intermediate digit while typing toward a larger number (e.g. typing "5" on the way to "50")
  assert.equal(parseLiveIntegerDraft('5', 10, 100), null)
  assert.equal(parseLiveIntegerDraft('50', 10, 100), 50)
  // Reject non-integer input
  assert.equal(parseLiveIntegerDraft('12.5', 1, 100), null)
  assert.equal(parseLiveIntegerDraft('abc', 1, 100), null)
  // Negative range support
  assert.equal(parseLiveIntegerDraft('-', -720, 840), null)
  assert.equal(parseLiveIntegerDraft('-300', -720, 840), -300)
})

test('commitNumericDraft clamps out-of-range values and restores clamped fallback on empty/invalid blur', () => {
  assert.equal(commitNumericDraft('', 1, 256, 32), 32)
  assert.equal(commitNumericDraft('abc', 1, 256, 32), 32)
  assert.equal(commitNumericDraft('0', 1, 256, 32), 1)
  assert.equal(commitNumericDraft('999', 1, 256, 32), 256)
  assert.equal(commitNumericDraft('64', 1, 256, 32), 64)
  assert.equal(commitNumericDraft('', 10, 100, 0), 10)
})
