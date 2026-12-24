import { useEffect, useState, useCallback, useRef, type FormEvent } from 'react'
import { Film, ListVideo, Plus, Trash2, X } from 'lucide-react'
import { api, type BaseItem, type Playlist } from '../api'
import { formatRuntime, itemImageUrl } from '../lib/format'
import MediaPickerModal from '../components/MediaPickerModal'
import SafeImage from '../components/SafeImage'
import { useFeedback } from '../components/Feedback'
import { Button } from '../components/ui/button'
import { Dialog, DialogContent, DialogFooter, DialogHeader, DialogTitle } from '../components/ui/dialog'
import { Field, Input } from '../components/ui/input'
import { AlertBanner, Badge, Card, EmptyState, LoadingState, PageHeader, Pagination } from '../components/ui/primitives'
import { getCachedView, setCachedView } from '../lib/viewCache'
import { cn } from '../lib/utils'

const PAGE_SIZE = 50
const PLAYLISTS_CACHE_KEY = 'page:playlists'

interface PlaylistsSnapshot {
  items: Playlist[]
  total: number
}

export default function PlaylistsPage() {
  const { confirm, toast } = useFeedback()
  const cached = getCachedView<PlaylistsSnapshot>(PLAYLISTS_CACHE_KEY)
  const [playlists, setPlaylists] = useState<Playlist[]>(() => cached?.items || [])
  const [playlistTotal, setPlaylistTotal] = useState(() => cached?.total || 0)
  const [playlistPage, setPlaylistPage] = useState(0)
  const [loading, setLoading] = useState(!cached)
  const [hasLoaded, setHasLoaded] = useState(Boolean(cached))
  const selectedIdRef = useRef<string | null>(null)
  const [selectedId, setSelectedId] = useState<string | null>(null)
  const [items, setItems] = useState<BaseItem[]>([])
  const [itemTotal, setItemTotal] = useState(0)
  const [itemPage, setItemPage] = useState(0)
  const [itemsLoading, setItemsLoading] = useState(false)
  const [showCreate, setShowCreate] = useState(false)
  const [showAddItems, setShowAddItems] = useState(false)
  const [newName, setNewName] = useState('')
  const [creating, setCreating] = useState(false)
  const [error, setError] = useState('')
  const itemRequest = useRef(0)

  const loadPlaylists = useCallback((page = 0) => {
    setLoading(true)
    setError('')
    api.getPlaylists(page * PAGE_SIZE, PAGE_SIZE)
      .then(result => {
        const list = result.Items || []
        const totalCount = result.TotalRecordCount || 0
        setPlaylists(list)
        setPlaylistTotal(totalCount)
        setPlaylistPage(page)
        setHasLoaded(true)
        if (page === 0) {
          setCachedView<PlaylistsSnapshot>(PLAYLISTS_CACHE_KEY, { items: list, total: totalCount })
        }
      })
      .catch(err => setError(err instanceof Error ? err.message : '读取播放列表失败'))
      .finally(() => setLoading(false))
  }, [])

  useEffect(() => { loadPlaylists() }, [loadPlaylists])

  function selectPlaylist(id: string) {
    if (selectedIdRef.current !== id) setItems([])
    selectedIdRef.current = id
    setSelectedId(id)
    loadItems(id, 0)
  }

  function loadItems(id: string, page: number) {
    if (selectedIdRef.current !== id) return
    const request = ++itemRequest.current
    setItemsLoading(true)
    setError('')
    api.getPlaylistItems(id, page * PAGE_SIZE, PAGE_SIZE)
      .then(result => {
        if (request === itemRequest.current) {
          setItems(result.Items || [])
          setItemTotal(result.TotalRecordCount || 0)
          setItemPage(page)
        }
      })
      .catch(err => {
        if (request === itemRequest.current) setError(err instanceof Error ? err.message : '读取内容失败')
      })
      .finally(() => {
        if (request === itemRequest.current) setItemsLoading(false)
      })
  }

  async function handleCreate(event: FormEvent) {
    event.preventDefault()
    if (!newName.trim()) return
    setCreating(true)
    try {
      await api.createPlaylist(newName.trim())
      setNewName('')
      setShowCreate(false)
      toast.success('播放列表已创建')
      loadPlaylists(playlistPage)
    } catch (err) {
      toast.error(err instanceof Error ? err.message : '创建失败')
    } finally {
      setCreating(false)
    }
  }

  async function handleDelete(pl: Playlist) {
    const ok = await confirm({
      title: `删除播放列表「${pl.Name}」`,
      confirmLabel: '删除',
      danger: true,
    })
    if (!ok) return
    try {
      await api.deletePlaylist(pl.Id)
      toast.success('已删除播放列表')
      if (selectedIdRef.current === pl.Id) {
        selectedIdRef.current = null
        itemRequest.current++
        setItemsLoading(false)
        setSelectedId(null)
        setItems([])
        setItemTotal(0)
      }
      const nextPage = playlists.length === 1 && playlistPage > 0 ? playlistPage - 1 : playlistPage
      loadPlaylists(nextPage)
    } catch (err) {
      toast.error(err instanceof Error ? err.message : '删除失败')
    }
  }

  async function handleRemoveItem(item: BaseItem) {
    if (!selectedId) return
    try {
      if (!item.PlaylistItemId) throw new Error('缺少条目 ID')
      await api.removePlaylistItems(selectedId, [item.PlaylistItemId])
      const nextPage = items.length === 1 && itemPage > 0 ? itemPage - 1 : itemPage
      loadItems(selectedId, nextPage)
    } catch (err) {
      toast.error(err instanceof Error ? err.message : '移除失败')
    }
  }

  async function handleAddItems(itemIds: string[]) {
    if (!selectedId) return
    await api.addPlaylistItems(selectedId, itemIds)
    toast.success('已添加媒体')
    loadItems(selectedId, itemPage)
  }

  const selected = playlists.find(p => p.Id === selectedId)

  return (
    <div>
      <PageHeader
        title="播放列表"
        count={playlistTotal}
        actions={
          <Button variant="primary" onClick={() => setShowCreate(true)}>
            <Plus className="h-4 w-4" />
            新建播放列表
          </Button>
        }
      />

      {error && <AlertBanner tone="error">{error}</AlertBanner>}

      <div className="grid grid-cols-1 lg:grid-cols-[300px_minmax(0,1fr)] gap-5 items-start">
        <div>
          <Card className={cn('divide-y divide-line overflow-hidden transition-opacity duration-150', loading && hasLoaded && 'opacity-60')}>
            {loading && !hasLoaded ? (
              <LoadingState />
            ) : playlists.length === 0 ? (
              <EmptyState compact icon={<ListVideo className="h-5 w-5" />} title="暂无播放列表" />
            ) : (
              playlists.map(pl => {
                const active = selectedId === pl.Id
                return (
                  <div
                    key={pl.Id}
                    onClick={() => selectPlaylist(pl.Id)}
                    className={cn(
                      'flex cursor-pointer items-center gap-3 px-4 py-3 transition-colors',
                      active ? 'bg-accent-soft' : 'hover:bg-subtle/60',
                    )}
                  >
                    <ListVideo className={cn('h-4 w-4 shrink-0', active ? 'text-accent' : 'text-ink-faint')} />
                    <div className="min-w-0 flex-1">
                      <div className={cn('truncate text-sm font-medium', active ? 'text-accent' : 'text-ink')}>
                        {pl.Name}
                      </div>
                      <div className="text-xs text-ink-faint">{pl.MediaType || 'Video'}</div>
                    </div>
                    <Button
                      variant="ghost"
                      size="icon-sm"
                      className="hover:text-danger hover:bg-danger-soft"
                      title="删除"
                      onClick={e => {
                        e.stopPropagation()
                        void handleDelete(pl)
                      }}
                    >
                      <Trash2 className="h-3.5 w-3.5" />
                    </Button>
                  </div>
                )
              })
            )}
          </Card>
          <Pagination
            page={playlistPage}
            totalPages={Math.ceil(playlistTotal / PAGE_SIZE)}
            disabled={loading}
            onChange={loadPlaylists}
          />
        </div>

        <div>
          {!selectedId ? (
            <Card>
              <EmptyState icon={<ListVideo className="h-5 w-5" />} title="选择播放列表" />
            </Card>
          ) : (
            <div className="space-y-3">
              <div className="flex items-center justify-between gap-2">
                <div className="flex items-center gap-2 min-w-0">
                  <h2 className="text-base font-semibold text-ink truncate">{selected?.Name}</h2>
                  <Badge>{itemTotal}</Badge>
                </div>
                <Button variant="secondary" size="sm" onClick={() => setShowAddItems(true)} disabled={itemsLoading}>
                  <Plus className="h-3.5 w-3.5" />
                  添加媒体
                </Button>
              </div>

              <Card className={cn('divide-y divide-line overflow-hidden transition-opacity duration-150', itemsLoading && items.length > 0 && 'opacity-60')}>
                {itemsLoading && items.length === 0 ? (
                  <LoadingState />
                ) : items.length === 0 ? (
                  <EmptyState
                    compact
                    icon={<Film className="h-5 w-5" />}
                    title="播放列表为空"
                    action={
                      <Button variant="secondary" size="sm" onClick={() => setShowAddItems(true)}>
                        <Plus className="h-3.5 w-3.5" />
                        添加媒体
                      </Button>
                    }
                  />
                ) : (
                  items.map((item, idx) => (
                    <div key={item.PlaylistItemId || item.Id} className="flex items-center gap-3 px-4 py-2.5 transition-colors hover:bg-subtle/60">
                      <span className="w-6 text-right text-xs text-ink-faint tabular-nums shrink-0">
                        {itemPage * PAGE_SIZE + idx + 1}
                      </span>
                      <SafeImage
                        src={
                          item.ImageTags?.Primary
                            ? itemImageUrl(item.Id, 'Primary', {
                                tag: item.ImageTags.Primary,
                                maxHeight: 64,
                                quality: 80,
                              })
                            : null
                        }
                        alt={item.Name}
                        className="h-11 w-7 shrink-0 rounded object-cover"
                        fallback={<div className="h-11 w-7 shrink-0 rounded bg-subtle" />}
                      />
                      <div className="min-w-0 flex-1">
                        <div className="truncate text-sm font-medium text-ink">
                          {item.SeriesName ? `${item.SeriesName} · ` : ''}
                          {item.Name}
                        </div>
                        <div className="text-xs text-ink-faint">
                          {item.Type}
                          {item.RunTimeTicks ? ` · ${formatRuntime(item.RunTimeTicks)}` : ''}
                        </div>
                      </div>
                      <Button
                        variant="ghost"
                        size="icon-sm"
                        className="hover:text-danger hover:bg-danger-soft"
                        title="移除"
                        onClick={() => void handleRemoveItem(item)}
                      >
                        <X className="h-4 w-4" />
                      </Button>
                    </div>
                  ))
                )}
              </Card>

              <Pagination
                page={itemPage}
                totalPages={Math.ceil(itemTotal / PAGE_SIZE)}
                total={itemTotal}
                disabled={itemsLoading}
                onChange={next => selectedId && loadItems(selectedId, next)}
              />
            </div>
          )}
        </div>
      </div>

      <Dialog open={showCreate} onOpenChange={open => { if (!open && !creating) setShowCreate(false) }}>
        <DialogContent className="w-[min(420px,calc(100vw-32px))]">
          <DialogHeader>
            <DialogTitle>新建播放列表</DialogTitle>
          </DialogHeader>
          <form onSubmit={handleCreate}>
            <Field label="名称">
              <Input value={newName} onChange={e => setNewName(e.target.value)} autoFocus required />
            </Field>
            <DialogFooter>
              <Button variant="ghost" onClick={() => setShowCreate(false)}>取消</Button>
              <Button type="submit" variant="primary" disabled={creating || !newName.trim()}>
                {creating ? '创建中...' : '创建'}
              </Button>
            </DialogFooter>
          </form>
        </DialogContent>
      </Dialog>

      {showAddItems && selectedId && (
        <MediaPickerModal
          title={`添加到「${selected?.Name || '播放列表'}」`}
          excludeIds={items.map(item => item.Id)}
          submitLabel="添加"
          onClose={() => setShowAddItems(false)}
          onSubmit={handleAddItems}
        />
      )}
    </div>
  )
}
