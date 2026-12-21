import { useCallback, useEffect, useMemo, useRef, useState } from 'react'
import { Check, LoaderCircle, Search } from 'lucide-react'
import { api, imageUrl, type BaseItem } from '../api'
import SafeImage from './SafeImage'

type MediaPickerModalProps = {
  title: string
  excludeIds: string[]
  submitLabel: string
  onClose: () => void
  onSubmit: (itemIds: string[]) => Promise<void>
}

const PAGE_SIZE = 50

function itemSubtitle(item: BaseItem): string {
  const parts = [item.Type]
  if (item.SeriesName) parts.push(item.SeriesName)
  if (item.ProductionYear) parts.push(String(item.ProductionYear))
  return parts.join(' · ')
}

export default function MediaPickerModal({ title, excludeIds, submitLabel, onClose, onSubmit }: MediaPickerModalProps) {
  const [query, setQuery] = useState('')
  const [items, setItems] = useState<BaseItem[]>([])
  const [selectedIds, setSelectedIds] = useState<string[]>([])
  const [loading, setLoading] = useState(true)
  const [saving, setSaving] = useState(false)
  const [error, setError] = useState('')
  const [page, setPage] = useState(0)
  const [total, setTotal] = useState(0)
  const requestSequence = useRef(0)
  const excluded = useMemo(() => new Set(excludeIds), [excludeIds])

  const load = useCallback(async (searchTerm: string, pageNumber = 0) => {
    const request = ++requestSequence.current
    setLoading(true)
    setError('')
    try {
      const result = await api.getItems({
        Recursive: true,
        IncludeItemTypes: 'Movie,Series,Episode',
        SearchTerm: searchTerm.trim() || undefined,
        SortBy: 'SortName',
        SortOrder: 'Ascending',
        Fields: 'PrimaryImageAspectRatio,SeriesName',
        StartIndex: pageNumber * PAGE_SIZE,
        Limit: PAGE_SIZE,
      })
      if (request !== requestSequence.current) return
      setItems((result.Items || []).filter(item => !excluded.has(item.Id)))
      setSelectedIds(current => current.filter(id => !excluded.has(id)))
      setPage(pageNumber)
      setTotal(result.TotalRecordCount || 0)
    } catch (requestError) {
      if (request === requestSequence.current) setError(requestError instanceof Error ? requestError.message : '读取媒体失败')
    } finally {
      if (request === requestSequence.current) setLoading(false)
    }
  }, [excluded])

  useEffect(() => { void load('') }, [load])

  function toggle(id: string) {
    setSelectedIds(current => current.includes(id) ? current.filter(value => value !== id) : [...current, id])
  }

  async function submit() {
    if (selectedIds.length === 0) return
    setSaving(true)
    setError('')
    try {
      await onSubmit(selectedIds)
      onClose()
    } catch (requestError) {
      setError(requestError instanceof Error ? requestError.message : '保存失败')
    } finally {
      setSaving(false)
    }
  }

  const totalPages = Math.ceil(total / PAGE_SIZE)

  return (
    <div className="modal-overlay" onClick={() => !saving && onClose()}>
      <div className="modal" style={{ width: 700, maxWidth: '96vw', maxHeight: '90vh', overflow: 'auto' }} onClick={event => event.stopPropagation()}>
        <h3>{title}</h3>
        <form onSubmit={event => { event.preventDefault(); void load(query, 0) }} className="flex gap-2" style={{ marginBottom: 14 }}>
          <div className="form-group" style={{ flex: 1, margin: 0 }}>
            <input aria-label="搜索要添加的媒体" value={query} onChange={event => setQuery(event.target.value)} placeholder="搜索电影、剧集或单集" autoFocus disabled={saving} />
          </div>
          <button type="submit" className="icon-btn" title="搜索" aria-label="搜索" disabled={loading || saving}><Search size={18} /></button>
        </form>
        {error && <div className="alert alert-error">{error}</div>}
        <div style={{ border: '1px solid var(--border)', maxHeight: 430, overflow: 'auto' }}>
          {loading ? <div className="text-muted" style={{ padding: 18 }}>加载中...</div> : items.length === 0 ? <div className="empty-state compact"><div className="empty-state-title">没有可添加的媒体</div></div> : items.map(item => {
            const selected = selectedIds.includes(item.Id)
            return (
              <label key={item.Id} className="list-item" style={{ cursor: saving ? 'default' : 'pointer', background: selected ? 'var(--accent-bg)' : undefined }}>
                <input type="checkbox" checked={selected} onChange={() => toggle(item.Id)} disabled={saving} />
                <SafeImage
                  src={item.ImageTags?.Primary ? imageUrl(`/Items/${item.Id}/Images/Primary?maxHeight=56&quality=80`) : null}
                  alt=""
                  style={{ width: 38, height: 56, objectFit: 'cover', borderRadius: 3, flexShrink: 0 }}
                  fallback={<div style={{ width: 38, height: 56, background: 'var(--bg3)', borderRadius: 3, flexShrink: 0 }} />}
                />
                <span style={{ minWidth: 0, flex: 1 }}>
                  <span className="list-item-primary truncate">{item.SeriesName ? `${item.SeriesName} · ${item.Name}` : item.Name}</span>
                  <span className="list-item-secondary">{itemSubtitle(item)}</span>
                </span>
                {selected && <Check size={17} color="var(--accent)" />}
              </label>
            )
          })}
        </div>
        {totalPages > 1 && <div className="flex gap-2 items-center justify-between" style={{ marginTop: 10 }}><button type="button" className="btn-ghost" disabled={page === 0 || loading || saving} onClick={() => void load(query, page - 1)}>← 上一页</button><span className="text-muted text-sm">第 {page + 1} / {totalPages} 页</span><button type="button" className="btn-ghost" disabled={page >= totalPages - 1 || loading || saving} onClick={() => void load(query, page + 1)}>下一页 →</button></div>}
        <div className="modal-actions">
          <span className="text-muted text-sm" style={{ marginRight: 'auto' }}>已选择 {selectedIds.length} 项</span>
          <button type="button" className="btn-ghost" disabled={saving} onClick={onClose}>取消</button>
          <button type="button" className="btn-primary" disabled={saving || selectedIds.length === 0} onClick={() => void submit()}>
            {saving ? <LoaderCircle size={16} className="spin" /> : <Check size={16} />}{submitLabel}
          </button>
        </div>
      </div>
    </div>
  )
}
