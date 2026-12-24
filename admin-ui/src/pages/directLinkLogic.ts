import type {
  DirectLinkConfigView,
  DirectLinkTestRequest,
  Library,
  UpdateDirectLinkConfigPayload,
} from '../api'

export type DirectLinkDraft = Partial<Pick<DirectLinkConfigView,
  | 'Enabled' | 'ResolverUrl' | 'TimeoutMs' | 'DefaultCacheTtlSeconds' | 'MaxCacheTtlSeconds'
  | 'NetworkPolicy' | 'EnableForDownload' | 'AllowFallback' | 'LibraryIds'
>> & {
  PathPrefixes?: string
  // Only an explicit clear sets null. Blank inputs keep the stored secrets.
  AuthToken?: string | null
  CustomHeaders?: string | null
}

export function resolverOriginChanged(savedUrl: string, draftUrl?: string): boolean {
  if (draftUrl === undefined || draftUrl.trim() === savedUrl) return false
  try {
    return new URL(savedUrl).origin !== new URL(draftUrl).origin
  } catch {
    return true
  }
}

function parseHeaders(text: string): Record<string, string> {
  const entries: [string, string][] = []
  const names = new Set<string>()
  for (const [index, line] of text.split(/\r?\n/).entries()) {
    if (!line.trim()) continue
    const colon = line.indexOf(':')
    const name = line.slice(0, colon).trim()
    const value = line.slice(colon + 1).trim()
    if (colon < 1 || !/^[!#$%&'*+.^_`|~\w-]+$/.test(name) || !value || /[\r\n]/.test(value)) {
      throw new Error(`第 ${index + 1} 行请求头格式有误，请按 Header-Name: value 填写`)
    }
    if (names.has(name.toLowerCase())) {
      throw new Error(`第 ${index + 1} 行请求头名称重复`)
    }
    names.add(name.toLowerCase())
    entries.push([name, value])
  }
  return Object.fromEntries(entries)
}

export function buildDirectLinkUpdate(
  saved: DirectLinkConfigView,
  draft: DirectLinkDraft,
): UpdateDirectLinkConfigPayload {
  const { ResolverUrl, AuthToken, CustomHeaders, PathPrefixes, ...settings } = draft
  const payload: UpdateDirectLinkConfigPayload = { ...settings }
  // GET hides query parameters. Sending its URL back would discard them.
  if (ResolverUrl !== undefined && ResolverUrl.trim() !== saved.ResolverUrl) {
    payload.ResolverUrl = ResolverUrl.trim()
  }
  if (AuthToken === null) payload.ClearAuthToken = true
  else if (AuthToken?.trim()) payload.AuthToken = AuthToken.trim()
  if (CustomHeaders === null) payload.ClearCustomHeaders = true
  else if (CustomHeaders?.trim()) payload.CustomHeaders = parseHeaders(CustomHeaders)
  if (PathPrefixes !== undefined) {
    payload.PathPrefixes = PathPrefixes.split(/\r?\n/).map(line => line.trim()).filter(Boolean)
  }
  return payload
}

export function directLinkLibraries(libraries: Pick<Library, 'Id' | 'ItemId' | 'Name'>[]) {
  const names = new Map<string, string>()
  for (const library of libraries) {
    const id = [library.ItemId, library.Id].find(value => value && /^[1-9]\d*$/.test(value))
    if (id) names.set(id, library.Name)
  }
  return names
}

export function buildDirectLinkTest(source: string, type: 'stream' | 'download'): DirectLinkTestRequest {
  const value = source.trim()
  if (!value) throw new Error('请输入条目 ID 或路径')
  return /^\d+$/.test(value)
    ? { ItemId: value, RequestType: type }
    : { Path: value, RequestType: type }
}

export function directLinkTargetHost(target?: string): string {
  if (!target) return '—'
  try {
    const url = new URL(target.includes('://') ? target : `https://${target}`)
    return url.host || '—'
  } catch {
    return '—'
  }
}
