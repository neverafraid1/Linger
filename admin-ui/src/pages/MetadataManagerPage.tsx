import { ChangeEvent, useCallback, useEffect, useMemo, useRef, useState } from 'react'
import { api, BaseItem, Library, imageUrl } from '../api'
import SafeImage from '../components/SafeImage'
import { forEachWithConcurrency } from '../concurrency'

type ImageEntry = { ImageType: string; ImageIndex?: number; Width?: number; Height?: number }
type RemoteImage = { Url: string; ThumbnailUrl?: string; Type: string; ProviderName?: string; Width?: number; Height?: number; Language?: string }

const VIDEO_TYPES = [
  ['Movie', '电影'],
  ['Series', '剧集'],
  ['Season', '季'],
  ['Episode', '单集'],
]
const PAGE_SIZE = 100

function splitList(value: string) {
  return value.split(',').map(part => part.trim()).filter(Boolean)
}

function joinNames(value: unknown): string {
  if (!Array.isArray(value)) return ''
  return value.map(entry => typeof entry === 'string' ? entry : String((entry as { Name?: string }).Name || '')).filter(Boolean).join(', ')
}

function imageTypeLabel(type: string) {
  return ({ Primary: '主图', Backdrop: '背景图', Thumb: '缩略图', Logo: 'Logo', Banner: '横幅', Disc: '光盘图' } as Record<string, string>)[type] || type
}

function itemRecord(item: BaseItem): Record<string, unknown> {
  return item as unknown as Record<string, unknown>
}

function itemIsLocked(item: BaseItem) {
  const record = itemRecord(item)
  const lockedFields = record.LockedFields
  return record.LockData === true || (Array.isArray(lockedFields) && lockedFields.length > 0)
}

function ItemEditor({ itemId, onClose, onSaved }: { itemId: string; onClose: () => void; onSaved: () => void }) {
  const [item, setItem] = useState<BaseItem | null>(null)
  const [saving, setSaving] = useState(false)
  const [loading, setLoading] = useState(true)
  const [message, setMessage] = useState('')
  const [images, setImages] = useState<ImageEntry[]>([])
  const [remoteImages, setRemoteImages] = useState<RemoteImage[]>([])
  const [imageType, setImageType] = useState('Primary')
  const [tab, setTab] = useState<'metadata' | 'images'>('metadata')

  const load = useCallback(async () => {
    setLoading(true)
    try {
      const [detail, localImages] = await Promise.all([
        api.getItem(itemId, 'Overview,ProviderIds,Genres,Studios,People,Tags,LockedFields,LockData,CommunityRating,OfficialRating,PremiereDate,ProductionYear,Tagline'),
        api.getItemImages(itemId),
      ])
      setItem(detail)
      setImages(localImages)
    } catch (error) {
      setMessage(error instanceof Error ? error.message : '读取媒体信息失败')
    } finally {
      setLoading(false)
    }
  }, [itemId])

  useEffect(() => { void load() }, [load])

  async function save() {
    if (!item) return
    setSaving(true); setMessage('')
    try {
      await api.updateItemMetadata(item.Id, item as BaseItem & Record<string, unknown>)
      const lockData = itemRecord(item).LockData
      if (typeof lockData === 'boolean') await api.setItemLock(item.Id, lockData)
      setMessage('已保存')
      onSaved()
    } catch (error) {
      setMessage(error instanceof Error ? error.message : '保存失败')
    } finally { setSaving(false) }
  }

  async function refreshImages() {
    try {
      const result = await api.getRemoteImages(itemId, imageType)
      setRemoteImages(result.Images || [])
    } catch (error) {
      setMessage(error instanceof Error ? error.message : '未能读取远程图片')
    }
  }

  async function uploadImage(event: ChangeEvent<HTMLInputElement>) {
    const file = event.target.files?.[0]
    if (!file) return
    try {
      await api.uploadItemImage(itemId, imageType, file)
      setImages(await api.getItemImages(itemId))
      onSaved()
    } catch (error) {
      setMessage(error instanceof Error ? error.message : '上传图片失败')
    } finally { event.target.value = '' }
  }

  async function deleteImage(entry: ImageEntry) {
    try {
      await api.deleteItemImage(itemId, entry.ImageType, entry.ImageIndex)
      setImages(await api.getItemImages(itemId))
      onSaved()
    } catch (error) {
      setMessage(error instanceof Error ? error.message : '删除图片失败')
    }
  }

  async function applyRemote(image: RemoteImage) {
    try {
      await api.downloadRemoteImage(itemId, image.Url, image.Type || imageType, image.ProviderName)
      setImages(await api.getItemImages(itemId))
      onSaved()
    } catch (error) {
      setMessage(error instanceof Error ? error.message : '下载远程图片失败')
    }
  }

  if (loading) return <div className="modal-overlay"><div className="modal">读取中...</div></div>
  if (!item) return <div className="modal-overlay"><div className="modal"><p className="error-msg">{message || '媒体不存在'}</p><div className="modal-actions"><button className="btn-ghost" onClick={onClose}>关闭</button></div></div></div>

  const update = (key: string, value: unknown) => setItem(current => current ? { ...current, [key]: value } : current)
  const record = itemRecord(item)
  return (
    <div className="modal-overlay" onClick={onClose}>
      <div className="modal" style={{ width: 900, maxWidth: '96vw', maxHeight: '92vh', overflow: 'auto', padding: 0 }} onClick={event => event.stopPropagation()}>
        <div style={{ padding: '18px 22px 0', borderBottom: '1px solid var(--border)' }}>
          <div className="flex items-center gap-3 mb-4">
            <h3 style={{ margin: 0, flex: 1 }}>{item.Name}</h3>
            <button className="icon-btn" title="关闭" onClick={onClose}>×</button>
          </div>
          <div className="tabs">
            <button className={`tab-btn ${tab === 'metadata' ? 'active' : ''}`} onClick={() => setTab('metadata')}>元数据</button>
            <button className={`tab-btn ${tab === 'images' ? 'active' : ''}`} onClick={() => setTab('images')}>图片</button>
          </div>
        </div>
        <div style={{ padding: 22 }}>
          {message && <div className="alert alert-info">{message}</div>}
          {tab === 'metadata' && (
            <div style={{ display: 'grid', gridTemplateColumns: '1fr 1fr', gap: 18 }}>
              <div className="form-group"><label>标题</label><input value={item.Name || ''} onChange={event => update('Name', event.target.value)} /></div>
              <div className="form-group"><label>原始标题</label><input value={record.OriginalTitle as string || ''} onChange={event => update('OriginalTitle', event.target.value)} /></div>
              <div className="form-group"><label>排序标题</label><input value={record.SortName as string || ''} onChange={event => update('SortName', event.target.value)} /></div>
              <div className="form-group"><label>年份</label><input type="number" value={item.ProductionYear || ''} onChange={event => update('ProductionYear', event.target.value ? Number(event.target.value) : null)} /></div>
              <div className="form-group"><label>社区评分</label><input type="number" step="0.1" value={item.CommunityRating || ''} onChange={event => update('CommunityRating', event.target.value ? Number(event.target.value) : null)} /></div>
              <div className="form-group"><label>分级</label><input value={item.OfficialRating || ''} onChange={event => update('OfficialRating', event.target.value)} /></div>
              <div className="form-group" style={{ gridColumn: '1 / -1' }}><label>标语</label><input value={item.Tagline || item.TagLine || ''} onChange={event => update('Tagline', event.target.value)} /></div>
              <div className="form-group" style={{ gridColumn: '1 / -1' }}><label>简介</label><textarea value={item.Overview || ''} onChange={event => update('Overview', event.target.value)} /></div>
              <div className="form-group"><label>类型</label><input defaultValue={joinNames(item.Genres)} onBlur={event => update('Genres', splitList(event.target.value))} /></div>
              <div className="form-group"><label>标签</label><input defaultValue={joinNames(record.Tags)} onBlur={event => update('Tags', splitList(event.target.value))} /></div>
              <div className="form-group" style={{ gridColumn: '1 / -1' }}><label>Provider IDs (JSON)</label><textarea style={{ minHeight: 92, fontFamily: 'monospace' }} defaultValue={JSON.stringify(item.ProviderIds || {}, null, 2)} onBlur={event => { try { update('ProviderIds', JSON.parse(event.target.value || '{}')) } catch { setMessage('Provider IDs 必须是 JSON 对象') } }} /></div>
              <label style={{ display: 'flex', alignItems: 'center', gap: 8, gridColumn: '1 / -1' }}><input type="checkbox" checked={itemIsLocked(item)} onChange={event => update('LockData', event.target.checked)} /> 锁定此项目，阻止后续元数据刷新覆盖</label>
            </div>
          )}
          {tab === 'images' && (
            <div>
              <div className="flex gap-2 items-center mb-4" style={{ flexWrap: 'wrap' }}>
                <select value={imageType} onChange={event => setImageType(event.target.value)} style={{ width: 150 }}>
                  {['Primary', 'Backdrop', 'Thumb', 'Logo', 'Banner'].map(type => <option key={type} value={type}>{imageTypeLabel(type)}</option>)}
                </select>
                <label className="btn-ghost" style={{ display: 'inline-flex', alignItems: 'center' }}>上传图片<input type="file" accept="image/*" style={{ display: 'none' }} onChange={uploadImage} /></label>
                <button className="btn-ghost" onClick={() => void refreshImages()}>查找远程图片</button>
              </div>
              <div style={{ display: 'grid', gridTemplateColumns: 'repeat(auto-fill, minmax(130px, 1fr))', gap: 12 }}>
                {images.filter(entry => entry.ImageType === imageType).map(entry => (
                  <div key={`${entry.ImageType}-${entry.ImageIndex}`} className="card" style={{ padding: 8 }}>
                    <SafeImage src={imageUrl(`/Items/${itemId}/Images/${entry.ImageType}/${entry.ImageIndex ?? 0}`)} alt={imageTypeLabel(entry.ImageType)} style={{ width: '100%', height: 160, objectFit: 'cover', borderRadius: 3 }} fallback={<div style={{ height: 160, background: 'var(--bg3)' }} />} />
                    <button className="btn-text" style={{ color: 'var(--danger)', marginTop: 5 }} onClick={() => void deleteImage(entry)}>删除</button>
                  </div>
                ))}
                {remoteImages.map(image => (
                  <div key={image.Url} className="card" style={{ padding: 8 }}>
                    <SafeImage src={image.ThumbnailUrl || image.Url} alt={imageTypeLabel(image.Type)} style={{ width: '100%', height: 160, objectFit: 'cover', borderRadius: 3 }} fallback={<div style={{ height: 160, background: 'var(--bg3)' }} />} />
                    <button className="btn-text" style={{ marginTop: 5 }} onClick={() => void applyRemote(image)}>使用此图片</button>
                  </div>
                ))}
              </div>
            </div>
          )}
          <div className="modal-actions">
            <button className="btn-ghost" onClick={onClose}>取消</button>
            {tab === 'metadata' && <button className="btn-primary" disabled={saving} onClick={() => void save()}>{saving ? '保存中...' : '保存'}</button>}
          </div>
        </div>
      </div>
    </div>
  )
}

export default function MetadataManagerPage() {
  const [libraries, setLibraries] = useState<Library[]>([])
  const [libraryId, setLibraryId] = useState('')
  const [itemType, setItemType] = useState('')
  const [search, setSearch] = useState('')
  const [genre, setGenre] = useState('')
  const [studio, setStudio] = useState('')
  const [items, setItems] = useState<BaseItem[]>([])
  const [total, setTotal] = useState(0)
  const [page, setPage] = useState(0)
  const [selected, setSelected] = useState<Set<string>>(new Set())
  const [editingId, setEditingId] = useState<string | null>(null)
  const [loading, setLoading] = useState(true)
  const [busy, setBusy] = useState('')
  const [message, setMessage] = useState('')
  const loadRequest = useRef(0)

  const load = useCallback(async () => {
    const requestId = ++loadRequest.current
    setLoading(true)
    try {
      const result = await api.getItems({
        UserId: api.getCurrentUserId(),
        LibraryId: libraryId || undefined,
        IncludeItemTypes: itemType || undefined,
        SearchTerm: search || undefined,
        Genres: genre || undefined,
        Studios: studio || undefined,
        Recursive: true,
        SortBy: 'SortName',
        StartIndex: page * PAGE_SIZE,
        Limit: PAGE_SIZE,
        Fields: 'Overview,ProviderIds,Genres,Tags,LockedFields,LockData,CommunityRating,ProductionYear',
      })
      if (requestId === loadRequest.current) {
        setItems(result.Items || []); setTotal(result.TotalRecordCount || 0)
      }
    } catch (error) {
      if (requestId === loadRequest.current) setMessage(error instanceof Error ? error.message : '读取媒体失败')
    } finally {
      if (requestId === loadRequest.current) setLoading(false)
    }
  }, [libraryId, itemType, search, genre, studio, page])

  useEffect(() => {
    api.getLibraries()
      .then(result => setLibraries(result.Items || []))
      .catch(error => {
        setLibraries([])
        setMessage(error instanceof Error ? error.message : '读取媒体库失败')
      })
  }, [])
  useEffect(() => {
    setPage(0)
    setSelected(new Set())
  }, [libraryId, itemType, search, genre, studio])
  useEffect(() => { setSelected(new Set()) }, [page])
  useEffect(() => { const timer = window.setTimeout(() => { void load() }, 180); return () => window.clearTimeout(timer) }, [load])

  const selectedItems = useMemo(() => items.filter(item => selected.has(item.Id)), [items, selected])
  function toggle(id: string) { setSelected(current => { const next = new Set(current); if (next.has(id)) next.delete(id); else next.add(id); return next }) }

  async function bulkRefresh(replaceAll: boolean) {
    if (!selected.size) return
    setBusy('refresh'); setMessage('')
    try {
      await forEachWithConcurrency(selectedItems, 4, item => api.refreshItemMetadata(item.Id, replaceAll, item.Type === 'Series' || item.Type === 'Season'))
      setMessage(`${selected.size} 个项目的刷新请求已提交`)
    } catch (error) { setMessage(error instanceof Error ? error.message : '批量刷新失败') }
    finally { setBusy('') }
  }

  async function bulkLock(locked: boolean) {
    if (!selected.size) return
    setBusy('lock')
    try { await forEachWithConcurrency(selectedItems, 8, item => api.setItemLock(item.Id, locked)); setMessage(locked ? '已锁定所选项目' : '已解除所选项目的锁定') }
    catch (error) { setMessage(error instanceof Error ? error.message : '更新锁定状态失败') }
    finally { setBusy('') }
  }

  async function makeCollection() {
    if (!selected.size) return
    const name = window.prompt('合集名称')?.trim()
    if (!name) return
    setBusy('collection')
    try { await api.createCollection(name, Array.from(selected)); setMessage('合集已创建'); setSelected(new Set()) }
    catch (error) { setMessage(error instanceof Error ? error.message : '创建合集失败') }
    finally { setBusy('') }
  }

  const totalPages = Math.ceil(total / PAGE_SIZE)

  return (
    <div>
      <div className="flex items-center justify-between mb-6"><div className="flex items-center gap-3"><h1 className="page-title" style={{ marginBottom: 0 }}>元数据管理器</h1><span className="badge badge-gray">{total}</span></div><button className="btn-ghost" onClick={() => void load()}>刷新</button></div>
      <div className="card" style={{ padding: 14, marginBottom: 16, display: 'grid', gridTemplateColumns: 'repeat(auto-fit, minmax(150px, 1fr))', gap: 10 }}>
        <select value={libraryId} onChange={event => setLibraryId(event.target.value)}><option value="">全部媒体库</option>{libraries.map(library => <option key={library.Id} value={library.Id}>{library.Name}</option>)}</select>
        <select value={itemType} onChange={event => setItemType(event.target.value)}><option value="">全部类型</option>{VIDEO_TYPES.map(([value, label]) => <option key={value} value={value}>{label}</option>)}</select>
        <input value={search} onChange={event => setSearch(event.target.value)} placeholder="按标题、原始标题或路径搜索" />
        <input value={genre} onChange={event => setGenre(event.target.value)} placeholder="类型" />
        <input value={studio} onChange={event => setStudio(event.target.value)} placeholder="制片公司" />
      </div>
      {selected.size > 0 && <div className="alert alert-info" style={{ justifyContent: 'space-between', flexWrap: 'wrap' }}><span>已选择 {selected.size} 项</span><div className="flex gap-2" style={{ flexWrap: 'wrap' }}><button className="btn-ghost" disabled={!!busy} onClick={() => void bulkRefresh(false)}>刷新元数据</button><button className="btn-ghost" disabled={!!busy} onClick={() => void bulkRefresh(true)}>重新刮削</button><button className="btn-ghost" disabled={!!busy} onClick={() => void bulkLock(true)}>锁定</button><button className="btn-ghost" disabled={!!busy} onClick={() => void bulkLock(false)}>解锁</button><button className="btn-ghost" disabled={!!busy} onClick={() => void makeCollection()}>创建合集</button><button className="btn-text" onClick={() => setSelected(new Set())}>清除选择</button></div></div>}
      {message && <div className="alert alert-info">{message}</div>}
      <div className="card-flat" style={{ border: '1px solid var(--border)' }}>
        {loading ? <div className="text-muted" style={{ padding: 20 }}>加载中...</div> : items.length === 0 ? <div className="empty-state"><div className="empty-state-title">没有匹配的媒体</div></div> : <table className="table"><thead><tr><th><input type="checkbox" checked={items.length > 0 && selected.size === items.length} onChange={event => setSelected(event.target.checked ? new Set(items.map(item => item.Id)) : new Set())} /></th><th>媒体</th><th>类型</th><th>年份</th><th>TMDB / TVDB</th><th>状态</th></tr></thead><tbody>{items.map(item => <tr key={item.Id} style={{ cursor: 'pointer' }} onClick={() => setEditingId(item.Id)}><td onClick={event => event.stopPropagation()}><input type="checkbox" checked={selected.has(item.Id)} onChange={() => toggle(item.Id)} /></td><td><div className="flex items-center gap-2"><SafeImage src={item.ImageTags?.Primary ? imageUrl(`/Items/${item.Id}/Images/Primary?maxHeight=48`) : null} alt="" style={{ width: 32, height: 48, objectFit: 'cover', borderRadius: 2 }} fallback={<div style={{ width: 32, height: 48, background: 'var(--bg3)' }} />} /><div><div style={{ fontWeight: 500 }}>{item.Name}</div><div className="text-muted text-sm">{item.SeriesName || item.Overview?.slice(0, 70) || '-'}</div></div></div></td><td>{item.Type}</td><td>{item.ProductionYear || '-'}</td><td className="font-mono" style={{ fontSize: 11 }}>{item.ProviderIds?.Tmdb || item.ProviderIds?.Tvdb || '-'}</td><td>{itemIsLocked(item) ? <span className="badge badge-orange">已锁定</span> : <span className="text-muted">可更新</span>}</td></tr>)}</tbody></table>}
      </div>
      {totalPages > 1 && <div className="flex gap-2 items-center justify-between mt-4"><button className="btn-ghost" disabled={page === 0 || loading} onClick={() => setPage(current => current - 1)}>← 上一页</button><span className="text-muted text-sm">第 {page + 1} / {totalPages} 页</span><button className="btn-ghost" disabled={page >= totalPages - 1 || loading} onClick={() => setPage(current => current + 1)}>下一页 →</button></div>}
      {editingId && <ItemEditor itemId={editingId} onClose={() => setEditingId(null)} onSaved={() => void load()} />}
    </div>
  )
}
