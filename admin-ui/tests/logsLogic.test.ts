import test from 'node:test'
import assert from 'node:assert/strict'
import {
  appendLiveLogLines,
  mergeBufferedLogLines,
  parseLogStreamMessage,
} from '../src/pages/logsLogic.js'

test('parseLogStreamMessage extracts LogLines payloads and ignores malformed or unrelated messages', () => {
  assert.deepEqual(
    parseLogStreamMessage(JSON.stringify({ MessageType: 'LogLines', Data: { Lines: ['a', 123, 'b'] } })),
    ['a', 'b'],
  )
  assert.deepEqual(parseLogStreamMessage(JSON.stringify({ MessageType: 'KeepAlive' })), [])
  assert.deepEqual(parseLogStreamMessage('not-json'), [])
})

test('mergeBufferedLogLines deduplicates suffix/prefix overlap between HTTP tail and buffered WS lines without inflating total', () => {
  const tail = ['line-1', 'line-2', 'line-3', 'line-4']
  // Suppose WS was connected before HTTP tail resolved and captured line-3, line-4 (already in tail) plus new line-5
  const buffered = ['line-3', 'line-4', 'line-5']
  const merged = mergeBufferedLogLines(tail, 100, buffered, 500)

  assert.deepEqual(merged.lines, ['line-1', 'line-2', 'line-3', 'line-4', 'line-5'])
  assert.equal(merged.total, 101)
})

test('mergeBufferedLogLines handles complete overlap and enforces maxLines window', () => {
  const tail = ['line-8', 'line-9', 'line-10']
  const fullyOverlapped = mergeBufferedLogLines(tail, 10, ['line-9', 'line-10'], 3)
  assert.deepEqual(fullyOverlapped.lines, ['line-8', 'line-9', 'line-10'])
  assert.equal(fullyOverlapped.total, 10)

  const trimmed = mergeBufferedLogLines(tail, 10, ['line-10', 'line-11', 'line-12'], 3)
  assert.deepEqual(trimmed.lines, ['line-10', 'line-11', 'line-12'])
  assert.equal(trimmed.total, 12)
})

test('appendLiveLogLines caps lines to maxLines and increments total accurately', () => {
  const next = appendLiveLogLines(['a', 'b', 'c'], 50, ['d', 'e'], 4)
  assert.deepEqual(next.lines, ['b', 'c', 'd', 'e'])
  assert.equal(next.total, 52)
})
