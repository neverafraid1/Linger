import { useEffect, useMemo, useState } from 'react'
import { ChevronDown, ChevronUp } from 'lucide-react'
import { api, Library } from '../api'

function libraryKey(library: Library): string {
  return library.Guid || library.Id
}

export default function LibraryDisplayPreferencesEditor({ userId, onSaved }: {
  userId: string
  onSaved?: () => void
}) {
  const [libraries, setLibraries] = useState<Library[]>([])
  const [orderedViews, setOrderedViews] = useState<string[]>([])
  const [displayOrder, setDisplayOrder] = useState<string[]>([])
  const [loading, setLoading] = useState(true)
  const [saving, setSaving] = useState(false)
  const [error, setError] = useState('')
  const [message, setMessage] = useState('')

  useEffect(() => {
    let cancelled = false
    setLoading(true); setError(''); setMessage('')
    api.getUserLibraryDisplayPreferences(userId)
      .then(result => {
        if (cancelled) return
        setLibraries(result.Items || [])
        setOrderedViews(result.OrderedViews || [])
        setDisplayOrder(result.DisplayOrder?.length ? result.DisplayOrder : (result.Items || []).map(libraryKey))
      })
      .catch(reason => {
        if (!cancelled) setError(reason instanceof Error ? reason.message : '无法读取媒体库显示偏好')
      })
      .finally(() => { if (!cancelled) setLoading(false) })
    return () => { cancelled = true }
  }, [userId])

  const displayLibraries = useMemo(() => {
    const byId = new Map(libraries.map(library => [libraryKey(library), library]))
    const ordered = displayOrder.map(id => byId.get(id)).filter((library): library is Library => !!library)
    const orderedIds = new Set(ordered.map(libraryKey))
    return [...ordered, ...libraries.filter(library => !orderedIds.has(libraryKey(library)))]
  }, [libraries, displayOrder])

  function toggleLibrary(id: string, enabled: boolean) {
    setMessage('')
    if (enabled) {
      setDisplayOrder(current => current.includes(id) ? current : [...current, id])
    }
    setOrderedViews(current => {
      const next = enabled
        ? current.includes(id) ? current : [...current, id]
        : current.filter(value => value !== id)
      const positions = new Map(displayOrder.map((libraryId, index) => [libraryId, index]))
      return next.sort((left, right) => (positions.get(left) ?? Number.MAX_SAFE_INTEGER) - (positions.get(right) ?? Number.MAX_SAFE_INTEGER))
    })
  }

  function move(id: string, direction: -1 | 1) {
    setMessage('')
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
    setSaving(true); setError(''); setMessage('')
    try {
      await api.updateUserLibraryDisplayPreferences(userId, orderedViews, displayOrder)
      setMessage('媒体库显示设置已保存')
      onSaved?.()
    } catch (reason) {
      setError(reason instanceof Error ? reason.message : '保存失败')
    } finally {
      setSaving(false)
    }
  }

  if (loading) return <div className="text-muted">加载媒体库...</div>

  return (
    <div>
      <p className="text-muted text-sm" style={{ marginTop: 0, lineHeight: 1.6 }}>
        勾选决定哪些已授权媒体库显示；已勾选条目的相对顺序即客户端和首页的显示顺序。取消勾选不会丢失原有位置。此设置不会授予额外访问权限。
      </p>
      {error && <div className="alert alert-error mb-3">{error}</div>}
      {message && <div className="alert alert-success mb-3">{message}</div>}
      {libraries.length === 0 ? <div className="text-muted text-sm">没有可配置的媒体库</div> : (
        <div style={{ display: 'grid', gap: 7 }}>
          {displayLibraries.map(library => {
            const id = libraryKey(library)
            const index = orderedViews.indexOf(id)
            const enabled = index >= 0
            return (
              <div key={id} className="list-item" style={{ padding: '8px 10px', gap: 10 }}>
                <input type="checkbox" checked={enabled} onChange={event => toggleLibrary(id, event.target.checked)} />
                <span style={{ flex: 1, minWidth: 0 }}>{library.Name}</span>
                <span className="text-muted text-sm">{library.CollectionType || 'mixed'}</span>
                <button type="button" className="icon-btn" title="上移" disabled={!enabled || index === 0} onClick={() => move(id, -1)}><ChevronUp size={16} /></button>
                <button type="button" className="icon-btn" title="下移" disabled={!enabled || index === orderedViews.length - 1} onClick={() => move(id, 1)}><ChevronDown size={16} /></button>
              </div>
            )
          })}
        </div>
      )}
      <div className="flex justify-end mt-4">
        <button type="button" className="btn-primary" disabled={saving} onClick={() => void save()}>{saving ? '保存中...' : '保存媒体库显示设置'}</button>
      </div>
    </div>
  )
}
