export function parseLogStreamMessage(raw: string): string[] {
  try {
    const message = JSON.parse(raw) as { MessageType?: string; Data?: { Lines?: unknown } }
    return message.MessageType === 'LogLines' && Array.isArray(message.Data?.Lines)
      ? message.Data.Lines.filter((line): line is string => typeof line === 'string')
      : []
  } catch {
    return []
  }
}

/**
 * Merges WebSocket lines buffered during an in-flight HTTP tail fetch with the
 * fetched tail snapshot. Removes the longest suffix/prefix overlap so lines
 * written right around the tail/WS boundary are neither duplicated nor double-
 * counted in `total`.
 */
export function mergeBufferedLogLines(
  tailLines: string[],
  tailTotal: number,
  bufferedLines: string[],
  maxLines: number,
): { lines: string[]; total: number } {
  if (bufferedLines.length === 0) {
    return { lines: tailLines.slice(-maxLines), total: tailTotal }
  }
  const maxOverlap = Math.min(tailLines.length, bufferedLines.length)
  let overlap = 0
  for (let len = maxOverlap; len >= 1; len -= 1) {
    let matches = true
    const tailOffset = tailLines.length - len
    for (let i = 0; i < len; i += 1) {
      if (tailLines[tailOffset + i] !== bufferedLines[i]) {
        matches = false
        break
      }
    }
    if (matches) {
      overlap = len
      break
    }
  }
  const novel = bufferedLines.slice(overlap)
  return {
    lines: [...tailLines, ...novel].slice(-maxLines),
    total: tailTotal + novel.length,
  }
}

export function appendLiveLogLines(
  currentLines: string[],
  currentTotal: number,
  incoming: string[],
  maxLines: number,
): { lines: string[]; total: number } {
  if (incoming.length === 0) return { lines: currentLines, total: currentTotal }
  return {
    lines: [...currentLines, ...incoming].slice(-maxLines),
    total: currentTotal + incoming.length,
  }
}
