import { useMemo } from 'react'
import { api } from '../api'
import { useCachedList } from './useCachedList'
import { LIBRARIES_CACHE_KEY } from './viewCache'

export function useLibraries({ enabled = true }: { enabled?: boolean } = {}) {
  const list = useCachedList(
    LIBRARIES_CACHE_KEY,
    { fetchPage: api.getLibraries },
    { errorMessage: '媒体库加载失败', enabled },
  )
  const physicalLibraries = useMemo(
    () => list.items.filter(lib => !lib.IsVirtual && lib.CollectionType?.toLowerCase() !== 'boxsets'),
    [list.items],
  )
  return { ...list, physicalLibraries }
}
