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
