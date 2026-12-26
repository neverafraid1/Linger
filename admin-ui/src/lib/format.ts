import { imageUrl } from '../api.js'

export function formatRuntime(ticks?: number, style: 'short' | 'zh' = 'short'): string {
  if (ticks == null || !Number.isFinite(ticks) || ticks <= 0) return ''
  const mins = Math.round(ticks / 600_000_000)
  if (style === 'zh') {
    if (mins < 60) return `${mins}分钟`
    return `${Math.floor(mins / 60)}小时${mins % 60 ? ` ${mins % 60}分钟` : ''}`
  }
  if (mins < 60) return `${mins}m`
  return `${Math.floor(mins / 60)}h ${mins % 60 ? `${mins % 60}m` : ''}`.trim()
}

export function formatDuration(ticks?: number): string {
  if (ticks == null || !Number.isFinite(ticks) || ticks <= 0) return ''
  const totalSecs = Math.floor(ticks / 10_000_000)
  const h = Math.floor(totalSecs / 3600)
  const m = Math.floor((totalSecs % 3600) / 60)
  const s = totalSecs % 60
  if (h > 0) return `${h}:${String(m).padStart(2, '0')}:${String(s).padStart(2, '0')}`
  return `${m}:${String(s).padStart(2, '0')}`
}

export function formatElapsedDuration(start?: string, end?: string): string {
  if (!start || !end) return ''
  const startMs = new Date(start).getTime()
  const endMs = new Date(end).getTime()
  if (!Number.isFinite(startMs) || !Number.isFinite(endMs)) return ''
  const ms = Math.max(0, endMs - startMs)
  if (ms < 1000) return `${ms}ms`
  const secs = Math.floor(ms / 1000)
  if (secs < 60) return `${secs}s`
  return `${Math.floor(secs / 60)}m ${secs % 60}s`
}

export function formatRelativeTime(
  dateStr?: string,
  opts?: { empty?: string; includeTimeOnFallback?: boolean; justNow?: boolean },
): string {
  if (!dateStr) return opts?.empty ?? '-'
  const date = new Date(dateStr)
  const ts = date.getTime()
  if (!Number.isFinite(ts)) return opts?.empty ?? '-'
  const diffMs = Date.now() - ts
  const secs = Math.max(0, Math.floor(diffMs / 1000))
  if (secs < 60) return opts?.justNow ? '刚刚' : `${secs}秒前`
  const mins = Math.floor(secs / 60)
  if (mins < 60) return `${mins} 分钟前`
  const hours = Math.floor(mins / 60)
  if (hours < 24) return `${hours} 小时前`
  if (opts?.includeTimeOnFallback) {
    return date.toLocaleString('zh-CN', { month: '2-digit', day: '2-digit', hour: '2-digit', minute: '2-digit' })
  }
  return date.toLocaleDateString('zh-CN')
}

export function formatDateTime(
  dateStr?: string | null,
  opts?: string | { empty?: string; includeSeconds?: boolean; hour12?: boolean; rawOnInvalid?: boolean },
): string {
  const empty = typeof opts === 'string' ? opts : (opts?.empty ?? '-')
  if (!dateStr) return empty
  const date = new Date(dateStr)
  if (!Number.isFinite(date.getTime())) {
    return typeof opts === 'object' && opts?.rawOnInvalid ? dateStr : empty
  }
  const includeSeconds = typeof opts === 'object' && opts?.includeSeconds
  const hour12 = typeof opts === 'object' ? opts?.hour12 : undefined
  if (includeSeconds) {
    return date.toLocaleString('zh-CN', { hour12: hour12 ?? false })
  }
  return date.toLocaleString('zh-CN', {
    year: 'numeric',
    month: '2-digit',
    day: '2-digit',
    hour: '2-digit',
    minute: '2-digit',
    ...(hour12 !== undefined ? { hour12 } : {}),
  })
}

export function formatBytes(
  bytes?: number,
  opts?: { binary?: boolean; empty?: string; zeroAsEmpty?: boolean },
): string {
  if (bytes == null || !Number.isFinite(bytes) || bytes < 0 || (bytes === 0 && opts?.zeroAsEmpty)) {
    return opts?.empty ?? '-'
  }
  const kb = 1024
  const mb = kb * 1024
  const gb = mb * 1024
  if (opts?.binary) {
    if (bytes < kb) return `${bytes} B`
    if (bytes < mb) return `${Math.round(bytes / kb)} KiB`
    if (bytes < gb) return `${(bytes / mb).toFixed(1)} MiB`
    return `${(bytes / gb).toFixed(2)} GiB`
  }
  if (bytes >= gb) return `${(bytes / gb).toFixed(2)} GB`
  if (bytes >= mb) return `${(bytes / mb).toFixed(1)} MB`
  if (bytes >= kb) return `${Math.round(bytes / kb)} KB`
  return `${bytes} B`
}

export function itemImageUrl(
  id: string,
  type: string,
  opts?: {
    tag?: string | null
    index?: number
    maxWidth?: number
    maxHeight?: number
    quality?: number
  },
): string {
  const indexSuffix = opts?.index !== undefined ? `/${opts.index}` : ''
  const qs = new URLSearchParams()
  if (opts?.tag) qs.set('tag', opts.tag)
  if (opts?.maxWidth) qs.set('maxWidth', String(opts.maxWidth))
  if (opts?.maxHeight) qs.set('maxHeight', String(opts.maxHeight))
  if (opts?.quality) qs.set('quality', String(opts.quality))
  const query = qs.toString()
  return imageUrl(
    `/Items/${encodeURIComponent(id)}/Images/${encodeURIComponent(type)}${indexSuffix}${query ? `?${query}` : ''}`,
  )
}
