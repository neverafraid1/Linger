import { useState } from 'react'
import { ListVideo, Plus } from 'lucide-react'
import { api, type BaseItem, type Playlist } from '../api'
import { pageAfterRemoval } from '../lib/pagination'
import MediaPickerModal from '../components/MediaPickerModal'
import MediaItemList from '../components/MediaItemList'
import CreateNameDialog from '../components/CreateNameDialog'
import { useFeedback } from '../components/Feedback'
import { Button, DeleteIconButton } from '../components/ui/button'
import { AlertBanner, Badge, Card, EmptyState, LoadingState, PageHeader, Pagination } from '../components/ui/primitives'
import { PAGE_SIZE, useCachedPage } from '../lib/useCachedPage'
import { useSelectedItems } from '../lib/useSelectedItems'
import { cn } from '../lib/utils'

const PLAYLISTS_CACHE_KEY = 'page:playlists'

export default function PlaylistsPage() {
  const { confirmDelete, toast } = useFeedback()
  const [selectedId, setSelectedId] = useState<string | null>(null)
  const [showCreate, setShowCreate] = useState(false)
  const [showAddItems, setShowAddItems] = useState(false)
  const {
    items: playlists, total: playlistTotal, page: playlistPage, loading, hasLoaded, error, setError, load: loadPlaylists,
  } = useCachedPage({
    cacheKey: PLAYLISTS_CACHE_KEY,
    fetchPage: api.getPlaylists,
    errorMessage: '读取播放列表失败',
  })
  const {
    items, itemTotal, itemPage, itemsLoading, loadItems, select: selectPlaylist, clearSelection,
  } = useSelectedItems<string>(setSelectedId, api.getPlaylistItems, setError, '读取内容失败')

  function handleDelete(pl: Playlist) {
    return confirmDelete({
      title: `删除播放列表「${pl.Name}」`,
      remove: () => api.deletePlaylist(pl.Id),
      onSuccess: () => {
        toast.success('已删除播放列表')
        clearSelection(pl.Id)
        const nextPage = pageAfterRemoval(playlistPage, playlists.length)
        loadPlaylists(nextPage)
      },
    })
  }

  async function handleRemoveItem(item: BaseItem) {
    if (!selectedId) return
    try {
      if (!item.PlaylistItemId) throw new Error('缺少条目 ID')
      await api.removePlaylistItems(selectedId, [item.PlaylistItemId])
      const nextPage = pageAfterRemoval(itemPage, items.length)
      loadItems(selectedId, nextPage)
    } catch (err) {
      toast.exception(err, '移除失败')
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
                    <DeleteIconButton
                      title="删除"
                      onClick={e => {
                        e.stopPropagation()
                        void handleDelete(pl)
                      }}
                    />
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

              <MediaItemList
                items={items}
                loading={itemsLoading}
                page={itemPage}
                total={itemTotal}
                playlist
                onAdd={() => setShowAddItems(true)}
                onRemove={handleRemoveItem}
                onChange={next => selectedId && loadItems(selectedId, next)}
              />
            </div>
          )}
        </div>
      </div>

      <CreateNameDialog
        open={showCreate}
        onClose={() => setShowCreate(false)}
        title="新建播放列表"
        label="名称"
        successMessage="播放列表已创建"
        create={api.createPlaylist}
        onCreated={() => loadPlaylists(playlistPage)}
      />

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
