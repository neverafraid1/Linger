import { useCallback } from 'react'
import { useCachedResource } from './useCachedResource'

type ListSource<T> =
  | { fetchList: () => Promise<T[]>; fetchPage?: never }
  | { fetchPage: () => Promise<{ Items: T[] }>; fetchList?: never }

export function useCachedList<T>(
  cacheKey: string,
  { fetchList, fetchPage }: ListSource<T>,
  options: { silentRefresh?: boolean; errorMessage?: string; enabled?: boolean } = {},
) {
  const read = useCallback(async () => fetchPage ? (await fetchPage()).Items : fetchList(), [fetchList, fetchPage])
  const { data, update, ...state } = useCachedResource(cacheKey, read, options)
  function updateItems(change: (current: T[]) => T[]) {
    update(items => change(items ?? []))
  }
  return { ...state, items: data ?? [], hasLoaded: data !== undefined, updateItems }
}
