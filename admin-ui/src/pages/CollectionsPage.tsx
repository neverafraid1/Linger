import { useCallback, useEffect, useState } from 'react'
import { useNavigate } from 'react-router-dom'
import { Film, Layers, Plus, Sparkles, WandSparkles, X } from 'lucide-react'
import { api, type BaseItem } from '../api'
import CoverGeneratorModal, { BatchCoverGeneratorModal } from '../components/CoverGeneratorModal'
import MediaPickerModal from '../components/MediaPickerModal'
import ItemThumbnail from '../components/ItemThumbnail'
import SafeImage from '../components/SafeImage'
import { useFeedback } from '../components/Feedback'
import { Button, DeleteIconButton, RefreshButton } from '../components/ui/button'
import { AlertBanner, Badge, Card, EmptyState, LoadingState, PageHeader, Pagination } from '../components/ui/primitives'
import { itemImageUrl } from '../lib/format'
import { PAGE_SIZE, useCachedPage } from '../lib/useCachedPage'
import { useSelectedItems } from '../lib/useSelectedItems'
import { invalidateCoverTargetCaches, invalidateViewCache } from '../lib/viewCache'
import { cn } from '../lib/utils'

const COLLECTIONS_CACHE_KEY = 'page:collections'

export default function CollectionsPage() {
  const navigate = useNavigate()
  const { confirmDelete, prompt, toast } = useFeedback()
  const [selected, setSelected] = useState<BaseItem | null>(null)
  const canManageItems = selected?.CanDelete === true
  const [showAddItems, setShowAddItems] = useState(false)
  const [pendingCollectionName, setPendingCollectionName] = useState<string | null>(null)
  const [coverModalTarget, setCoverModalTarget] = useState<{ key: string; name?: string } | null>(null)
  const [showBatchCovers, setShowBatchCovers] = useState(false)
  const [isAdmin, setIsAdmin] = useState<boolean>(() => api.getCachedUserSummary()?.isAdmin === true)

  useEffect(() => {
    const cached = api.getCachedUserSummary()
    if (cached) {
      setIsAdmin(cached.isAdmin)
      return
    }
    const userId = api.getCurrentUserId()
    if (!userId) return
    let cancelled = false
    void api.getUser(userId)
      .then(user => {
        if (!cancelled) setIsAdmin(user.Policy?.IsAdministrator === true)
      })
      .catch(() => {
        if (!cancelled) setIsAdmin(false)
      })
    return () => {
      cancelled = true
    }
  }, [])

  const reconcileSelection = useCallback((list: BaseItem[]) => {
    setSelected(current => list.find(entry => entry.Id === current?.Id) ?? current)
  }, [])
  const {
    items: collections, total: collectionTotal, page: collectionPage, loading, hasLoaded, error, setError, load,
  } = useCachedPage({
    cacheKey: COLLECTIONS_CACHE_KEY,
    fetchPage: api.getCollections,
    errorMessage: '读取合集失败',
    onItems: reconcileSelection,
  })
  const {
    items, itemTotal, itemPage, itemsLoading, loadItems, select: selectCollection, clearSelection,
  } = useSelectedItems<BaseItem>(setSelected, api.getCollectionItems, setError, '读取合集内容失败')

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

  function removeCollection(collection: BaseItem) {
    return confirmDelete({
      title: `删除合集「${collection.Name}」`,
      description: '不会删除媒体文件。',
      remove: () => api.deleteCollection(collection.Id),
      onSuccess: () => {
        invalidateViewCache(['page:collections', 'page:media:'])
        toast.success('已删除合集')
        clearSelection(collection.Id)
        const nextPage = collections.length === 1 && collectionPage > 0 ? collectionPage - 1 : collectionPage
        load(nextPage)
      },
    })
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
            <RefreshButton onClick={() => load(collectionPage)} spinning={loading} disabled={loading} />
            {isAdmin && (
              <>
                <Button variant="secondary" onClick={() => navigate('/smart-curation?create=collection')}>
                  <Sparkles className="h-4 w-4" />
                  按条件生成合集
                </Button>
                <Button variant="secondary" onClick={() => setShowBatchCovers(true)}>
                  <WandSparkles className="h-4 w-4" />
                  批量生成封面
                </Button>
              </>
            )}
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
                    {collection.ImageTags?.Primary ? (
                      <div className="h-11 w-7 shrink-0 overflow-hidden rounded-md border border-line bg-subtle">
                        <SafeImage
                          src={itemImageUrl(collection.Id, 'Primary', {
                            tag: collection.ImageTags.Primary,
                            maxWidth: 120,
                          })}
                          alt={collection.Name}
                          className="h-full w-full object-cover"
                          fallback={<Layers className={cn('h-4 w-4', active ? 'text-accent' : 'text-ink-faint')} />}
                        />
                      </div>
                    ) : (
                      <Layers className={cn('h-4 w-4 shrink-0', active ? 'text-accent' : 'text-ink-faint')} />
                    )}
                    <div className="min-w-0 flex-1">
                      <div className={cn('truncate text-sm font-medium', active ? 'text-accent' : 'text-ink')}>
                        {collection.Name}
                      </div>
                      {typeof collection.ChildCount === 'number' && (
                        <div className="text-xs text-ink-faint tabular-nums">{collection.ChildCount} 项</div>
                      )}
                    </div>
                    {collection.CanDelete === true && (
                      <DeleteIconButton
                        title="删除"
                        onClick={event => {
                          event.stopPropagation()
                          void removeCollection(collection)
                        }}
                      />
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
                <div className="flex items-center gap-1.5 shrink-0">
                  {isAdmin && (
                    <Button
                      variant="secondary"
                      size="sm"
                      onClick={() => setCoverModalTarget({ key: `collection:${selected.Id}`, name: selected.Name })}
                    >
                      <WandSparkles className="h-3.5 w-3.5" />
                      生成封面
                    </Button>
                  )}
                  {canManageItems && (
                    <Button variant="secondary" size="sm" onClick={() => setShowAddItems(true)} disabled={itemsLoading}>
                      <Plus className="h-3.5 w-3.5" />
                      添加媒体
                    </Button>
                  )}
                </div>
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
                      <ItemThumbnail item={item} />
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

      {isAdmin && coverModalTarget && (
        <CoverGeneratorModal
          key={coverModalTarget.key}
          targetKey={coverModalTarget.key}
          targetName={coverModalTarget.name}
          apiAdapter={api.coverGenerator}
          onClose={() => setCoverModalTarget(null)}
          onSaved={() => {
            invalidateCoverTargetCaches()
          }}
          onApplied={() => {
            invalidateCoverTargetCaches()
            load(collectionPage)
          }}
        />
      )}

      {isAdmin && showBatchCovers && (
        <BatchCoverGeneratorModal
          apiAdapter={api.coverGenerator}
          onClose={() => setShowBatchCovers(false)}
          onSaved={() => {
            invalidateCoverTargetCaches()
          }}
          onCompleted={() => {
            invalidateCoverTargetCaches()
            load(collectionPage)
          }}
          onCustomizeTarget={targetKey => {
            setShowBatchCovers(false)
            setCoverModalTarget({ key: targetKey })
          }}
        />
      )}
    </div>
  )
}
