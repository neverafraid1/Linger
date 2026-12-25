import type { PosterizarrConfigView, PosterizarrTestRequest, UpdatePosterizarrConfigPayload } from '../api/generated'

export function originOf(raw: string) {
  if (!raw.trim()) return ''
  try {
    const url = new URL(raw)
    if (!['http:', 'https:'].includes(url.protocol) || url.username || url.password || url.search || url.hash) return null
    if (/[\u0000-\u001f\u007f\\]/.test(raw) || !/^https?:\/\/[^/]/i.test(raw.trim())) return null
    return url.origin
  } catch {
    return null
  }
}

export function draftOf(config: PosterizarrConfigView) {
  const { Enabled, ServerUrl, TimeoutMs, AutoDispatch, DispatchEpisodes, EnableWsSync } = config
  return { Enabled, ServerUrl, TimeoutMs, AutoDispatch, DispatchEpisodes, EnableWsSync, ApiKey: '', ClearApiKey: false }
}

export type Draft = ReturnType<typeof draftOf>

export function editDraft(form: Draft, patch: Partial<Draft>): Draft {
  const next = { ...form, ...patch }
  if (next.ClearApiKey || originOf(form.ServerUrl) !== originOf(next.ServerUrl)) next.ApiKey = ''
  return next
}

export function testPayload(base: PosterizarrConfigView, draft: Draft): PosterizarrTestRequest {
  const ServerUrl = draft.ServerUrl.trim()
  const ApiKey = draft.ClearApiKey ? undefined : draft.ApiKey.trim() || undefined
  const ClearApiKey = draft.ClearApiKey || (!ApiKey && originOf(ServerUrl) !== originOf(base.ServerUrl))
  return { ServerUrl, TimeoutMs: draft.TimeoutMs, ApiKey, ClearApiKey }
}

export function updatePayload(base: PosterizarrConfigView, draft: Draft): UpdatePosterizarrConfigPayload {
  const { Enabled, AutoDispatch, DispatchEpisodes, EnableWsSync } = draft
  return {
    ...testPayload(base, draft), Enabled, AutoDispatch, DispatchEpisodes, EnableWsSync,
    ExpectedServerOrigin: originOf(base.ServerUrl) ?? '',
  }
}
