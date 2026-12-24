import { useCallback, useEffect, useState } from 'react'
import { getCachedView, setCachedView } from './viewCache'

export const PAGE_SIZE = 50

interface PageSnapshot<T> {
  items: T[]
  total: number
}

interface CachedPageOptions<T> {
  cacheKey: string
  fetchPage: (startIndex: number, limit: number) => Promise<{ Items: T[]; TotalRecordCount: number }>
  errorMessage?: string
  fallbackItems?: boolean
  fallbackTotal?: boolean
  onItems?: (items: T[]) => void
}

export function useCachedPage<T>({
  cacheKey,
  fetchPage,
  errorMessage = '加载失败',
  fallbackItems = true,
  fallbackTotal = true,
  onItems,
}: CachedPageOptions<T>) {
  const cached = getCachedView<PageSnapshot<T>>(cacheKey)
  const [items, setItems] = useState<T[]>(() => cached?.items || [])
  const [total, setTotal] = useState(() => cached?.total || 0)
  const [page, setPage] = useState(0)
  const [loading, setLoading] = useState(!cached)
  const [hasLoaded, setHasLoaded] = useState(Boolean(cached))
  const [error, setError] = useState('')

  // Apply every response in completion order. Only the first page is cached.
  const load = useCallback((nextPage = 0) => {
    setLoading(true)
    setError('')
    fetchPage(nextPage * PAGE_SIZE, PAGE_SIZE)
      .then(result => {
        const list = fallbackItems ? result.Items || [] : result.Items
        const count = fallbackTotal ? result.TotalRecordCount || 0 : result.TotalRecordCount
        setItems(list)
        onItems?.(list)
        setTotal(count)
        setPage(nextPage)
        setHasLoaded(true)
        if (nextPage === 0) setCachedView(cacheKey, { items: list, total: count })
      })
      .catch(err => setError(err instanceof Error ? err.message : errorMessage))
      .finally(() => setLoading(false))
  }, [cacheKey, fetchPage, errorMessage, fallbackItems, fallbackTotal, onItems])

  useEffect(() => { load() }, [load])

  function replaceItems(next: T[]) {
    setItems(next)
    if (page === 0) setCachedView(cacheKey, { items: next, total })
  }

  return { items, total, page, loading, hasLoaded, error, setError, load, replaceItems }
}
