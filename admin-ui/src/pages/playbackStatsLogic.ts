import type { PlaybackStatsCleanupRequest, PlaybackStatsSettings } from '../api'

export type SettingsDraft = Omit<PlaybackStatsSettings, 'AvailableUsers'>
export type CleanupMode = PlaybackStatsCleanupRequest['Mode']
export type SettingsOperation = 'loading' | 'saving' | CleanupMode | null

export function playbackSettingsDraft(settings: PlaybackStatsSettings): SettingsDraft {
  return {
    Enabled: settings.Enabled,
    RetentionDays: settings.RetentionDays,
    IgnoreShortPlays: settings.IgnoreShortPlays,
    MinDurationSecs: settings.MinDurationSecs,
    IgnoredUserIds: [...settings.IgnoredUserIds],
  }
}

export function settingsDiffer(persisted: PlaybackStatsSettings, draft: SettingsDraft): boolean {
  const ignored = new Set(persisted.IgnoredUserIds)
  const selected = new Set(draft.IgnoredUserIds)
  return persisted.Enabled !== draft.Enabled ||
    persisted.RetentionDays !== draft.RetentionDays ||
    persisted.IgnoreShortPlays !== draft.IgnoreShortPlays ||
    persisted.MinDurationSecs !== draft.MinDurationSecs ||
    ignored.size !== selected.size ||
    [...selected].some(id => !ignored.has(id))
}

export function playbackSettingsState(
  persistedSettings: PlaybackStatsSettings | null,
  draftSettings: SettingsDraft | null,
  operation: SettingsOperation,
) {
  const hasUnsavedSettings = !!persistedSettings && !!draftSettings &&
    settingsDiffer(persistedSettings, draftSettings)
  const settingsBusy = operation !== null
  return {
    hasUnsavedSettings,
    settingsBusy,
    settingsLoading: operation === 'loading',
    savingSettings: operation === 'saving',
    canCleanExpired: !!persistedSettings && !!draftSettings && persistedSettings.RetentionDays > 0 &&
      !hasUnsavedSettings && !settingsBusy,
  }
}

// The server compares playback start times against a rolling UTC instant, including time of day.
export function expiredCleanupCutoff(persistedSettings: PlaybackStatsSettings, now: number) {
  if (persistedSettings.RetentionDays <= 0) return null
  const cutoff = new Date(now - persistedSettings.RetentionDays * 86_400_000)
  return cutoff.toISOString().slice(0, 19).replace('T', ' ')
}

export function methodLabel(method: string): string {
  if (method === 'DirectPlay') return '直接播放'
  if (method === 'DirectStream') return '直接串流'
  if (method.startsWith('Transcode')) return '转码播放'
  return method || '未知'
}

export function aggregatePlaybackMethods(
  items: ReadonlyArray<{ Label: string; Count: number }>,
): Array<{ Label: string; Count: number }> {
  const totals = new Map<string, number>()
  for (const item of items) {
    const label = methodLabel(item.Label)
    totals.set(label, (totals.get(label) ?? 0) + item.Count)
  }
  return Array.from(totals, ([Label, Count]) => ({ Label, Count })).sort(
    (a, b) => b.Count - a.Count,
  )
}
