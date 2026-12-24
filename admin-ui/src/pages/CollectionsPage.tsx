import { useCallback, useEffect, useRef, useState } from 'react'
import { Film, Layers, Plus, RefreshCw, Trash2, X } from 'lucide-react'
import { api, type BaseItem } from '../api'
import MediaPickerModal from '../components/MediaPickerModal'
import SafeImage from '../components/SafeImage'
import { useFeedback } from '../components/Feedback'
import { Button } from '../components/ui/button'
import { AlertBanner, Badge, Card, EmptyState, LoadingState, PageHeader, Pagination } from '../components/ui/primitives'
import { itemImageUrl } from '../lib/format'
import { getCachedView, invalidateViewCache, setCachedView } from '../lib/viewCache'
import { cn } from '../lib/utils'

const PAGE_SIZE = 50
const COLLECTIONS_CACHE_KEY = 'page:collections'

interface CollectionsSnapshot {
  items: BaseItem[]
  total: number
}

export default function CollectionsPage() {
  const { confirm, prompt, toast } = useFeedback()
  const cached = getCachedView<CollectionsSnapshot>(COLLECTIONS_CACHE_KEY)
  const [collections, setCollections] = useState<BaseItem[]>(() => cached?.items || [])
  const selectedIdRef = useRef<string | null>(null)
  const [selected, setSelected] = useState<BaseItem | null>(null)
  const canManageItems = selected?.CanDelete === true
  const [items, setItems] = useState<BaseItem[]>([])
  const [collectionTotal, setCollectionTotal] = useState(() => cached?.total || 0)
  const [collectionPage, setCollectionPage] = useState(0)
  const [itemTotal, setItemTotal] = useState(0)
  const [itemPage, setItemPage] = useState(0)
  const [loading, setLoading] = useState(!cached)
  const [hasLoaded, setHasLoaded] = useState(Boolean(cached))
  const [itemsLoading, setItemsLoading] = useState(false)
  const [showAddItems, setShowAddItems] = useState(false)
  const [pendingCollectionName, setPendingCollectionName] = useState<string | null>(null)
  const [error, setError] = useState('')
  const itemRequest = useRef(0)

  const load = useCallback((page = 0) => {
    setLoading(true)
    setError('')
    api.getCollections(page * PAGE_SIZE, PAGE_SIZE)
      .then(result => {
        const list = result.Items || []
        const totalCount = result.TotalRecordCount || 0
        setCollections(list)
        setSelected(current => list.find(entry => entry.Id === current?.Id) ?? current)
        setCollectionTotal(totalCount)
        setCollectionPage(page)
        setHasLoaded(true)
        if (page === 0) {
          setCachedView<CollectionsSnapshot>(COLLECTIONS_CACHE_KEY, { items: list, total: totalCount })
        }
      })
      .catch(err => setError(err instanceof Error ? err.message : '读取合集失败'))
      .finally(() => setLoading(false))
  }, [])

  useEffect(() => { load() }, [load])

  function selectCollection(collection: BaseItem) {
    if (selectedIdRef.current !== collection.Id) setItems([])
    selectedIdRef.current = collection.Id
    setSelected(collection)
    loadItems(collection.Id, 0)
  }

  function loadItems(id: string, page: number) {
    if (selectedIdRef.current !== id) return
    const request = ++itemRequest.current
    setItemsLoading(true)
    setError('')
    api.getCollectionItems(id, page * PAGE_SIZE, PAGE_SIZE)
      .then(result => {
        if (request === itemRequest.current) {
          setItems(result.Items || [])
          setItemTotal(result.TotalRecordCount || 0)
          setItemPage(page)
        }
      })
      .catch(err => {
        if (request === itemRequest.current) setError(err instanceof Error ? err.message : '读取合集内容失败')
      })
      .finally(() => {
        if (request === itemRequest.current) setItemsLoading(false)
      })
  }

  async function remove(item: BaseItem) {
    if (!selected || !canManageItems) return
    try {
      await api.removeCollectionItems(selected.Id, [item.Id])
      invalidateViewCache(['page:collections', 'page:media:'])
      const nextPage = items.length === 1 && itemPage > 0 ? itemPage - 1 : itemPage
      loadItems(selected.Id, nextPage)
      load(collectionPage)
    } catch (err) {
      toast.error(err instanceof Error ? err.message : '移除失败')
    }
  }

  async function removeCollection(collection: BaseItem) {
    const ok = await confirm({
      title: `删除合集「${collection.Name}」`,
      description: '不会删除媒体文件。',
      confirmLabel: '删除',
      danger: true,
    })
    if (!ok) return
    try {
      await api.deleteCollection(collection.Id)
      invalidateViewCache(['page:collections', 'page:media:'])
      toast.success('已删除合集')
      if (selectedIdRef.current === collection.Id) {
        selectedIdRef.current = null
        itemRequest.current += 1
        setSelected(null)
        setItems([])
        setItemTotal(0)
        setItemsLoading(false)
      }
      const nextPage = collections.length === 1 && collectionPage > 0 ? collectionPage - 1 : collectionPage
      load(nextPage)
    } catch (err) {
      toast.error(err instanceof Error ? err.message : '删除失败')
    }
  }

  async function addItems(itemIds: string[]) {
    if (!selected || !canManageItems) return
    await api.addCollectionItems(selected.Id, itemIds)
    invalidateViewCache(['page:collections', 'page:media:'])
    toast.success('已添加到合集')
    loadItems(selected.Id, itemPage)
    load(collectionPage)
  }

  async function startCreateCollection() {
    const name = await prompt({
      title: '新建合集',
      label: '合集名称',
      confirmLabel: '选择媒体',
    })
    if (!name?.trim()) return
    setPendingCollectionName(name.trim())
  }

  async function finishCreateCollection(itemIds: string[]) {
    if (!pendingCollectionName) return
    await api.createCollection(pendingCollectionName, itemIds)
    invalidateViewCache(['page:collections', 'page:media:'])
    toast.success('合集已创建')
    load(0)
  }

  return (
    <div>
      <PageHeader
        title="合集"
        count={collectionTotal}
        actions={
          <>
            <Button variant="secondary" size="sm" onClick={() => load(collectionPage)} disabled={loading}>
              <RefreshCw className={cn('h-3.5 w-3.5', loading && 'animate-spin')} />
              刷新
            </Button>
            <Button variant="primary" onClick={() => void startCreateCollection()}>
              <Plus className="h-4 w-4" />
              新建合集
            </Button>
          </>
        }
      />

      {error && <AlertBanner tone="error">{error}</AlertBanner>}

      <div className="grid grid-cols-1 lg:grid-cols-[300px_minmax(0,1fr)] gap-5 items-start">
        <div>
          <Card className={cn('divide-y divide-line overflow-hidden transition-opacity duration-150', loading && hasLoaded && 'opacity-60')}>
            {loading && !hasLoaded ? (
              <LoadingState />
            ) : collections.length === 0 ? (
              <EmptyState compact icon={<Layers className="h-5 w-5" />} title="暂无合集" />
            ) : (
              collections.map(collection => {
                const active = selected?.Id === collection.Id
                return (
                  <div
                    key={collection.Id}
                    onClick={() => selectCollection(collection)}
                    className={cn(
                      'flex cursor-pointer items-center gap-3 px-4 py-3 transition-colors',
                      active ? 'bg-accent-soft' : 'hover:bg-subtle/60',
                    )}
                  >
                    <Layers className={cn('h-4 w-4 shrink-0', active ? 'text-accent' : 'text-ink-faint')} />
                    <div className="min-w-0 flex-1">
                      <div className={cn('truncate text-sm font-medium', active ? 'text-accent' : 'text-ink')}>
                        {collection.Name}
                      </div>
                      {typeof collection.ChildCount === 'number' && (
                        <div className="text-xs text-ink-faint tabular-nums">{collection.ChildCount} 项</div>
                      )}
                    </div>
                    {collection.CanDelete === true && (
                      <Button
                        variant="ghost"
                        size="icon-sm"
                        className="hover:text-danger hover:bg-danger-soft"
                        title="删除"
                        onClick={event => {
                          event.stopPropagation()
                          void removeCollection(collection)
                        }}
                      >
                        <Trash2 className="h-3.5 w-3.5" />
                      </Button>
                    )}
                  </div>
                )
              })
            )}
          </Card>
          <Pagination
            page={collectionPage}
            totalPages={Math.ceil(collectionTotal / PAGE_SIZE)}
            disabled={loading}
            onChange={load}
          />
        </div>

        <div>
          {!selected ? (
            <Card>
              <EmptyState icon={<Layers className="h-5 w-5" />} title="选择合集" />
            </Card>
          ) : (
            <div className="space-y-3">
              <div className="flex items-center justify-between gap-2">
                <div className="flex items-center gap-2 min-w-0">
                  <h2 className="text-base font-semibold text-ink truncate">{selected.Name}</h2>
                  <Badge>{itemTotal}</Badge>
                </div>
                {canManageItems && (
                  <Button variant="secondary" size="sm" onClick={() => setShowAddItems(true)} disabled={itemsLoading}>
                    <Plus className="h-3.5 w-3.5" />
                    添加媒体
                  </Button>
                )}
              </div>

              <Card className={cn('divide-y divide-line overflow-hidden transition-opacity duration-150', itemsLoading && items.length > 0 && 'opacity-60')}>
                {itemsLoading && items.length === 0 ? (
                  <LoadingState />
                ) : items.length === 0 ? (
                  <EmptyState
                    compact
                    icon={<Film className="h-5 w-5" />}
                    title="合集为空"
                    action={
                      canManageItems ? (
                        <Button variant="secondary" size="sm" onClick={() => setShowAddItems(true)}>
                          <Plus className="h-3.5 w-3.5" />
                          添加媒体
                        </Button>
                      ) : undefined
                    }
                  />
                ) : (
                  items.map(item => (
                    <div key={item.Id} className="flex items-center gap-3 px-4 py-2.5 transition-colors hover:bg-subtle/60">
                      <SafeImage
                        src={
                          item.ImageTags?.Primary
                            ? itemImageUrl(item.Id, 'Primary', { tag: item.ImageTags.Primary, maxHeight: 64 })
                            : null
                        }
                        alt=""
                        className="h-12 w-8 shrink-0 rounded object-cover"
                        fallback={<div className="h-12 w-8 shrink-0 rounded bg-subtle" />}
                      />
                      <div className="min-w-0 flex-1">
                        <div className="truncate text-sm font-medium text-ink">{item.Name}</div>
                        <div className="text-xs text-ink-faint">{item.Type}</div>
                      </div>
                      {canManageItems && (
                        <Button
                          variant="ghost"
                          size="icon-sm"
                          className="hover:text-danger hover:bg-danger-soft"
                          title="移除"
                          onClick={() => void remove(item)}
                        >
                          <X className="h-4 w-4" />
                        </Button>
                      )}
                    </div>
                  ))
                )}
              </Card>

              <Pagination
                page={itemPage}
                totalPages={Math.ceil(itemTotal / PAGE_SIZE)}
                total={itemTotal}
                disabled={itemsLoading}
                onChange={next => loadItems(selected.Id, next)}
              />
            </div>
          )}
        </div>
      </div>

      {showAddItems && selected && canManageItems && (
        <MediaPickerModal
          title={`添加到「${selected.Name}」`}
          excludeIds={items.map(item => item.Id)}
          submitLabel="添加"
          onClose={() => setShowAddItems(false)}
          onSubmit={addItems}
        />
      )}

      {pendingCollectionName && (
        <MediaPickerModal
          title={`选择「${pendingCollectionName}」的媒体`}
          excludeIds={[]}
          submitLabel="创建合集"
          onClose={() => setPendingCollectionName(null)}
          onSubmit={finishCreateCollection}
        />
      )}
    </div>
  )
}
