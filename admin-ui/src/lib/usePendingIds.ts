import { useCallback, useRef, useState } from 'react'

export function usePendingIds() {
  const pending = useRef(new Set<string>())
  const [pendingIds, setPendingIds] = useState<ReadonlySet<string>>(() => new Set())

  const begin = useCallback((id: string) => {
    if (pending.current.has(id)) return false
    pending.current.add(id)
    setPendingIds(new Set(pending.current))
    return true
  }, [])

  const finish = useCallback((id: string) => {
    pending.current.delete(id)
    setPendingIds(new Set(pending.current))
  }, [])

  return { pendingIds, begin, finish }
}
