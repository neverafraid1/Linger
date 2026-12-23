import test from 'node:test'
import assert from 'node:assert/strict'
import {
  buildSubtitleUploadPayload,
  bytesToBase64,
  inferSubtitleFormat,
} from '../src/lib/subtitleUpload.js'

function decodeBase64ToBytes(encoded: string): Uint8Array {
  const binary = atob(encoded)
  const out = new Uint8Array(binary.length)
  for (let i = 0; i < binary.length; i += 1) {
    out[i] = binary.charCodeAt(i)
  }
  return out
}

test('inferSubtitleFormat extracts normalized extension and falls back to srt', () => {
  assert.equal(inferSubtitleFormat('movie.zh.ASS'), 'ass')
  assert.equal(inferSubtitleFormat('episode.vtt'), 'vtt')
  assert.equal(inferSubtitleFormat('no-extension'), 'srt')
  assert.equal(inferSubtitleFormat('weird.foo/bar'), 'srt')
})

test('bytesToBase64 encodes UTF-8 and large buffers without overflowing the call stack', () => {
  const text = '1\n00:00:01,000 --> 00:00:02,000\n你好\n'
  const sample = new TextEncoder().encode(text)
  const encoded = bytesToBase64(sample)
  assert.equal(new TextDecoder().decode(decodeBase64ToBytes(encoded)), text)

  // 200 KiB buffer exceeds typical JS argument-count limits if spread into String.fromCharCode(...bytes)
  const large = new Uint8Array(200_000)
  for (let i = 0; i < large.length; i += 1) large[i] = i & 0xff
  const largeB64 = bytesToBase64(large)
  const roundTripped = decodeBase64ToBytes(largeB64)
  assert.equal(roundTripped.length, large.length)
  assert.equal(roundTripped[0], 0)
  assert.equal(roundTripped[199_999], 199_999 & 0xff)
})

test('buildSubtitleUploadPayload attaches selected language, inferred format, and base64 Data', () => {
  const bytes = new TextEncoder().encode('hello subtitle')
  const payload = buildSubtitleUploadPayload('demo.chi.ass', bytes, 'chi')
  assert.deepEqual(payload, {
    Language: 'chi',
    Format: 'ass',
    IsForced: false,
    IsHearingImpaired: false,
    Data: btoa('hello subtitle'),
  })

  const fallbackLang = buildSubtitleUploadPayload('demo', bytes, '  ')
  assert.equal(fallbackLang.Language, 'und')
  assert.equal(fallbackLang.Format, 'srt')
})
