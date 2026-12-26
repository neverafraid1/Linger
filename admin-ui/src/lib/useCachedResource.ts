import { useCallback, useEffect, useRef, useState } from 'react'
import { getCachedView, readView, setCachedView } from './viewCache'

// A cached snapshot is immediately usable for display. Editors can additionally
// require a successful read since mount before allowing writes.
// While mounted and enabled, state stays strictly within { loading | ready | error }:
// an in-session cache invalidation seamlessly re-attaches to the fresh read,
// whereas session teardown (`clearViewCache`) halts without re-fetching.
export function useCachedResource<T>(
  key: string,
  fetchResource: () => Promise<T>,
  { silentRefresh = false, errorMessage = '加载失败', enabled = true } = {},
) {
  const [data, setData] = useState<T | undefined>(() => (enabled ? getCachedView<T>(key) : undefined))
  const [loading, setLoading] = useState(() => enabled && data === undefined)
  const [refreshed, setRefreshed] = useState(false)
  const [error, setError] = useState('')
  const current = useRef(data)
  const mounted = useRef(false)
  const sequence = useRef(0)

  const read = useCallback(async (silent: boolean, refresh: boolean) => {
    if (!mounted.current || !enabled) return
    const request = ++sequence.current
    if (!silent) setLoading(true)
    setError('')
    try {
      let nextRefresh = refresh
      while (mounted.current && request === sequence.current) {
        const result = await readView(key, fetchResource, nextRefresh)
        if (!mounted.current || request !== sequence.current) return
        if (result.current()) {
          current.current = result.value
          setData(result.value)
          setRefreshed(true)
          return
        }
        if (!result.sameSession()) {
          return
        }
        const latest = getCachedView<T>(key)
        if (latest !== undefined) {
          current.current = latest
          setData(latest)
          setRefreshed(true)
          return
        }
        nextRefresh = false
      }
    } catch (err) {
      if (request === sequence.current) setError(err instanceof Error ? err.message : errorMessage)
    } finally {
      if (request === sequence.current) setLoading(false)
    }
  }, [key, fetchResource, errorMessage, enabled])

  useEffect(() => {
    mounted.current = true
    if (enabled) {
      void read(silentRefresh, false)
    } else {
      setLoading(false)
    }
    return () => {
      mounted.current = false
      sequence.current++
    }
  }, [read, silentRefresh, enabled])

  const load = useCallback(({ silent = silentRefresh }: { silent?: boolean } = {}) =>
    read(silent, true), [read, silentRefresh])

  function update(change: (value: T | undefined) => T) {
    if (!mounted.current) return
    sequence.current++
    current.current = change(current.current)
    setData(current.current)
    setCachedView(key, current.current)
    setLoading(false)
  }

  return { data, loading, refreshed, error, load, update }
}
