import { useEffect, useState, useCallback, useRef } from 'react'
import { Plus } from 'lucide-react'
import { api, imageUrl, type BaseItem, type Playlist } from '../api'
import MediaPickerModal from '../components/MediaPickerModal'
import SafeImage from '../components/SafeImage'

type PlaylistItem = BaseItem
const PAGE_SIZE = 50

function formatRuntime(ticks?: number): string {
  if (!ticks) return ''
  const mins = Math.round(ticks / 600_000_000)
  if (mins < 60) return `${mins}分钟`
  return `${Math.floor(mins / 60)}小时${mins % 60 ? ` ${mins % 60}分钟` : ''}`
}

export default function PlaylistsPage() {
  const [playlists, setPlaylists] = useState<Playlist[]>([])
  const [playlistTotal, setPlaylistTotal] = useState(0)
  const [playlistPage, setPlaylistPage] = useState(0)
  const [loading, setLoading] = useState(true)
  const [selectedId, setSelectedId] = useState<string | null>(null)
  const [items, setItems] = useState<PlaylistItem[]>([])
  const [itemTotal, setItemTotal] = useState(0)
  const [itemPage, setItemPage] = useState(0)
  const [itemsLoading, setItemsLoading] = useState(false)
  const [showCreate, setShowCreate] = useState(false)
  const [showAddItems, setShowAddItems] = useState(false)
  const [newName, setNewName] = useState('')
  const [creating, setCreating] = useState(false)
  const [confirmDelete, setConfirmDelete] = useState<Playlist | null>(null)
  const [error, setError] = useState('')
  const itemRequest = useRef(0)

  const loadPlaylists = useCallback((page = 0) => {
    setLoading(true)
    setError('')
    api.getPlaylists(page * PAGE_SIZE, PAGE_SIZE)
      .then(result => {
        setPlaylists(result.Items || [])
        setPlaylistTotal(result.TotalRecordCount || 0)
        setPlaylistPage(page)
      })
      .catch(error => setError(error instanceof Error ? error.message : '读取播放列表失败'))
      .finally(() => setLoading(false))
  }, [])

  useEffect(() => { loadPlaylists() }, [loadPlaylists])

  function loadItems(id: string, page = 0) {
    const request = ++itemRequest.current
    setSelectedId(id)
    setItemsLoading(true)
    setError('')
    api.getPlaylistItems(id, page * PAGE_SIZE, PAGE_SIZE)
      .then(result => { if (request === itemRequest.current) { setItems(result.Items || []); setItemTotal(result.TotalRecordCount || 0); setItemPage(page) } })
      .catch(error => { if (request === itemRequest.current) setError(error instanceof Error ? error.message : '读取播放列表内容失败') })
      .finally(() => { if (request === itemRequest.current) setItemsLoading(false) })
  }

  async function handleCreate() {
    if (!newName.trim()) return
    setCreating(true)
    try {
      await api.createPlaylist(newName.trim())
      setNewName('')
      setShowCreate(false)
      loadPlaylists(playlistPage)
    } catch (error) { setError(error instanceof Error ? error.message : '创建播放列表失败') }
    finally { setCreating(false) }
  }

  async function handleDelete(pl: Playlist) {
    try {
      await api.deletePlaylist(pl.Id)
      if (selectedId === pl.Id) { setSelectedId(null); setItems([]); setItemTotal(0) }
      const nextPage = playlists.length === 1 && playlistPage > 0 ? playlistPage - 1 : playlistPage
      loadPlaylists(nextPage)
      setConfirmDelete(null)
    } catch (error) { setError(error instanceof Error ? error.message : '删除播放列表失败') }
  }

  async function handleRemoveItem(item: PlaylistItem) {
    if (!selectedId) return
    try {
      if (!item.PlaylistItemId) throw new Error('播放列表条目缺少 PlaylistItemId')
      await api.removePlaylistItems(selectedId, [item.PlaylistItemId])
      const nextPage = items.length === 1 && itemPage > 0 ? itemPage - 1 : itemPage
      loadItems(selectedId, nextPage)
    } catch (error) { setError(error instanceof Error ? error.message : '移除项目失败') }
  }

  async function handleAddItems(itemIds: string[]) {
    if (!selectedId) return
    await api.addPlaylistItems(selectedId, itemIds)
    loadItems(selectedId, itemPage)
  }

  const selected = playlists.find(p => p.Id === selectedId)
  const playlistPages = Math.ceil(playlistTotal / PAGE_SIZE)
  const itemPages = Math.ceil(itemTotal / PAGE_SIZE)

  return (
    <div>
      <div className="flex items-center justify-between mb-6">
        <div className="flex items-center gap-3">
          <h1 className="page-title" style={{ marginBottom: 0 }}>播放列表</h1>
          <span className="badge badge-gray">{playlistTotal}</span>
        </div>
        <button className="btn-primary" style={{ padding: '7px 14px', fontSize: 13 }} onClick={() => setShowCreate(true)}>
          + 新建播放列表
        </button>
      </div>

      {error && <div className="alert alert-error mb-4">{error}</div>}

      <div style={{ display: 'grid', gridTemplateColumns: '280px 1fr', gap: 16, alignItems: 'start' }}>
        {/* 左侧列表 */}
        <div><div className="card-flat" style={{ border: '1px solid var(--border)' }}>
          {loading ? (
            <div className="text-muted" style={{ padding: 16 }}>加载中...</div>
          ) : playlists.length === 0 ? (
            <div className="empty-state" style={{ padding: 40 }}>
              <div className="empty-state-icon">🎵</div>
              <div className="empty-state-title">暂无播放列表</div>
            </div>
          ) : (
            playlists.map(pl => (
              <div
                key={pl.Id}
                className="list-item"
                style={{
                  cursor: 'pointer',
                  background: selectedId === pl.Id ? 'var(--accent-bg)' : undefined,
                  borderLeft: selectedId === pl.Id ? '3px solid var(--accent)' : '3px solid transparent',
                }}
                onClick={() => loadItems(pl.Id, 0)}
              >
                <div style={{ fontSize: 20 }}>🎵</div>
                <div style={{ flex: 1, minWidth: 0 }}>
                  <div className="list-item-primary truncate">{pl.Name}</div>
                  <div className="list-item-secondary">{pl.MediaType || 'Video'}</div>
                </div>
                <button
                  className="icon-btn danger"
                  onClick={e => { e.stopPropagation(); setConfirmDelete(pl) }}
                  title="删除"
                >
                  🗑
                </button>
              </div>
            ))
          )}
        </div>{playlistPages > 1 && <div className="flex items-center justify-between mt-3"><button className="btn-ghost" disabled={playlistPage === 0 || loading} onClick={() => loadPlaylists(playlistPage - 1)}>←</button><span className="text-muted text-sm">{playlistPage + 1} / {playlistPages}</span><button className="btn-ghost" disabled={playlistPage >= playlistPages - 1 || loading} onClick={() => loadPlaylists(playlistPage + 1)}>→</button></div>}</div>

        {/* 右侧内容 */}
        <div>
          {!selectedId ? (
            <div className="empty-state">
              <div className="empty-state-icon">👈</div>
              <div className="empty-state-title">选择一个播放列表</div>
              <div className="empty-state-desc">点击左侧播放列表查看内容</div>
            </div>
          ) : (
            <div>
              <div className="flex items-center justify-between mb-4">
                <div className="flex items-center gap-2">
                  <h2 style={{ fontSize: 16, fontWeight: 600 }}>{selected?.Name}</h2>
                  <span className="badge badge-gray">{itemTotal} 项</span>
                </div>
                <button className="btn-ghost" onClick={() => setShowAddItems(true)} disabled={itemsLoading}><Plus size={15} />添加媒体</button>
              </div>
              {itemsLoading ? (
                <div className="text-muted">加载中...</div>
              ) : items.length === 0 ? (
                <div className="empty-state">
                  <div className="empty-state-icon">📭</div>
                  <div className="empty-state-title">播放列表为空</div>
                  <button className="btn-ghost" style={{ marginTop: 12 }} onClick={() => setShowAddItems(true)}><Plus size={15} />添加媒体</button>
                </div>
              ) : (
                <><div className="card-flat" style={{ border: '1px solid var(--border)' }}>
                  {items.map((item, idx) => (
                    <div key={item.PlaylistItemId || item.Id} className="list-item">
                      <div className="text-muted" style={{ width: 28, textAlign: 'right', fontSize: 12, flexShrink: 0 }}>
                        {itemPage * PAGE_SIZE + idx + 1}
                      </div>
                      <SafeImage
                        src={item.ImageTags?.Primary ? imageUrl(`/Items/${item.Id}/Images/Primary?maxHeight=40&quality=80`) : null}
                        alt={item.Name}
                        style={{ width: 28, height: 40, objectFit: 'cover', borderRadius: 2, flexShrink: 0 }}
                        fallback={<div style={{ width: 28, height: 40, background: 'var(--bg3)', borderRadius: 2, flexShrink: 0, display: 'flex', alignItems: 'center', justifyContent: 'center', fontSize: 14 }}>🎬</div>}
                      />
                      <div style={{ flex: 1, minWidth: 0 }}><div className="list-item-primary truncate">{item.SeriesName ? `${item.SeriesName} · ` : ''}{item.Name}</div><div className="list-item-secondary">{item.Type}{item.RunTimeTicks && ` · ${formatRuntime(item.RunTimeTicks)}`}</div></div>
                      <button className="icon-btn danger" title="从列表移除" onClick={() => handleRemoveItem(item)}>✕</button>
                    </div>
                  ))}
                </div>{itemPages > 1 && <div className="flex items-center justify-between mt-3"><button className="btn-ghost" disabled={itemPage === 0 || itemsLoading} onClick={() => selectedId && loadItems(selectedId, itemPage - 1)}>← 上一页</button><span className="text-muted text-sm">第 {itemPage + 1} / {itemPages} 页</span><button className="btn-ghost" disabled={itemPage >= itemPages - 1 || itemsLoading} onClick={() => selectedId && loadItems(selectedId, itemPage + 1)}>下一页 →</button></div>}</>
              )}
            </div>
          )}
        </div>
      </div>

      {/* 新建弹窗 */}
      {showCreate && (
        <div className="modal-overlay" onClick={() => setShowCreate(false)}>
          <div className="modal" onClick={e => e.stopPropagation()}>
            <h3>新建播放列表</h3>
            <div className="form-group" style={{ marginTop: 16 }}>
              <label>名称</label>
              <input
                value={newName}
                onChange={e => setNewName(e.target.value)}
                placeholder="播放列表名称"
                autoFocus
                onKeyDown={e => e.key === 'Enter' && handleCreate()}
              />
            </div>
            <div className="modal-actions">
              <button className="btn-ghost" onClick={() => setShowCreate(false)}>取消</button>
              <button className="btn-primary" disabled={creating || !newName.trim()} onClick={handleCreate}>
                {creating ? '创建中...' : '创建'}
              </button>
            </div>
          </div>
        </div>
      )}

      {showAddItems && selectedId && (
        <MediaPickerModal
          title={`添加到“${selected?.Name || '播放列表'}”`}
          excludeIds={items.map(item => item.Id)}
          submitLabel="添加到播放列表"
          onClose={() => setShowAddItems(false)}
          onSubmit={handleAddItems}
        />
      )}

      {/* 删除确认 */}
      {confirmDelete && (
        <div className="modal-overlay" onClick={() => setConfirmDelete(null)}>
          <div className="modal" onClick={e => e.stopPropagation()}>
            <h3>删除播放列表</h3>
            <p className="text-muted" style={{ fontSize: 14, lineHeight: 1.6, marginTop: 8 }}>
              确定要删除播放列表 <strong>{confirmDelete.Name}</strong> 吗？
            </p>
            <div className="modal-actions">
              <button className="btn-ghost" onClick={() => setConfirmDelete(null)}>取消</button>
              <button className="btn-danger" onClick={() => handleDelete(confirmDelete)}>删除</button>
            </div>
          </div>
        </div>
      )}
    </div>
  )
}
