// Lightweight in-memory SWR view cache for the current browser tab session.
// Cleared automatically on logout / 401 so switching users never leaks data.

const store = new Map<string, unknown>()

export function getCachedView<T>(key: string): T | undefined {
  return store.get(key) as T | undefined
}

export function setCachedView<T>(key: string, value: T): void {
  store.set(key, value)
}

export function deleteCachedView(key: string): void {
  store.delete(key)
}

export function invalidateViewCache(prefixes: string[]): void {
  for (const key of Array.from(store.keys())) {
    if (prefixes.some(prefix => key === prefix || key.startsWith(prefix))) {
      store.delete(key)
    }
  }
}

export function clearViewCache(): void {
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
const curationPrefixes = [...libraryPrefixes, 'page:libraries', 'page:external-lists']

export function invalidateLibraryRelatedCaches(): void {
  invalidateViewCache(libraryPrefixes)
}

export function invalidateCoverTargetCaches(): void {
  invalidateViewCache([...mediaPrefixes, 'page:libraries'])
}

export function invalidateAllCurationCaches(): void {
  invalidateViewCache(curationPrefixes)
}

export function invalidateMigrationCaches(): void {
  invalidateViewCache([...curationPrefixes, 'page:playlists', 'page:users'])
}
