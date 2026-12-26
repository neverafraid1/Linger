import { useCallback, useEffect, useMemo, useRef, useState, type FormEvent } from 'react'
import { useNavigate } from 'react-router-dom'
import {
  AlertTriangle,
  ChevronDown,
  ChevronUp,
  Globe,
  Layers,
  LoaderCircle,
  Pencil,
  Plus,
  Sparkles,
  WandSparkles,
} from 'lucide-react'
import { api, type BaseItem } from '../api'
import { useCurrentUser } from '../lib/useCurrentUser'
import { useLibraries } from '../lib/useLibraries'
import { collectAllPages, pageAfterRemoval } from '../lib/pagination'
import CoverDialogs, { type CoverDialogState } from '../components/CoverDialogs'
import CreateNameDialog from '../components/CreateNameDialog'
import MediaPickerModal from '../components/MediaPickerModal'
import MediaItemList from '../components/MediaItemList'
import SafeImage from '../components/SafeImage'
import { useFeedback } from '../components/Feedback'
import { Button, DeleteIconButton, RefreshButton } from '../components/ui/button'
import { Dialog, DialogContent, DialogFooter, DialogHeader, DialogTitle } from '../components/ui/dialog'
import { Field, Input, Textarea } from '../components/ui/input'
import { AlertBanner, Badge, Card, EmptyState, LoadingState, PageHeader, Pagination } from '../components/ui/primitives'
import { itemImageUrl } from '../lib/format'
import { PAGE_SIZE } from '../lib/useCachedPage'
import { useSelectedItems } from '../lib/useSelectedItems'
import {
  getCachedView,
  invalidateCoverTargetCaches,
  invalidateViewCache,
  setCachedView,
} from '../lib/viewCache'
import { cn } from '../lib/utils'
import {
  classifyAdminCollections,
  getCollectionActionPermissions,
  getTmdbCollectionId,
} from './collectionsLogic'

const COLLECTIONS_CACHE_KEY = 'page:collections:split'
const FETCH_BATCH_SIZE = 500

type CollectionCreation = { step: 'name' } | { step: 'media'; name: string }

interface CachedCollectionsSplit {
  isAdmin: boolean
  autoCollections: BaseItem[]
  unadoptedCollections: BaseItem[]
  managedCollectionIds: string[]
  curationLookupLoaded: boolean
}

function EditCollectionInfoModal({
  collection,
  onClose,
  onSaved,
}: {
  collection: BaseItem
  onClose: () => void
  onSaved: (patch: { Name: string; Overview: string }) => void
}) {
  const { toast } = useFeedback()
  const [name, setName] = useState(collection.Name || '')
  const [overview, setOverview] = useState(collection.Overview || '')
  const [saving, setSaving] = useState(false)
  const [error, setError] = useState('')

  async function handleSubmit(event: FormEvent) {
    event.preventDefault()
    const trimmedName = name.trim()
    if (!trimmedName) {
      setError('请输入合集名称')
      return
    }
    const trimmedOverview = overview.trim()
    setSaving(true)
    setError('')
    try {
      await api.updateItemMetadata(collection.Id, {
        Name: trimmedName,
        Overview: trimmedOverview,
      })
      invalidateViewCache(['page:collections', 'page:media:', 'page:home'])
      toast.success('合集信息已更新')
      onSaved({ Name: trimmedName, Overview: trimmedOverview })
      onClose()
    } catch (err) {
      setError(err instanceof Error ? err.message : '保存合集信息失败')
    } finally {
      setSaving(false)
    }
  }

  return (
    <Dialog open onOpenChange={open => { if (!open && !saving) onClose() }}>
      <DialogContent className="w-[min(520px,calc(100vw-32px))]">
        <DialogHeader>
          <DialogTitle>编辑合集信息</DialogTitle>
        </DialogHeader>

        <form onSubmit={handleSubmit} className="space-y-4">
          {error && <AlertBanner tone="error">{error}</AlertBanner>}

          <Field label="合集名称">
            <Input
              value={name}
              onChange={e => setName(e.target.value)}
              placeholder="合集名称"
              disabled={saving}
              autoFocus
              required
            />
          </Field>

          <Field label="合集简介（可选）">
            <Textarea
              value={overview}
              onChange={e => setOverview(e.target.value)}
              placeholder="显示在客户端合集详情页的简介说明"
              disabled={saving}
            />
          </Field>

          <DialogFooter>
            <Button type="button" variant="ghost" disabled={saving} onClick={onClose}>
              取消
            </Button>
            <Button type="submit" variant="primary" disabled={saving}>
              {saving && <LoaderCircle className="h-4 w-4 animate-spin" />}
              {saving ? '保存中...' : '保存'}
            </Button>
          </DialogFooter>
        </form>
      </DialogContent>
    </Dialog>
  )
}

export default function CollectionsPage() {
  const navigate = useNavigate()
  const { confirmDelete, toast } = useFeedback()

  const { user, isAdmin, loading: userLoading } = useCurrentUser()
  const { items: allLibraries, load: reloadLibraries } = useLibraries({ enabled: isAdmin })
  const boxsetsLibrary = useMemo(
    () => (isAdmin ? allLibraries.find(lib => lib.CollectionType?.toLowerCase() === 'boxsets') ?? null : null),
    [allLibraries, isAdmin],
  )
  const rawCachedSplit = getCachedView<CachedCollectionsSplit>(COLLECTIONS_CACHE_KEY)
  const cachedSplit =
    rawCachedSplit && user && rawCachedSplit.isAdmin === isAdmin
      ? rawCachedSplit
      : null

  const [autoCollections, setAutoCollections] = useState<BaseItem[]>(
    () => cachedSplit?.autoCollections ?? [],
  )
  const [unadoptedCollections, setUnadoptedCollections] = useState<BaseItem[]>(
    () => (isAdmin ? (cachedSplit?.unadoptedCollections ?? []) : []),
  )
  const [collectionPage, setCollectionPage] = useState(0)
  const [loading, setLoading] = useState(() => !cachedSplit)
  const [refreshing, setRefreshing] = useState(false)
  const [hasLoaded, setHasLoaded] = useState(() => Boolean(cachedSplit))
  const hasLoadedRef = useRef(Boolean(cachedSplit))
  const [error, setError] = useState('')
  const loadSeqRef = useRef(0)

  const [curationLookupLoaded, setCurationLookupLoaded] = useState<boolean>(
    () => Boolean(isAdmin && cachedSplit?.curationLookupLoaded),
  )
  const [curationLookupFailed, setCurationLookupFailed] = useState<boolean>(false)
  const managedCollectionIdsRef = useRef<Set<string> | null>(
    isAdmin && cachedSplit?.curationLookupLoaded
      ? new Set(cachedSplit.managedCollectionIds)
      : null,
  )

  const [selected, setSelected] = useState<BaseItem | null>(null)
  const selectedPermissions = getCollectionActionPermissions({
    collection: selected,
    isAdmin,
    curationLookupLoaded,
    curationLookupFailed,
  })
  const canManageItems = selectedPermissions.canManageItems
  const canEditSelectedMetadata = selectedPermissions.canEditMetadata
  const [showAddItems, setShowAddItems] = useState(false)
  const [creation, setCreation] = useState<CollectionCreation | null>(null)
  const [editingCollection, setEditingCollection] = useState<BaseItem | null>(null)
  const [unadoptedOpen, setUnadoptedOpen] = useState(true)
  const [coverDialog, setCoverDialog] = useState<CoverDialogState>(null)

  const {
    items, itemTotal, itemPage, itemsLoading, loadItems, select: selectCollection, clearSelection,
  } = useSelectedItems<BaseItem>(setSelected, api.getCollectionItems, setError, '读取合集内容失败')

  const loadCollections = useCallback(async (manual = false) => {
    if (userLoading) return
    const seq = ++loadSeqRef.current
    if (manual) {
      setRefreshing(true)
    } else if (!hasLoadedRef.current) {
      setLoading(true)
    }
    setError('')
    try {
      const allBoxSets = await collectAllPages(api.getCollections, FETCH_BATCH_SIZE)
      if (seq !== loadSeqRef.current) return

      let nextAuto: BaseItem[] = []
      let nextUnadopted: BaseItem[] = []
      let lookupLoaded = false
      let lookupFailed = false

      if (!isAdmin) {
        // Non-admin users never query admin-only smart curation endpoints and see a standard browse view.
        managedCollectionIdsRef.current = null
        nextAuto = allBoxSets
        nextUnadopted = []
        setCurationLookupLoaded(false)
        setCurationLookupFailed(false)
        setCachedView<CachedCollectionsSplit>(COLLECTIONS_CACHE_KEY, {
          isAdmin: false,
          autoCollections: nextAuto,
          unadoptedCollections: [],
          managedCollectionIds: [],
          curationLookupLoaded: false,
        })
      } else {
        const [virtualLibsSettled, externalListsSettled] = await Promise.allSettled([
          api.getVirtualLibraries(),
          api.getExternalLists(),
        ])
        if (seq !== loadSeqRef.current) return

        if (
          virtualLibsSettled.status === 'fulfilled' &&
          externalListsSettled.status === 'fulfilled'
        ) {
          const managedIds = new Set<string>()
          for (const rule of virtualLibsSettled.value.Items) {
            if (rule.OutputMode === 'collection' && rule.Id.trim()) {
              managedIds.add(rule.Id.trim())
            }
          }
          for (const list of externalListsSettled.value.Items) {
            const targetId = list.TargetCollectionId?.trim()
            if (targetId) {
              managedIds.add(targetId)
            }
          }
          managedCollectionIdsRef.current = managedIds
          lookupLoaded = true
          lookupFailed = false

          const classified = classifyAdminCollections(allBoxSets, managedIds, false)
          nextAuto = classified.autoCollections
          nextUnadopted = classified.unadoptedCollections

          setCachedView<CachedCollectionsSplit>(COLLECTIONS_CACHE_KEY, {
            isAdmin: true,
            autoCollections: nextAuto,
            unadoptedCollections: nextUnadopted,
            managedCollectionIds: Array.from(managedIds),
            curationLookupLoaded: true,
          })
        } else {
          // Keep any previously cached managed-ID set and do NOT classify any collection as unadopted.
          lookupLoaded = true
          lookupFailed = true
          const classified = classifyAdminCollections(
            allBoxSets,
            managedCollectionIdsRef.current,
            true,
          )
          nextAuto = classified.autoCollections
          nextUnadopted = classified.unadoptedCollections
          setEditingCollection(null)
          setShowAddItems(false)
        }

        setCurationLookupLoaded(lookupLoaded)
        setCurationLookupFailed(lookupFailed)
      }

      setAutoCollections(nextAuto)
      setUnadoptedCollections(nextUnadopted)
      hasLoadedRef.current = true
      setHasLoaded(true)

      setCollectionPage(currentPage => {
        const maxPage = Math.max(0, Math.ceil(nextAuto.length / PAGE_SIZE) - 1)
        return Math.min(currentPage, maxPage)
      })

      const combined = [...nextAuto, ...nextUnadopted]
      setSelected(current => {
        if (!current) return null
        return combined.find(entry => entry.Id === current.Id) ?? null
      })
    } catch (err) {
      if (seq === loadSeqRef.current) {
        setError(err instanceof Error ? err.message : '读取合集失败')
      }
    } finally {
      if (seq === loadSeqRef.current) {
        setLoading(false)
        setRefreshing(false)
      }
    }
  }, [isAdmin, userLoading])

  useEffect(() => {
    void loadCollections(false)
    return () => {
      loadSeqRef.current++
    }
  }, [loadCollections])

  const pagedAutoCollections = useMemo(
    () => autoCollections.slice(collectionPage * PAGE_SIZE, (collectionPage + 1) * PAGE_SIZE),
    [autoCollections, collectionPage],
  )

  async function remove(item: BaseItem) {
    if (!selected || !canManageItems) return
    try {
      await api.removeCollectionItems(selected.Id, [item.Id])
      invalidateViewCache(['page:collections', 'page:media:'])
      const nextPage = pageAfterRemoval(itemPage, items.length)
      loadItems(selected.Id, nextPage)
      void loadCollections(false)
    } catch (err) {
      toast.exception(err, '移除失败')
    }
  }

  function removeCollection(collection: BaseItem, isUnadoptedSection = false) {
    const perms = getCollectionActionPermissions({
      collection,
      isAdmin,
      curationLookupLoaded,
      curationLookupFailed,
      isUnadoptedSection,
    })
    if (!perms.canDelete) return
    return confirmDelete({
      title: `删除合集「${collection.Name}」`,
      description: '不会删除媒体文件。',
      remove: () => api.deleteCollection(collection.Id),
      onSuccess: () => {
        invalidateViewCache(['page:collections', 'page:media:', 'page:libraries'])
        toast.success('已删除合集')
        clearSelection(collection.Id)
        void loadCollections(false)
        if (isAdmin) void reloadLibraries({ silent: true })
      },
    })
  }

  async function finishCreateCollection(itemIds: string[]) {
    if (creation?.step !== 'media') return
    await api.createCollection(creation.name, itemIds)
    invalidateViewCache(['page:collections', 'page:media:', 'page:home', 'page:libraries'])
    toast.success('合集已创建')
    setCollectionPage(0)
    void loadCollections(false)
    if (isAdmin) void reloadLibraries({ silent: true })
  }

  async function addItems(itemIds: string[]) {
    if (!selected || !canManageItems) return
    await api.addCollectionItems(selected.Id, itemIds)
    invalidateViewCache(['page:collections', 'page:media:'])
    toast.success('已添加到合集')
    loadItems(selected.Id, itemPage)
    void loadCollections(false)
  }

  const selectedTmdbId = selected ? getTmdbCollectionId(selected) : null
  const isBusy = loading || refreshing

  return (
    <div>
      <PageHeader
        title="合集"
        count={autoCollections.length}
        actions={
          <>
            <RefreshButton
              onClick={() => {
                void loadCollections(true)
                if (isAdmin) void reloadLibraries({ silent: true })
              }}
              spinning={isBusy}
              disabled={isBusy}
            />
            {isAdmin && (
              <>
                {boxsetsLibrary && (
                  <Button
                    variant="secondary"
                    onClick={() =>
                      setCoverDialog({
                        mode: 'single',
                        key: `library:${boxsetsLibrary.Id}`,
                        name: boxsetsLibrary.Name,
                      })
                    }
                  >
                    <Layers className="h-4 w-4" />
                    合集入口封面
                  </Button>
                )}
                <Button variant="secondary" onClick={() => navigate('/smart-curation?create=collection')}>
                  <Sparkles className="h-4 w-4" />
                  按条件生成合集
                </Button>
                <Button variant="secondary" onClick={() => setCoverDialog({ mode: 'batch' })}>
                  <WandSparkles className="h-4 w-4" />
                  批量生成封面
                </Button>
              </>
            )}
            <Button variant="primary" onClick={() => setCreation({ step: 'name' })}>
              <Plus className="h-4 w-4" />
              新建合集
            </Button>
          </>
        }
      />

      {error && <AlertBanner tone="error">{error}</AlertBanner>}

      {isAdmin && curationLookupFailed && (
        <div
          role="status"
          className="mb-4 flex items-center justify-between gap-3 rounded-lg border border-warning/25 bg-warning-soft px-3.5 py-2.5 text-[13px] text-warning"
        >
          <div className="flex items-center gap-2 min-w-0">
            <AlertTriangle className="h-4 w-4 shrink-0" />
            <span className="min-w-0 break-words">读取智能编排绑定状态失败，暂不显示待接管分类，且已暂停编辑与删除操作</span>
          </div>
          <Button
            variant="secondary"
            size="sm"
            disabled={isBusy}
            onClick={() => void loadCollections(true)}
          >
            重试
          </Button>
        </div>
      )}

      {isAdmin && curationLookupLoaded && !curationLookupFailed && unadoptedCollections.length > 0 && (
        <Card className="mb-5 overflow-hidden border-warning/30 bg-warning-soft/35">
          <div className="flex flex-wrap items-center justify-between gap-3 px-4 py-3 border-b border-line">
            <div className="min-w-0">
              <div className="flex items-center gap-2 flex-wrap">
                <span className="text-[13.5px] font-semibold text-ink">
                  可接管的共享合集 ({unadoptedCollections.length})
                </span>
                <Badge tone="warning">待接管</Badge>
              </div>
              <p className="mt-0.5 text-xs text-ink-muted">
                共享静态合集可转为条件规则或绑定外部榜单。接管后保留原合集 ID 与封面，移至「扩展 → 智能编排」管理。
              </p>
            </div>
            <Button
              variant="ghost"
              size="sm"
              onClick={() => setUnadoptedOpen(open => !open)}
            >
              {unadoptedOpen ? '收起' : '展开'}
              {unadoptedOpen ? (
                <ChevronUp className="h-3.5 w-3.5" />
              ) : (
                <ChevronDown className="h-3.5 w-3.5" />
              )}
            </Button>
          </div>

          {unadoptedOpen && (
            <div className="divide-y divide-line bg-surface/80">
              {unadoptedCollections.map(col => {
                const active = selected?.Id === col.Id
                const rowPerms = getCollectionActionPermissions({
                  collection: col,
                  isAdmin,
                  curationLookupLoaded,
                  curationLookupFailed,
                  isUnadoptedSection: true,
                })
                return (
                  <div
                    key={col.Id}
                    onClick={() => selectCollection(col)}
                    className={cn(
                      'flex flex-col sm:flex-row sm:items-center justify-between gap-3 px-4 py-3 cursor-pointer transition-colors',
                      active ? 'bg-accent-soft/70' : 'hover:bg-subtle/60',
                    )}
                  >
                    <div className="flex items-center gap-3 min-w-0 flex-1">
                      {col.ImageTags?.Primary ? (
                        <div className="h-11 w-7 shrink-0 overflow-hidden rounded-md border border-line bg-subtle">
                          <SafeImage
                            src={itemImageUrl(col.Id, 'Primary', {
                              tag: col.ImageTags.Primary,
                              maxWidth: 120,
                            })}
                            alt={col.Name}
                            className="h-full w-full object-cover"
                            fallback={<Layers className="h-4 w-4 text-ink-faint" />}
                          />
                        </div>
                      ) : (
                        <Layers className="h-4 w-4 shrink-0 text-ink-faint" />
                      )}
                      <div className="min-w-0 flex-1">
                        <div className="flex items-center gap-2 flex-wrap">
                          <span className={cn('truncate text-sm font-medium', active ? 'text-accent' : 'text-ink')}>
                            {col.Name}
                          </span>
                          {typeof col.ChildCount === 'number' && (
                            <span className="text-xs text-ink-faint tabular-nums">{col.ChildCount} 项</span>
                          )}
                        </div>
                        {col.Overview?.trim() && (
                          <p className="mt-0.5 truncate text-xs text-ink-muted">{col.Overview}</p>
                        )}
                      </div>
                    </div>

                    <div
                      className="flex items-center gap-1.5 flex-wrap shrink-0"
                      onClick={event => event.stopPropagation()}
                    >
                      {rowPerms.canAdopt && (
                        <>
                          <Button
                            variant="secondary"
                            size="sm"
                            onClick={() =>
                              navigate(`/smart-curation?adopt=${encodeURIComponent(col.Id)}&mode=rule`)
                            }
                          >
                            <Sparkles className="h-3.5 w-3.5" />
                            转为条件规则
                          </Button>
                          <Button
                            variant="secondary"
                            size="sm"
                            onClick={() =>
                              navigate(`/smart-curation?adopt=${encodeURIComponent(col.Id)}&mode=external_list`)
                            }
                          >
                            <Globe className="h-3.5 w-3.5" />
                            绑定外部榜单
                          </Button>
                        </>
                      )}
                      {rowPerms.canDelete && (
                        <DeleteIconButton
                          title="删除"
                          onClick={() => void removeCollection(col, true)}
                        />
                      )}
                    </div>
                  </div>
                )
              })}
            </div>
          )}
        </Card>
      )}

      <div className="grid grid-cols-1 lg:grid-cols-[300px_minmax(0,1fr)] gap-5 items-start">
        <div>
          <Card className={cn('divide-y divide-line overflow-hidden transition-opacity duration-150', refreshing && hasLoaded && 'opacity-60')}>
            {loading && !hasLoaded ? (
              <LoadingState />
            ) : autoCollections.length === 0 ? (
              <EmptyState
                compact
                icon={<Layers className="h-5 w-5" />}
                title="暂无合集"
              />
            ) : (
              pagedAutoCollections.map(collection => {
                const active = selected?.Id === collection.Id
                const rowPerms = getCollectionActionPermissions({
                  collection,
                  isAdmin,
                  curationLookupLoaded,
                  curationLookupFailed,
                })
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
                    {rowPerms.canDelete && (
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
            totalPages={Math.ceil(autoCollections.length / PAGE_SIZE)}
            disabled={isBusy}
            onChange={setCollectionPage}
          />
        </div>

        <div>
          {!selected ? (
            <Card>
              <EmptyState icon={<Layers className="h-5 w-5" />} title="选择合集" />
            </Card>
          ) : (
            <div className="space-y-3">
              <div className="flex flex-wrap items-center justify-between gap-2">
                <div className="flex items-center gap-2 min-w-0 flex-wrap">
                  <h2 className="text-base font-semibold text-ink truncate">{selected.Name}</h2>
                  <Badge>{itemTotal}</Badge>
                  {selectedTmdbId && <Badge tone="accent">TMDB #{selectedTmdbId}</Badge>}
                </div>
                <div className="flex items-center gap-1.5 flex-wrap shrink-0">
                  {canEditSelectedMetadata && (
                    <Button
                      variant="secondary"
                      size="sm"
                      onClick={() => setEditingCollection(selected)}
                    >
                      <Pencil className="h-3.5 w-3.5" />
                      编辑信息
                    </Button>
                  )}
                  {isAdmin && (
                    <Button
                      variant="secondary"
                      size="sm"
                      onClick={() => setCoverDialog({ mode: 'single', key: `collection:${selected.Id}`, name: selected.Name })}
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

              {selected.Overview?.trim() && (
                <p className="text-xs leading-relaxed text-ink-muted whitespace-pre-line">
                  {selected.Overview}
                </p>
              )}

              <MediaItemList
                items={items}
                loading={itemsLoading}
                page={itemPage}
                total={itemTotal}
                onAdd={canManageItems ? () => setShowAddItems(true) : undefined}
                onRemove={canManageItems ? remove : undefined}
                onChange={next => loadItems(selected.Id, next)}
              />
            </div>
          )}
        </div>
      </div>

      {editingCollection && canEditSelectedMetadata && (
        <EditCollectionInfoModal
          key={editingCollection.Id}
          collection={editingCollection}
          onClose={() => setEditingCollection(null)}
          onSaved={patch => {
            setSelected(current =>
              current && current.Id === editingCollection.Id ? { ...current, ...patch } : current,
            )
            void loadCollections(false)
          }}
        />
      )}

      {creation?.step === 'name' && (
        <CreateNameDialog
          open
          title="新建合集"
          label="合集名称"
          nextLabel="选择媒体"
          onNext={name => setCreation({ step: 'media', name })}
          onClose={() => setCreation(null)}
        />
      )}

      {creation?.step === 'media' && (
        <MediaPickerModal
          title={`选择「${creation.name}」的媒体`}
          excludeIds={[]}
          submitLabel="创建合集"
          onClose={() => setCreation(null)}
          onSubmit={finishCreateCollection}
        />
      )}

      {showAddItems && selected && canManageItems && (
        <MediaPickerModal
          title={`添加到「${selected.Name}」`}
          excludeIds={items.map(item => item.Id)}
          submitLabel="添加"
          onClose={() => setShowAddItems(false)}
          onSubmit={addItems}
        />
      )}

      {isAdmin && (
        <CoverDialogs
          dialog={coverDialog}
          onChange={setCoverDialog}
          onSaved={invalidateCoverTargetCaches}
          onGenerated={() => {
            invalidateCoverTargetCaches()
            void loadCollections()
          }}
        />
      )}
    </div>
  )
}
