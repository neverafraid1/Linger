import { useCallback, useEffect, useRef, useState } from 'react'
import { Plus } from 'lucide-react'
import { api, BaseItem, imageUrl } from '../api'
import MediaPickerModal from '../components/MediaPickerModal'
import SafeImage from '../components/SafeImage'

const PAGE_SIZE = 50

export default function CollectionsPage() {
  const [collections, setCollections] = useState<BaseItem[]>([])
  const [selected, setSelected] = useState<BaseItem | null>(null)
  const [items, setItems] = useState<BaseItem[]>([])
  const [collectionTotal, setCollectionTotal] = useState(0)
  const [collectionPage, setCollectionPage] = useState(0)
  const [itemTotal, setItemTotal] = useState(0)
  const [itemPage, setItemPage] = useState(0)
  const [loading, setLoading] = useState(true)
  const [itemsLoading, setItemsLoading] = useState(false)
  const [showAddItems, setShowAddItems] = useState(false)
  const [error, setError] = useState('')
  const itemRequest = useRef(0)

  const load = useCallback((page = 0) => {
    setLoading(true); setError('')
    api.getCollections(page * PAGE_SIZE, PAGE_SIZE).then(result => {
      setCollections(result.Items || [])
      setCollectionTotal(result.TotalRecordCount || 0)
      setCollectionPage(page)
    }).catch(error => setError(error instanceof Error ? error.message : '读取合集失败')).finally(() => setLoading(false))
  }, [])
  useEffect(() => { load() }, [load])

  function open(collection: BaseItem, page = 0) {
    const request = ++itemRequest.current
    setSelected(collection); setItems([]); setItemsLoading(true); setError('')
    api.getCollectionItems(collection.Id, page * PAGE_SIZE, PAGE_SIZE)
      .then(result => { if (request === itemRequest.current) { setItems(result.Items || []); setItemTotal(result.TotalRecordCount || 0); setItemPage(page) } })
      .catch(error => { if (request === itemRequest.current) setError(error instanceof Error ? error.message : '读取合集内容失败') })
      .finally(() => { if (request === itemRequest.current) setItemsLoading(false) })
  }

  async function remove(item: BaseItem) {
    if (!selected) return
    try {
      await api.removeCollectionItems(selected.Id, [item.Id])
      const nextPage = items.length === 1 && itemPage > 0 ? itemPage - 1 : itemPage
      open(selected, nextPage)
    }
    catch (error) { setError(error instanceof Error ? error.message : '移除失败') }
  }

  async function removeCollection(collection: BaseItem) {
    if (!window.confirm(`删除合集“${collection.Name}”？媒体文件不会被删除。`)) return
    try {
      await api.deleteCollection(collection.Id)
      if (selected?.Id === collection.Id) { itemRequest.current += 1; setSelected(null); setItems([]); setItemTotal(0); setItemsLoading(false) }
      const nextPage = collections.length === 1 && collectionPage > 0 ? collectionPage - 1 : collectionPage
      load(nextPage)
    }
    catch (error) { setError(error instanceof Error ? error.message : '删除失败') }
  }

  async function addItems(itemIds: string[]) {
    if (!selected) return
    await api.addCollectionItems(selected.Id, itemIds)
    open(selected, itemPage)
    load(collectionPage)
  }

  const collectionPages = Math.ceil(collectionTotal / PAGE_SIZE)
  const itemPages = Math.ceil(itemTotal / PAGE_SIZE)

  return <div>
    <div className="flex items-center justify-between mb-6"><div className="flex items-center gap-3"><h1 className="page-title" style={{ marginBottom: 0 }}>合集</h1><span className="badge badge-gray">{collectionTotal}</span></div><button className="btn-ghost" onClick={() => load(collectionPage)}>刷新</button></div>
    {error && <div className="alert alert-error">{error}</div>}
    <div style={{ display: 'grid', gridTemplateColumns: 'minmax(240px, 360px) minmax(0, 1fr)', gap: 16 }}>
      <div><div className="card-flat" style={{ border: '1px solid var(--border)' }}>{loading ? <div className="text-muted" style={{ padding: 16 }}>加载中...</div> : collections.length === 0 ? <div className="empty-state"><div className="empty-state-title">暂无合集</div></div> : collections.map(collection => <div key={collection.Id} className="list-item" style={{ cursor: 'pointer', background: selected?.Id === collection.Id ? 'var(--accent-bg)' : undefined }} onClick={() => open(collection)}><div style={{ fontSize: 20 }}>▣</div><div style={{ flex: 1, minWidth: 0 }}><div className="list-item-primary truncate">{collection.Name}</div>{typeof collection.ChildCount === 'number' && <div className="list-item-secondary">{collection.ChildCount} 项</div>}</div><button className="icon-btn danger" title="删除合集" onClick={event => { event.stopPropagation(); void removeCollection(collection) }}>×</button></div>)}</div>{collectionPages > 1 && <div className="flex items-center justify-between mt-3"><button className="btn-ghost" disabled={collectionPage === 0 || loading} onClick={() => load(collectionPage - 1)}>←</button><span className="text-muted text-sm">{collectionPage + 1} / {collectionPages}</span><button className="btn-ghost" disabled={collectionPage >= collectionPages - 1 || loading} onClick={() => load(collectionPage + 1)}>→</button></div>}</div>
      <div>{!selected ? <div className="empty-state"><div className="empty-state-title">选择一个合集</div></div> : <><div className="flex justify-between items-center mb-4"><div className="flex items-center gap-2"><h2 style={{ fontSize: 16 }}>{selected.Name}</h2><span className="badge badge-gray">{itemTotal} 项</span></div><button className="btn-ghost" onClick={() => setShowAddItems(true)} disabled={itemsLoading}><Plus size={15} />添加媒体</button></div>{itemsLoading ? <div className="text-muted">加载中...</div> : items.length === 0 ? <div className="empty-state"><div className="empty-state-title">合集为空</div><button className="btn-ghost" style={{ marginTop: 12 }} onClick={() => setShowAddItems(true)}><Plus size={15} />添加媒体</button></div> : <><div className="card-flat" style={{ border: '1px solid var(--border)' }}>{items.map(item => <div key={item.Id} className="list-item"><SafeImage src={item.ImageTags?.Primary ? imageUrl(`/Items/${item.Id}/Images/Primary?maxHeight=48`) : null} alt="" style={{ width: 32, height: 48, objectFit: 'cover' }} fallback={<div style={{ width: 32, height: 48, background: 'var(--bg3)' }} />} /><div style={{ flex: 1, minWidth: 0 }}><div className="list-item-primary truncate">{item.Name}</div><div className="list-item-secondary">{item.Type}</div></div><button className="icon-btn danger" title="从合集移除" onClick={() => void remove(item)}>×</button></div>)}</div>{itemPages > 1 && <div className="flex items-center justify-between mt-3"><button className="btn-ghost" disabled={itemPage === 0 || itemsLoading} onClick={() => open(selected, itemPage - 1)}>← 上一页</button><span className="text-muted text-sm">第 {itemPage + 1} / {itemPages} 页</span><button className="btn-ghost" disabled={itemPage >= itemPages - 1 || itemsLoading} onClick={() => open(selected, itemPage + 1)}>下一页 →</button></div>}</>}</>}</div>
    </div>
    {showAddItems && selected && <MediaPickerModal title={`添加到“${selected.Name}”`} excludeIds={items.map(item => item.Id)} submitLabel="添加到合集" onClose={() => setShowAddItems(false)} onSubmit={addItems} />}
  </div>
}
