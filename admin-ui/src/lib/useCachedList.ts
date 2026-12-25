import { useCallback, useEffect, useRef, useState } from 'react'
import { getCachedView, setCachedView } from './viewCache'

type ListSource<T> =
  | { fetchList: () => Promise<T[]>; fetchPage?: never }
  | { fetchPage: () => Promise<{ Items: T[] }>; fetchList?: never }

export function useCachedList<T>(cacheKey: string, { fetchList, fetchPage }: ListSource<T>) {
  const cached = getCachedView<T[]>(cacheKey)
  const [items, setItems] = useState<T[]>(() => cached || [])
  const [loading, setLoading] = useState(!cached)
  const [hasLoaded, setHasLoaded] = useState(Boolean(cached))
  const [error, setError] = useState('')
  const loadSeqRef = useRef(0)

  const load = useCallback(async (options?: { silent?: boolean } | { preventDefault(): void }) => {
    const seq = ++loadSeqRef.current
    const silent =
      typeof options === 'object' &&
      options !== null &&
      'silent' in options &&
      options.silent === true
    if (!silent) setLoading(true)
    setError('')
    try {
      // Avoid an extra await before the sequence check when a revocation races a page load.
      let list: T[]
      if (fetchPage) {
        const { Items } = await fetchPage()
        list = Items
      } else {
        list = await fetchList()
      }
      if (seq !== loadSeqRef.current) return
      setItems(list)
      setCachedView(cacheKey, list)
      setHasLoaded(true)
    } catch (err) {
      if (seq === loadSeqRef.current) setError(err instanceof Error ? err.message : '加载失败')
    } finally {
      if (seq === loadSeqRef.current) setLoading(false)
    }
  }, [cacheKey, fetchList, fetchPage])

  useEffect(() => {
    void load()
    return () => { loadSeqRef.current++ }
  }, [load])

  return { items, setItems, loading, hasLoaded, error, load }
}
