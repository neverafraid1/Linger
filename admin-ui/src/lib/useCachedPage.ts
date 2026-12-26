import { useCallback, useEffect, useRef, useState } from 'react'
import { deleteCachedView, getCachedView, setCachedView } from './viewCache'

export const PAGE_SIZE = 50

interface PageSnapshot<T> {
  page: number
  items: T[]
  total: number
}

interface CachedPageOptions<T> {
  cacheKey: string
  fetchPage: (startIndex: number, limit: number) => Promise<{ Items: T[]; TotalRecordCount: number }>
  errorMessage?: string
}

export function useCachedPage<T>({
  cacheKey,
  fetchPage,
  errorMessage = '加载失败',
}: CachedPageOptions<T>) {
  const [snapshot, setSnapshot] = useState(() => getCachedView<PageSnapshot<T>>(cacheKey))
  const { items = [], page = 0, total = 0 } = snapshot ?? {}
  const [loading, setLoading] = useState(!snapshot)
  const hasLoaded = snapshot !== undefined
  const [error, setError] = useState('')
  const loadSeqRef = useRef(0)

  // Only apply the latest in-flight page load. Only the first page is cached.
  const load = useCallback((nextPage = 0) => {
    const seq = ++loadSeqRef.current
    setLoading(true)
    setError('')
    fetchPage(nextPage * PAGE_SIZE, PAGE_SIZE)
      .then(result => {
        if (seq !== loadSeqRef.current) return
        const next = { items: result.Items ?? [], total: result.TotalRecordCount ?? 0, page: nextPage }
        setSnapshot(next)
        if (nextPage === 0) {
          setCachedView(cacheKey, next)
        } else {
          const cachedFirstPage = getCachedView<PageSnapshot<T>>(cacheKey)
          if (cachedFirstPage && next.total !== cachedFirstPage.total) {
            deleteCachedView(cacheKey)
          }
        }
      })
      .catch(err => {
        if (seq !== loadSeqRef.current) return
        setError(err instanceof Error ? err.message : errorMessage)
      })
      .finally(() => {
        if (seq === loadSeqRef.current) setLoading(false)
      })
  }, [cacheKey, fetchPage, errorMessage])

  useEffect(() => {
    load()
    return () => {
      loadSeqRef.current += 1
    }
  }, [load])

  return { items, total, page, loading, hasLoaded, error, setError, load }
}
