export interface SubtitleUploadPayload {
  Language: string
  Format: string
  IsForced: boolean
  IsHearingImpaired: boolean
  Data: string
}

const SUPPORTED_SUBTITLE_FORMATS = new Set([
  'srt',
  'vtt',
  'webvtt',
  'ass',
  'ssa',
  'sub',
  'smi',
  'ttml',
])

export function inferSubtitleFormat(filename: string): string {
  const baseName = filename.split(/[\\/]/).pop() || ''
  const dot = baseName.lastIndexOf('.')
  if (dot <= 0 || dot === baseName.length - 1) return 'srt'
  const ext = baseName.slice(dot + 1).trim().toLowerCase()
  return SUPPORTED_SUBTITLE_FORMATS.has(ext) ? ext : 'srt'
}

export function bytesToBase64(bytes: Uint8Array): string {
  // Encode in chunks so large subtitle files never overflow JS argument limits.
  const chunkSize = 0x8000
  const parts: string[] = []
  for (let offset = 0; offset < bytes.length; offset += chunkSize) {
    const chunk = bytes.subarray(offset, offset + chunkSize)
    parts.push(String.fromCharCode(...chunk))
  }
  return btoa(parts.join(''))
}

export function buildSubtitleUploadPayload(
  filename: string,
  bytes: Uint8Array,
  language: string,
): SubtitleUploadPayload {
  return {
    Language: language.trim() || 'und',
    Format: inferSubtitleFormat(filename),
    IsForced: false,
    IsHearingImpaired: false,
    Data: bytesToBase64(bytes),
  }
}
