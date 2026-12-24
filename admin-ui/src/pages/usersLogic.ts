import type { UserPolicy } from '../api'

const policyFields = {
  access: ['IsAdministrator', 'IsDisabled', 'IsHidden', 'EnableAllFolders', 'EnabledFolders'],
  playback: ['EnableContentDownloading', 'EnableVideoPlaybackTranscoding', 'MaxParentalRating', 'EnableAllDevices', 'EnabledDevices'],
} satisfies Record<string, (keyof UserPolicy)[]>

export function changedFields<T extends object>(
  baseline: T,
  draft: T,
  fields: (keyof T)[] = Object.keys(draft) as (keyof T)[],
): Partial<T> {
  const patch: Partial<T> = {}
  for (const field of fields) {
    if (JSON.stringify(baseline[field]) !== JSON.stringify(draft[field])) patch[field] = draft[field]
  }
  return patch
}

export function policyChanges(tab: keyof typeof policyFields, baseline: Partial<UserPolicy>, draft: Partial<UserPolicy>) {
  return changedFields(baseline, draft, policyFields[tab])
}
