import { useCallback, useEffect, useRef, useState } from 'react'
import { getCachedView, setCachedView } from './viewCache'

type ListSource<T> =
  | { fetchList: () => Promise<T[]>; fetchPage?: never }
  | { fetchPage: () => Promise<{ Items: T[] }>; fetchList?: never }

export function useCachedList<T>(
  cacheKey: string,
  { fetchList, fetchPage }: ListSource<T>,
  { silentRefresh = false, errorMessage = '加载失败' } = {},
) {
  const cached = getCachedView<T[]>(cacheKey)
  const [items, setItems] = useState<T[]>(() => cached || [])
  const latest = useRef(items)
  const [loading, setLoading] = useState(!cached)
  const [hasLoaded, setHasLoaded] = useState(Boolean(cached))
  const [error, setError] = useState('')
  const loadSeqRef = useRef(0)
  const mounted = useRef(false)

  const load = useCallback(async ({ silent = silentRefresh }: { silent?: boolean } = {}) => {
    if (!mounted.current) return
    const seq = ++loadSeqRef.current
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
      latest.current = list
      setItems(list)
      setCachedView(cacheKey, list)
      setHasLoaded(true)
    } catch (err) {
      if (seq === loadSeqRef.current) setError(err instanceof Error ? err.message : errorMessage)
    } finally {
      if (seq === loadSeqRef.current) setLoading(false)
    }
  }, [cacheKey, fetchList, fetchPage, silentRefresh, errorMessage])

  useEffect(() => {
    mounted.current = true
    void load()
    return () => {
      mounted.current = false
      loadSeqRef.current++
    }
  }, [load])

  // A successful mutation supersedes reads started before it completed.
  function updateItems(update: (current: T[]) => T[]) {
    if (!mounted.current) return
    loadSeqRef.current++
    latest.current = update(latest.current)
    setItems(latest.current)
    setCachedView(cacheKey, latest.current)
    setLoading(false)
  }

  return { items, updateItems, loading, hasLoaded, error, load }
}
