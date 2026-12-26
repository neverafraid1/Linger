// Lightweight in-memory SWR view cache for the current browser tab session.
// Cleared automatically on logout / 401 so switching users never leaks data.

export const LIBRARIES_CACHE_KEY = 'page:libraries'

export interface Snapshot<T> {
  value: T
  current: () => boolean
  sameSession: () => boolean
}

let sessionEpoch = 0
const store = new Map<string, unknown>()
const pending = new Map<string, Promise<Snapshot<unknown>>>()

// A shared read owns the cache entry until a mutation, invalidation or logout.
// Detaching it allows the next subscriber to start a fresh request immediately.
export function readView<T>(key: string, fetchView: () => Promise<T>, refresh = false): Promise<Snapshot<T>> {
  const existing = pending.get(key)
  if (existing && !refresh) return existing as Promise<Snapshot<T>>
  const epoch = sessionEpoch
  const request: Promise<Snapshot<T>> = fetchView().then(value => {
    const accepted = sessionEpoch === epoch && pending.get(key) === request
    if (accepted) store.set(key, value)
    return {
      value,
      current: () => sessionEpoch === epoch && accepted && store.get(key) === value,
      sameSession: () => sessionEpoch === epoch,
    }
  }).finally(() => {
    if (pending.get(key) === request) pending.delete(key)
  })
  pending.set(key, request)
  return request
}

export function getCachedView<T>(key: string): T | undefined {
  return store.get(key) as T | undefined
}

export function setCachedView<T>(key: string, value: T): void {
  pending.delete(key)
  store.set(key, value)
}

export function deleteCachedView(key: string): void {
  pending.delete(key)
  store.delete(key)
}

export function invalidateViewCache(prefixes: string[]): void {
  for (const key of new Set([...store.keys(), ...pending.keys()])) {
    if (prefixes.some(prefix => key.startsWith(prefix))) {
      deleteCachedView(key)
    }
  }
}

export function clearViewCache(): void {
  sessionEpoch++
  pending.clear()
  store.clear()
}

export function invalidateDashboardCache(): void {
  deleteCachedView('page:dashboard')
}

export function invalidateUserMediaStateCaches(): void {
  invalidateViewCache(['page:home', 'page:media:'])
}

const mediaPrefixes = ['page:collections', 'page:smart-curation', 'page:media:', 'page:home']
const libraryPrefixes = [...mediaPrefixes, 'page:enhancements', 'page:metadata:', 'page:dashboard']
const curationPrefixes = [...libraryPrefixes, LIBRARIES_CACHE_KEY, 'page:external-lists']

export function invalidateLibraryRelatedCaches(): void {
  deleteCachedView(LIBRARIES_CACHE_KEY)
  invalidateViewCache(libraryPrefixes)
}

export function invalidateCoverTargetCaches(): void {
  invalidateViewCache([...mediaPrefixes, LIBRARIES_CACHE_KEY])
}

export function invalidateAllCurationCaches(): void {
  invalidateViewCache(curationPrefixes)
}

export function invalidateMigrationCaches(): void {
  invalidateViewCache([...curationPrefixes, 'page:playlists', 'page:users'])
}
