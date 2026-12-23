function clampInt(value: number, min: number, max: number): number {
  return Math.min(max, Math.max(min, Math.trunc(value)))
}

/**
 * Parses an integer input while the user is actively typing.
 * Returns `null` for empty, partial (e.g. `"-"`), non-integer, or out-of-range
 * intermediate drafts so backspace and multi-digit entry never snap back.
 */
export function parseLiveIntegerDraft(raw: string, min: number, max: number): number | null {
  const trimmed = raw.trim()
  if (!/^[+-]?\d+$/.test(trimmed)) return null
  const parsed = Number(trimmed)
  if (!Number.isSafeInteger(parsed) || parsed < min || parsed > max) return null
  return parsed
}

/**
 * Resolves a numeric draft on blur: clamps valid integers into `[min, max]`
 * and falls back to the clamped `fallback` value when empty or invalid.
 */
export function commitNumericDraft(
  raw: string,
  min: number,
  max: number,
  fallback: number,
): number {
  const trimmed = raw.trim()
  if (!/^[+-]?\d+$/.test(trimmed)) return clampInt(fallback, min, max)
  const parsed = Number(trimmed)
  if (!Number.isSafeInteger(parsed)) return clampInt(fallback, min, max)
  return clampInt(parsed, min, max)
}
