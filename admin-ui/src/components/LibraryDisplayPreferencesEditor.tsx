import { useEffect, useMemo, useState } from 'react'
import { ChevronDown, ChevronUp } from 'lucide-react'
import { api, type Library } from '../api'
import { invalidateViewCache } from '../lib/viewCache'
import { useFeedback } from './Feedback'
import { Button } from './ui/button'
import { AlertBanner, Badge, LoadingState } from './ui/primitives'

function libraryKey(library: Library): string {
  return library.Guid || library.Id
}

export default function LibraryDisplayPreferencesEditor({
  userId,
  onSaved,
}: {
  userId: string
  onSaved?: () => void
}) {
  const { toast } = useFeedback()
  const [libraries, setLibraries] = useState<Library[]>([])
  const [orderedViews, setOrderedViews] = useState<string[]>([])
  const [displayOrder, setDisplayOrder] = useState<string[]>([])
  const [loadedUserId, setLoadedUserId] = useState<string | null>(null)
  const [retry, setRetry] = useState(0)
  const [loading, setLoading] = useState(true)
  const [saving, setSaving] = useState(false)
  const [error, setError] = useState('')

  useEffect(() => {
    let cancelled = false
    setLoadedUserId(null)
    setLoading(true)
    setError('')
    api.getUserLibraryDisplayPreferences(userId)
      .then(result => {
        if (cancelled) return
        const items = result.Items || []
        const allIds = items.map(libraryKey)
        const allIdSet = new Set(allIds)
        const configuredOrder = (result.DisplayOrder || []).filter(id => allIdSet.has(id))
        const mergedOrder = [...configuredOrder, ...allIds.filter(id => !configuredOrder.includes(id))]
        setLibraries(items)
        setOrderedViews((result.OrderedViews || []).filter(id => allIdSet.has(id)))
        setDisplayOrder(mergedOrder)
        setLoadedUserId(userId)
      })
      .catch(reason => {
        if (!cancelled) setError(reason instanceof Error ? reason.message : '无法读取媒体库显示偏好')
      })
      .finally(() => { if (!cancelled) setLoading(false) })
    return () => { cancelled = true }
  }, [userId, retry])

  const displayLibraries = useMemo(() => {
    const byId = new Map(libraries.map(library => [libraryKey(library), library]))
    const ordered = displayOrder.map(id => byId.get(id)).filter((library): library is Library => !!library)
    const orderedIds = new Set(ordered.map(libraryKey))
    return [...ordered, ...libraries.filter(library => !orderedIds.has(libraryKey(library)))]
  }, [libraries, displayOrder])

  function toggleLibrary(id: string, enabled: boolean) {
    if (enabled) {
      setDisplayOrder(current => (current.includes(id) ? current : [...current, id]))
    }
    setOrderedViews(current => {
      const next = enabled
        ? current.includes(id) ? current : [...current, id]
        : current.filter(value => value !== id)
      const positions = new Map(displayOrder.map((libraryId, index) => [libraryId, index]))
      return next.sort(
        (left, right) => (positions.get(left) ?? Number.MAX_SAFE_INTEGER) - (positions.get(right) ?? Number.MAX_SAFE_INTEGER),
      )
    })
  }

  function move(id: string, direction: -1 | 1) {
    const index = orderedViews.indexOf(id)
    const nextIndex = index + direction
    if (index < 0 || nextIndex < 0 || nextIndex >= orderedViews.length) return
    const otherId = orderedViews[nextIndex]
    setOrderedViews(current => {
      const next = [...current]
      ;[next[index], next[nextIndex]] = [next[nextIndex], next[index]]
      return next
    })
    setDisplayOrder(current => {
      const from = current.indexOf(id)
      const to = current.indexOf(otherId)
      if (from < 0 || to < 0) return current
      const next = [...current]
      ;[next[from], next[to]] = [next[to], next[from]]
      return next
    })
  }

  async function save() {
    if (loadedUserId !== userId || saving) return
    setSaving(true)
    setError('')
    try {
      await api.updateUserLibraryDisplayPreferences(userId, orderedViews, displayOrder)
      invalidateViewCache(['page:home', 'page:media:'])
      toast.success('媒体库显示顺序已保存')
      onSaved?.()
    } catch (reason) {
      setError(reason instanceof Error ? reason.message : '保存失败')
    } finally {
      setSaving(false)
    }
  }

  if (loading) return <LoadingState />

  return (
    <div className="space-y-4">
      {error && <AlertBanner tone="error">{error}</AlertBanner>}
      {loadedUserId !== userId ? (
        <Button variant="secondary" onClick={() => setRetry(current => current + 1)}>重试</Button>
      ) : libraries.length === 0 ? (
        <div className="py-6 text-center text-sm text-ink-muted">暂无可配置的媒体库</div>
      ) : (
        <div className="rounded-xl border border-line bg-canvas/40 divide-y divide-line">
          {displayLibraries.map(library => {
            const id = libraryKey(library)
            const index = orderedViews.indexOf(id)
            const enabled = index >= 0
            return (
              <div key={id} className="flex items-center gap-3 px-3.5 py-2.5">
                <input
                  type="checkbox"
                  checked={enabled}
                  onChange={event => toggleLibrary(id, event.target.checked)}
                  className="h-4 w-4 accent-sky-500 cursor-pointer"
                />
                <span className="flex-1 text-sm font-medium text-ink truncate">{library.Name}</span>
                <Badge>{library.CollectionType || 'mixed'}</Badge>
                <div className="flex items-center gap-0.5">
                  <Button variant="ghost" size="icon-sm" title="上移" disabled={!enabled || index === 0} onClick={() => move(id, -1)}>
                    <ChevronUp className="h-4 w-4" />
                  </Button>
                  <Button variant="ghost" size="icon-sm" title="下移" disabled={!enabled || index === orderedViews.length - 1} onClick={() => move(id, 1)}>
                    <ChevronDown className="h-4 w-4" />
                  </Button>
                </div>
              </div>
            )
          })}
        </div>
      )}
      <div className="flex justify-end">
        <Button variant="primary" disabled={saving || loadedUserId !== userId} onClick={() => void save()}>
          {saving ? '保存中...' : '保存'}
        </Button>
      </div>
    </div>
  )
}
