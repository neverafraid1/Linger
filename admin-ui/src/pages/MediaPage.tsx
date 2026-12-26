import { useEffect, useLayoutEffect, useMemo, useState, useCallback, useRef, type MouseEvent as ReactMouseEvent } from 'react'
import {
  ArrowDown,
  ArrowUp,
  ChevronRight,
  Film,
  Layers,
  ListVideo,
  Star,
  Tv,
  X,
} from 'lucide-react'
import { useLocation, useNavigate, useSearchParams } from 'react-router-dom'
import {
  api,
  subscribeAdminEvents,
  type BaseItem,
  type ItemCounts,
  type Library as ApiLibrary,
} from '../api'
import { useCurrentUser } from '../lib/useCurrentUser'
import { itemImageUrl } from '../lib/format'
import { useFeedback } from '../components/Feedback'
import ItemDetailModal, {
  ITEM_FIELDS,
  matchesMetadataRefreshEvent,
  type DetailTab,
} from '../components/ItemDetailModal'
import SafeImage from '../components/SafeImage'
import { mapSettledWithConcurrency } from '../concurrency'
import { Button, RefreshButton } from '../components/ui/button'
import { Input } from '../components/ui/input'
import { AlertBanner, Badge, Card, EmptyState, LoadingState, PageHeader, Pagination } from '../components/ui/primitives'
import { Select } from '../components/ui/select'
import { getCachedView, invalidateUserMediaStateCaches, setCachedView } from '../lib/viewCache'
import { cn } from '../lib/utils'

type Library = Pick<ApiLibrary, 'Id' | 'Name' | 'CollectionType'>

interface NavigationItem {
  Id: string
  Name: string
  Type: string
}

interface LibrarySection {
  library: Library
  items: BaseItem[]
  total: number
  page: number
}

interface MediaViewSnapshot {
  items: BaseItem[]
  librarySections: LibrarySection[]
  total: number
  page: number
  scrollTop: number
}

interface MediaRootCache {
  libraries: Library[]
  counts: ItemCounts | null
  librarySections: LibrarySection[]
}

const MEDIA_ROOT_CACHE_KEY = 'page:media:root'
const MEDIA_SNAPSHOTS_CACHE_KEY = 'page:media:snapshots'

function getSharedSnapshots(): Map<string, MediaViewSnapshot> {
  let map = getCachedView<Map<string, MediaViewSnapshot>>(MEDIA_SNAPSHOTS_CACHE_KEY)
  if (!map) {
    map = new Map<string, MediaViewSnapshot>()
    setCachedView(MEDIA_SNAPSHOTS_CACHE_KEY, map)
  }
  return map
}

function withoutNavigationParams(params: URLSearchParams) {
  const next = new URLSearchParams(params)
  for (const key of ['item', 'detail', 'tab', 'parent', 'page']) next.delete(key)
  return next
}

function mediaScrollContainer(): HTMLElement | null {
  return document.querySelector<HTMLElement>('.admin-main')
}

const BROWSE_FIELDS = [
  'RunTimeTicks',
  'OfficialRating',
  'CommunityRating',
  'UserData',
  'ChildCount',
  'Overview',
].join(',')

const SORT_OPTIONS = [
  { value: 'SortName', label: '名称' },
  { value: 'DateCreated', label: '添加时间' },
  { value: 'PremiereDate', label: '上映日期' },
  { value: 'CommunityRating', label: '评分' },
  { value: 'ProductionYear', label: '年份' },
]

const BOXSET_SORT_OPTIONS = [
  { value: 'Default', label: '默认顺序' },
  ...SORT_OPTIONS,
]

function ItemCard({ item, onClick, onContextMenu }: {
  item: BaseItem
  onClick: () => void
  onContextMenu: (event: ReactMouseEvent<HTMLDivElement>) => void
}) {
  const hasPoster = item.ImageTags?.Primary
  const imgUrl = hasPoster
    ? itemImageUrl(item.Id, 'Primary', { tag: hasPoster, maxHeight: 320, quality: 85 })
    : null

  return (
    <div
      onClick={onClick}
      onContextMenu={onContextMenu}
      className="group cursor-pointer overflow-hidden rounded-xl border border-line bg-surface transition-all duration-150 hover:-translate-y-0.5 hover:border-accent hover:shadow-lg"
    >
      <div className="relative aspect-[2/3] overflow-hidden bg-subtle">
        <SafeImage
          src={imgUrl}
          alt={item.Name}
          className="h-full w-full object-cover"
          loading="lazy"
          fallback={
            <div className="flex h-full w-full flex-col items-center justify-center gap-2 p-3 text-center text-ink-faint">
              {item.Type === 'Series'
                ? <Tv className="h-6 w-6" />
                : item.Type === 'BoxSet'
                  ? <Layers className="h-6 w-6" />
                  : <Film className="h-6 w-6" />}
              <span className="line-clamp-2 text-xs">{item.Name}</span>
            </div>
          }
        />
        {item.CommunityRating && (
          <div className="absolute right-1.5 top-1.5 inline-flex items-center gap-0.5 rounded-md bg-slate-950/75 px-1.5 py-0.5 text-[11px] font-medium text-amber-300 backdrop-blur-xs tabular-nums">
            <Star className="h-2.5 w-2.5 fill-amber-300" />
            {item.CommunityRating.toFixed(1)}
          </div>
        )}
      </div>
      <div className="px-2.5 py-2">
        <div className="truncate text-[13px] font-medium text-ink">{item.Name}</div>
        <div className="mt-0.5 flex items-center gap-1.5 text-[11.5px] text-ink-faint tabular-nums">
          <span>
            {item.Type === 'BoxSet' && typeof item.ChildCount === 'number'
              ? `${item.ChildCount} 项`
              : (item.ProductionYear || '')}
          </span>
          {item.OfficialRating && <Badge className="px-1.5 py-0 text-[10px]">{item.OfficialRating}</Badge>}
        </div>
      </div>
    </div>
  )
}

export default function MediaPage() {
  const { toast } = useFeedback()
  const { isAdmin } = useCurrentUser()
  const [searchParams, setSearchParams] = useSearchParams()
  const location = useLocation()
  const navigate = useNavigate()
  const rootCache = getCachedView<MediaRootCache>(MEDIA_ROOT_CACHE_KEY)
  const routeState = (location.state && typeof location.state === 'object')
    ? (location.state as { parentPreview?: BaseItem })
    : null
  const requestedLibraryId = searchParams.get('library')
  const requestedItemId = searchParams.get('item')
  const initialParentIds = searchParams.getAll('parent')
  const initialPreview = routeState?.parentPreview
    && initialParentIds.length > 0
    && routeState.parentPreview.Id === initialParentIds[initialParentIds.length - 1]
    ? routeState.parentPreview
    : null

  const [libraries, setLibraries] = useState<Library[]>(() => rootCache?.libraries || [])
  const [counts, setCounts] = useState<ItemCounts | null>(() => rootCache?.counts || null)
  const [librarySections, setLibrarySections] = useState<LibrarySection[]>(() => rootCache?.librarySections || [])
  const activeLibrary = useMemo(
    () => (requestedLibraryId ? libraries.find(l => l.Id === requestedLibraryId) || null : null),
    [libraries, requestedLibraryId],
  )
  const librariesKey = useMemo(
    () => libraries.map(l => `${l.Id}:${l.Name}:${l.CollectionType}`).join('|'),
    [libraries],
  )
  const [items, setItems] = useState<BaseItem[]>([])
  const [total, setTotal] = useState(0)
  const [loading, setLoading] = useState(false)
  const [page, setPage] = useState(0)
  const [sortBy, setSortBy] = useState('SortName')
  const [boxSetSortBy, setBoxSetSortBy] = useState('Default')
  const [sortOrder, setSortOrder] = useState<'Ascending' | 'Descending'>('Ascending')
  const [search, setSearch] = useState('')
  const [searchInput, setSearchInput] = useState('')
  const [detailModal, setDetailModal] = useState<{ id: string; item?: BaseItem; full?: boolean; tab: DetailTab } | null>(null)
  const [navigation, setNavigation] = useState<NavigationItem[]>(() => (
    initialPreview && initialParentIds.length === 1
      ? [{ Id: initialPreview.Id, Name: initialPreview.Name, Type: initialPreview.Type }]
      : []
  ))
  const [parentDetail, setParentDetail] = useState<BaseItem | null>(() => initialPreview)
  const [contextMenu, setContextMenu] = useState<{ item: BaseItem; library?: Library; x: number; y: number } | null>(null)
  const [errorMsg, setErrorMsg] = useState('')
  const [navigationError, setNavigationError] = useState('')
  const deepLinkParent = useRef<BaseItem | null>(null)
  const [navigationAttempt, setNavigationAttempt] = useState(0)
  const listRequest = useRef(0)
  const sectionRequests = useRef<Record<string, number>>({})
  const pendingContextRefreshes = useRef<Set<string>>(new Set())
  const appliedViewKey = useRef<string | null>(null)
  const PAGE_SIZE = 50
  const currentParent = navigation[navigation.length - 1]
  const requestedParentKey = searchParams.getAll('parent').join('\u001f')
  const navigationKey = navigation.map(parent => parent.Id).join('\u001f')
  const requestedDetailMode = searchParams.get('detail') === '1'
  const requestedTabParam = searchParams.get('tab')
  const requestedDetailTab: DetailTab = requestedTabParam === 'media'
    || requestedTabParam === 'people'
    || requestedTabParam === 'subtitles'
    || requestedTabParam === 'scrape'
    ? requestedTabParam
    : 'info'
  const entryOrigin = searchParams.get('origin')
  const requestedPageValue = Number.parseInt(searchParams.get('page') || '0', 10)
  const requestedPage = Number.isFinite(requestedPageValue) && requestedPageValue > 0
    ? requestedPageValue
    : 0
  const isBoxSetParent = currentParent?.Type === 'BoxSet'
  const effectiveSortKey = isBoxSetParent ? boxSetSortBy : sortBy
  const browseViewKey = JSON.stringify({
    library: requestedLibraryId || '',
    parents: requestedParentKey,
    page: requestedPage,
    sortBy: effectiveSortKey,
    sortOrder,
    search,
  })
  const activeBrowseKeyRef = useRef<string | null>(null)
  useLayoutEffect(() => {
    activeBrowseKeyRef.current = browseViewKey
    return () => { activeBrowseKeyRef.current = null }
  }, [browseViewKey])

  const hierarchyRoutePending = !navigationError && navigationKey !== requestedParentKey
  const showLibrarySections = !search && !activeLibrary && navigation.length === 0 && !requestedLibraryId && !requestedParentKey

  useEffect(() => {
    let active = true
    Promise.all([
      api.getUserViews(api.getCurrentUserId()),
      api.getItemCounts(),
    ]).then(([viewsResult, c]) => {
      if (!active) return
      const libs: Library[] = (viewsResult.Items || []).map(view => ({
        Id: view.Id,
        Name: view.Name,
        CollectionType: view.CollectionType || 'mixed',
      }))
      const nextKey = libs.map(l => `${l.Id}:${l.Name}:${l.CollectionType}`).join('|')
      setLibraries(prev => {
        const prevKey = prev.map(l => `${l.Id}:${l.Name}:${l.CollectionType}`).join('|')
        return prevKey === nextKey ? prev : libs
      })
      setCounts(c)
      const prev = getCachedView<MediaRootCache>(MEDIA_ROOT_CACHE_KEY)
      setCachedView<MediaRootCache>(MEDIA_ROOT_CACHE_KEY, {
        libraries: libs,
        counts: c,
        librarySections: prev?.librarySections.filter(section => libs.some(lib => lib.Id === section.library.Id)) ?? [],
      })
    }).catch(error => {
      if (active) setErrorMsg(error instanceof Error ? error.message : '媒体页面初始化失败')
    })
    return () => { active = false }
  }, [])

  useEffect(() => {
    setSearch('')
    setSearchInput('')
  }, [requestedLibraryId])

  useEffect(() => {
    setNavigationError('')
    const parentIds = requestedParentKey ? requestedParentKey.split('\u001f') : []
    if (parentIds.length === 0) {
      setNavigation([])
      setParentDetail(null)
      return
    }

    setNavigation(current => {
      let matching = 0
      while (matching < current.length
        && matching < parentIds.length
        && current[matching].Id === parentIds[matching]) {
        matching += 1
      }
      return current.slice(0, matching)
    })

    // A plain item link may already have resolved this series or season before the redirect.
    const resolved = deepLinkParent.current
    deepLinkParent.current = null
    if (parentIds.length === 1 && resolved?.Id === parentIds[0]) return
    let cancelled = false
    Promise.all(parentIds.map(id => api.getItem(id, ITEM_FIELDS)))
      .then(parents => {
        if (cancelled) return
        // Keep the route identifiers even when the API returns canonical IDs.
        setNavigation(parents.map((parent, index) => ({
          Id: parentIds[index],
          Name: parent.Name,
          Type: parent.Type,
        })))
        const lastParent = parents[parents.length - 1]
        if (lastParent) setParentDetail(lastParent)
        setPage(0)
      })
      .catch(error => {
        if (!cancelled) {
          setNavigation([])
          setParentDetail(null)
          setNavigationError(error instanceof Error && error.message ? error.message : '恢复媒体导航失败')
        }
      })

    return () => { cancelled = true }
  }, [requestedLibraryId, requestedParentKey, navigationAttempt])

  // Support direct deep links like /media?item=<id>
  useEffect(() => {
    if (!requestedItemId) return
    let cancelled = false
    if (requestedDetailMode) {
      setDetailModal(current => current?.id === requestedItemId
        ? { ...current, tab: requestedDetailTab }
        : { id: requestedItemId, tab: requestedDetailTab })
      return
    }
    api.getItem(requestedItemId, ITEM_FIELDS)
      .then(mediaItem => {
        if (cancelled) return
        if (mediaItem.Type === 'Series' || mediaItem.Type === 'Season' || mediaItem.Type === 'BoxSet') {
          setSearch('')
          setSearchInput('')
          setNavigation([{ Id: mediaItem.Id, Name: mediaItem.Name, Type: mediaItem.Type }])
          deepLinkParent.current = mediaItem
          setParentDetail(mediaItem)
          setPage(0)
          const nextParams = withoutNavigationParams(searchParams)
          nextParams.append('parent', mediaItem.Id)
          setSearchParams(nextParams, { replace: true })
        } else {
          setDetailModal({ id: mediaItem.Id, item: mediaItem, full: true, tab: requestedDetailTab })
        }
      })
      .catch(error => {
        if (!cancelled) toast.exception(error, '加载媒体详情失败')
      })
    return () => { cancelled = true }
  }, [requestedItemId, requestedDetailMode, requestedDetailTab, requestedLibraryId, searchParams, setSearchParams, toast])

  useEffect(() => () => {
    listRequest.current += 1
    pendingContextRefreshes.current.clear()
  }, [])

  function includeTypesForLibrary(library?: Library | null): string {
    const kind = library?.CollectionType?.toLowerCase()
    if (kind === 'tvshows') return 'Series'
    if (kind === 'movies') return 'Movie'
    if (kind === 'boxsets') return 'BoxSet'
    return 'Movie,Series'
  }

  function includeTypesForCurrentView(): string | undefined {
    if (search) return 'Movie,Series,Season,Episode'
    if (currentParent?.Type === 'Series') return 'Season'
    if (currentParent?.Type === 'Season') return 'Episode'
    if (currentParent?.Type === 'BoxSet') return undefined
    return includeTypesForLibrary(activeLibrary)
  }

  function rootTitle(): string {
    if (currentParent) return currentParent.Name
    if (activeLibrary) return activeLibrary.Name
    return '全部媒体库'
  }

  function rememberCurrentView() {
    if (hierarchyRoutePending || navigationError) return
    const snapshots = getSharedSnapshots()
    snapshots.set(browseViewKey, {
      items,
      librarySections,
      total,
      page,
      scrollTop: mediaScrollContainer()?.scrollTop || 0,
    })
    if (snapshots.size > 20) {
      const oldest = snapshots.keys().next().value
      if (oldest !== undefined) snapshots.delete(oldest)
    }
  }

  function restoreViewSnapshot(key: string): boolean {
    const snapshots = getSharedSnapshots()
    if (appliedViewKey.current === key) return snapshots.has(key)
    appliedViewKey.current = key
    const snapshot = snapshots.get(key)
    if (!snapshot) return false

    listRequest.current += 1
    setItems(snapshot.items)
    setLibrarySections(snapshot.librarySections)
    setTotal(snapshot.total)
    setPage(snapshot.page)
    setLoading(false)
    window.requestAnimationFrame(() => {
      window.requestAnimationFrame(() => {
        mediaScrollContainer()?.scrollTo({ top: snapshot.scrollTop })
      })
    })
    return true
  }

  const fetchLibrarySection = useCallback((library: Library, startIndex: number) => {
    const userId = api.getCurrentUserId()
    return api.getItems({
      ...(userId ? { UserId: userId } : {}),
      Recursive: false,
      ParentId: library.Id,
      SortBy: sortBy,
      SortOrder: sortOrder,
      StartIndex: startIndex,
      Limit: PAGE_SIZE,
      Fields: BROWSE_FIELDS,
      IncludeItemTypes: includeTypesForLibrary(library),
      ExcludeItemTypes: 'Folder,CollectionFolder',
    })
  }, [sortBy, sortOrder])

  const loadLibrarySections = useCallback((silent = false) => {
    const request = ++listRequest.current
    sectionRequests.current = {}
    if (!libraries.length) {
      setLibrarySections([])
      setTotal(0)
      setLoading(false)
      return
    }
    if (!silent) setLoading(true)
    setErrorMsg('')
    setPage(0)
    mapSettledWithConcurrency(libraries, 4, async library => {
      const data = await fetchLibrarySection(library, 0)
      return {
        library,
        items: data.Items || [],
        total: data.TotalRecordCount || 0,
        page: 0,
      }
    })
      .then(results => {
        if (request !== listRequest.current) return
        const sections = results.flatMap(result => result.status === 'fulfilled' ? [result.value] : [])
        setLibrarySections(sections)
        setItems([])
        setTotal(sections.reduce((sum, section) => sum + section.total, 0))
        if (sortBy === 'SortName' && sortOrder === 'Ascending') {
          const prev = getCachedView<MediaRootCache>(MEDIA_ROOT_CACHE_KEY)
          setCachedView<MediaRootCache>(MEDIA_ROOT_CACHE_KEY, {
            libraries: prev?.libraries || libraries,
            counts: prev?.counts || counts,
            librarySections: sections,
          })
        }
        const failure = results.find(result => result.status === 'rejected')
        setErrorMsg(failure ? '部分媒体库加载失败，请刷新重试' : '')
      })
      .catch(error => {
        if (request === listRequest.current) setErrorMsg(error instanceof Error ? error.message : '加载媒体库失败')
      })
      .finally(() => {
        if (request === listRequest.current) setLoading(false)
      })
  }, [libraries, counts, sortBy, sortOrder, fetchLibrarySection])

  async function loadLibrarySectionPage(library: Library, pageNum: number) {
    const request = (sectionRequests.current[library.Id] || 0) + 1
    sectionRequests.current[library.Id] = request
    try {
      const data = await fetchLibrarySection(library, pageNum * PAGE_SIZE)
      if (sectionRequests.current[library.Id] !== request) return
      setLibrarySections(sections => sections.map(section => section.library.Id === library.Id
        ? { ...section, items: data.Items || [], total: data.TotalRecordCount || 0, page: pageNum }
        : section))
    } catch (error) {
      if (sectionRequests.current[library.Id] === request) {
        toast.exception(error, '加载媒体库失败')
      }
    }
  }

  const loadItems = useCallback((pageNum: number, silent = false) => {
    const request = ++listRequest.current
    if (!silent) setLoading(true)
    setErrorMsg('')
    setPage(pageNum)
    const isOrderedTvParent = currentParent?.Type === 'Series' || currentParent?.Type === 'Season'
    const includeTypes = includeTypesForCurrentView()
    const params: Record<string, string | number | boolean> = {
      Recursive: !!search,
      StartIndex: pageNum * PAGE_SIZE,
      Limit: PAGE_SIZE,
      Fields: BROWSE_FIELDS,
      ExcludeItemTypes: 'Folder,CollectionFolder',
    }
    if (includeTypes) {
      params.IncludeItemTypes = includeTypes
    }
    if (currentParent?.Type === 'BoxSet') {
      if (boxSetSortBy !== 'Default') {
        params.SortBy = boxSetSortBy
        params.SortOrder = sortOrder
      }
    } else {
      params.SortBy = isOrderedTvParent ? 'IndexNumber' : sortBy
      params.SortOrder = isOrderedTvParent ? 'Ascending' : sortOrder
    }
    const userId = api.getCurrentUserId()
    if (userId) params.UserId = userId
    if (currentParent) {
      params.ParentId = currentParent.Id
    } else if (activeLibrary) {
      params.ParentId = activeLibrary.Id
    } else if (requestedLibraryId) {
      params.ParentId = requestedLibraryId
    }
    if (search) {
      params.SearchTerm = search
    }

    api.getItems(params)
      .then(d => {
        if (request !== listRequest.current) return
        setItems(d.Items || [])
        setTotal(d.TotalRecordCount || 0)
      })
      .catch(error => {
        if (request === listRequest.current) setErrorMsg(error instanceof Error ? error.message : '加载媒体失败')
      })
      .finally(() => {
        if (request === listRequest.current) setLoading(false)
      })
  }, [sortBy, boxSetSortBy, sortOrder, search, currentParent, activeLibrary, requestedLibraryId])

  useEffect(() => {
    if (navigationError) {
      listRequest.current += 1
      setLoading(false)
      return
    }
    if (hierarchyRoutePending) {
      if (!restoreViewSnapshot(browseViewKey)) {
        listRequest.current += 1
        setLoading(true)
      }
    } else if (showLibrarySections) {
      const restored = restoreViewSnapshot(browseViewKey)
      loadLibrarySections(restored)
    } else {
      const restored = restoreViewSnapshot(browseViewKey)
      loadItems(requestedPage, restored)
    }
  }, [librariesKey, sortBy, boxSetSortBy, sortOrder, search, currentParent?.Id, currentParent?.Type, activeLibrary?.Id, hierarchyRoutePending, navigationError, showLibrarySections, requestedPage, browseViewKey])

  useEffect(() => {
    if (!contextMenu) return
    const close = () => setContextMenu(null)
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === 'Escape') close()
    }
    window.addEventListener('click', close)
    window.addEventListener('keydown', onKeyDown)
    window.addEventListener('scroll', close, true)
    window.addEventListener('resize', close)
    return () => {
      window.removeEventListener('click', close)
      window.removeEventListener('keydown', onKeyDown)
      window.removeEventListener('scroll', close, true)
      window.removeEventListener('resize', close)
    }
  }, [contextMenu])

  function handleSearch(e: React.FormEvent) {
    e.preventDefault()
    const nextParams = withoutNavigationParams(searchParams)
    setNavigation([])
    setParentDetail(null)
    setSearch(searchInput)
    setSearchParams(nextParams, { replace: true })
  }

  function openItemDetail(item: BaseItem, tab: DetailTab = 'info') {
    setDetailModal({ id: item.Id, item, tab })
  }

  function handleItemClick(item: BaseItem, library?: Library) {
    if (!search && (item.Type === 'Series' || item.Type === 'Season' || item.Type === 'BoxSet')) {
      rememberCurrentView()
      const nextLibrary = library || activeLibrary
      const nextNavigation = [...navigation, { Id: item.Id, Name: item.Name, Type: item.Type }]
      const nextParams = withoutNavigationParams(searchParams)
      if (nextLibrary) nextParams.set('library', nextLibrary.Id)
      nextNavigation.forEach(parent => nextParams.append('parent', parent.Id))

      setNavigation(nextNavigation)
      setParentDetail(item)
      setPage(0)
      mediaScrollContainer()?.scrollTo({ top: 0 })
      setSearchParams(nextParams)
      return
    }
    openItemDetail(item, 'info')
  }

  function handleIdentifyClick(item: BaseItem) {
    openItemDetail(item, 'scrape')
  }

  function openContextMenu(item: BaseItem, event: ReactMouseEvent<HTMLDivElement>, library?: Library) {
    event.preventDefault()
    event.stopPropagation()
    const menuWidth = 220
    const menuHeight = 290
    setContextMenu({
      item,
      library,
      x: Math.max(8, Math.min(event.clientX, window.innerWidth - menuWidth - 8)),
      y: Math.max(8, Math.min(event.clientY, window.innerHeight - menuHeight - 8)),
    })
  }

  useEffect(() => {
    return subscribeAdminEvents(event => {
      if (event.MessageType !== 'MetadataRefreshCompleted') return
      const pending = pendingContextRefreshes.current
      if (pending.size === 0) return
      let matchedId: string | null = null
      for (const id of pending) {
        if (matchesMetadataRefreshEvent(event.Data, id)) {
          matchedId = id
          break
        }
      }
      if (!matchedId) return
      pending.delete(matchedId)
      const status = typeof event.Data?.Status === 'string' ? event.Data.Status : 'Completed'
      const error = typeof event.Data?.Error === 'string' ? event.Data.Error : ''
      if (status === 'Failed') toast.error(error || '元数据刷新失败')
      else toast.success('元数据刷新完成')
      invalidateUserMediaStateCaches()
      if (showLibrarySections) {
        loadLibrarySections()
      } else {
        loadItems(page)
      }
    })
  }, [loadItems, loadLibrarySections, page, showLibrarySections, toast])

  async function handleContextRefresh(item: BaseItem, replaceAll = false) {
    setContextMenu(null)
    pendingContextRefreshes.current.add(item.Id)
    try {
      const recursive = item.Type === 'Series' || item.Type === 'Season'
      await api.refreshItemMetadata(item.Id, replaceAll, recursive)
      invalidateUserMediaStateCaches()
      toast.info(replaceAll ? '重新刮削请求已提交' : '刷新元数据请求已提交')
    } catch (e) {
      pendingContextRefreshes.current.delete(item.Id)
      toast.exception(e, '刷新失败')
    }
  }

  async function handleUserState(item: BaseItem, field: 'favorite' | 'played') {
    setContextMenu(null)
    try {
      if (field === 'favorite') {
        await api.setFavorite(item.Id, !item.UserData?.IsFavorite)
        toast.success(item.UserData?.IsFavorite ? '已取消收藏' : '已添加到收藏')
      } else {
        await api.setPlayed(item.Id, !item.UserData?.Played)
        toast.success(item.UserData?.Played ? '已标记为未播放' : '已标记为已播放')
      }
      invalidateUserMediaStateCaches()
      if (activeBrowseKeyRef.current !== browseViewKey) return
      if (showLibrarySections) loadLibrarySections()
      else loadItems(page)
    } catch (error) {
      toast.exception(error, '更新用户状态失败')
    }
  }

  function goToNavigationIndex(index: number) {
    rememberCurrentView()
    if (index < 0 && !navigationError && !activeLibrary && entryOrigin === 'home') {
      navigate('/home')
      return
    }

    const nextNavigation = index < 0 ? [] : navigation.slice(0, index + 1)
    const nextParams = withoutNavigationParams(searchParams)
    if (activeLibrary) nextParams.set('library', activeLibrary.Id)
    nextNavigation.forEach(parent => nextParams.append('parent', parent.Id))

    setDetailModal(null)
    setPage(0)
    setNavigation(nextNavigation)
    if (nextNavigation.length === 0) setParentDetail(null)
    setSearchParams(nextParams)
  }

  function navigateToPage(pageNumber: number) {
    const nextParams = new URLSearchParams(searchParams)
    if (pageNumber > 0) nextParams.set('page', String(pageNumber))
    else nextParams.delete('page')
    mediaScrollContainer()?.scrollTo({ top: 0 })
    setSearchParams(nextParams)
  }

  function closeItemDetail() {
    setDetailModal(null)
    if (!requestedItemId) return
    const nextParams = new URLSearchParams(searchParams)
    nextParams.delete('item')
    nextParams.delete('detail')
    nextParams.delete('tab')
    setSearchParams(nextParams, { replace: true })
  }

  function handleRefresh() {
    getSharedSnapshots().clear()
    if (navigationError) {
      setNavigationAttempt(attempt => attempt + 1)
    } else if (showLibrarySections) {
      loadLibrarySections()
    } else {
      loadItems(page)
    }
  }

  function handleDetailRefresh() {
    invalidateUserMediaStateCaches()
    handleRefresh()
  }

  const totalPages = Math.ceil(total / PAGE_SIZE)
  const hasVisibleContent = showLibrarySections
    ? librarySections.some(section => section.items.length > 0)
    : items.length > 0

  return (
    <div>
      <PageHeader
        title="媒体浏览"
        actions={
          <RefreshButton onClick={handleRefresh} spinning={loading} disabled={loading} />
        }
      />

      {counts && (
        <div className="mb-5 grid grid-cols-3 gap-3">
          {[
            { label: '电影', value: counts.MovieCount ?? 0, icon: Film },
            { label: '剧集', value: counts.SeriesCount ?? 0, icon: Tv },
            { label: '单集', value: counts.EpisodeCount ?? 0, icon: ListVideo },
          ].map(stat => {
            const Icon = stat.icon
            return (
              <Card key={stat.label} className="flex items-center justify-between p-4">
                <div>
                  <div className="text-xs text-ink-muted">{stat.label}</div>
                  <div className="mt-0.5 text-xl font-bold text-ink tabular-nums">{stat.value.toLocaleString()}</div>
                </div>
                <div className="flex h-8 w-8 items-center justify-center rounded-lg bg-accent-soft text-accent">
                  <Icon className="h-4 w-4" />
                </div>
              </Card>
            )
          })}
        </div>
      )}

      <div className="mb-4 flex flex-wrap items-center gap-2">
        {(!currentParent || isBoxSetParent) && (
          <>
            <div className="w-36">
              <Select
                value={isBoxSetParent ? boxSetSortBy : sortBy}
                onValueChange={isBoxSetParent ? setBoxSetSortBy : setSortBy}
                options={isBoxSetParent ? BOXSET_SORT_OPTIONS : SORT_OPTIONS}
              />
            </div>
            {(!isBoxSetParent || boxSetSortBy !== 'Default') && (
              <Button
                variant="secondary"
                size="icon"
                onClick={() => setSortOrder(o => (o === 'Ascending' ? 'Descending' : 'Ascending'))}
                title={sortOrder === 'Ascending' ? '升序' : '降序'}
              >
                {sortOrder === 'Ascending' ? <ArrowUp className="h-4 w-4" /> : <ArrowDown className="h-4 w-4" />}
              </Button>
            )}
          </>
        )}

        <form onSubmit={handleSearch} className="ml-auto flex items-center gap-2">
          <div className="relative w-52">
            <Input
              value={searchInput}
              onChange={e => setSearchInput(e.target.value)}
              placeholder="筛选当前视图..."
              className="pr-8"
            />
            {(searchInput || search) && (
              <button
                type="button"
                aria-label="清空"
                onClick={() => { setSearch(''); setSearchInput('') }}
                className="absolute right-2 top-1/2 -translate-y-1/2 text-ink-faint hover:text-ink"
              >
                <X className="h-3.5 w-3.5" />
              </button>
            )}
          </div>
          <Button type="submit" variant="secondary" size="sm">搜索</Button>
        </form>
      </div>

      {(activeLibrary || navigation.length > 0) && (
        <div className="mb-4 flex flex-wrap items-center gap-1 text-xs">
          <Button variant="ghost" size="sm" onClick={() => goToNavigationIndex(-1)}>
            {activeLibrary?.Name || (entryOrigin === 'home' ? '首页' : '全部媒体库')}
          </Button>
          {navigation.map((node, index) => (
            <span key={node.Id} className="inline-flex items-center gap-1">
              <ChevronRight className="h-3.5 w-3.5 text-ink-faint" />
              <Button
                variant="ghost"
                size="sm"
                disabled={index === navigation.length - 1}
                onClick={() => goToNavigationIndex(index)}
              >
                {node.Name}
              </Button>
            </span>
          ))}
        </div>
      )}

      {!navigationError && errorMsg && <AlertBanner tone="error">{errorMsg}</AlertBanner>}

      {(currentParent || parentDetail) && parentDetail && (
        <section
          aria-label={`${parentDetail.Name}简介`}
          className="mb-6 flex flex-wrap items-start gap-5 border-b border-line pb-5"
        >
          <SafeImage
            src={
              parentDetail.ImageTags?.Primary
                ? itemImageUrl(parentDetail.Id, 'Primary', {
                    tag: parentDetail.ImageTags.Primary,
                    maxHeight: 300,
                    quality: 85,
                  })
                : null
            }
            alt={parentDetail.Name}
            className="h-44 w-28 shrink-0 rounded-lg border border-line object-cover bg-subtle"
            fallback={<div className="h-44 w-28 shrink-0 rounded-lg bg-subtle" />}
          />
          <div className="min-w-0 flex-1">
            <h2 className="text-xl font-bold text-ink">{parentDetail.Name}</h2>
            <div className="mt-1 flex items-center gap-3 text-xs text-ink-muted">
              {parentDetail.Type === 'BoxSet' && typeof parentDetail.ChildCount === 'number' && (
                <span>{parentDetail.ChildCount} 项</span>
              )}
              {parentDetail.ProductionYear && <span>{parentDetail.ProductionYear}</span>}
              {parentDetail.CommunityRating && (
                <span className="inline-flex items-center gap-1 text-accent">
                  <Star className="h-3 w-3 fill-current" />
                  {parentDetail.CommunityRating.toFixed(1)}
                </span>
              )}
            </div>
            {parentDetail.Overview && (
              <p className="mt-2.5 max-w-3xl whitespace-pre-wrap text-[13px] leading-relaxed text-ink-muted">
                {parentDetail.Overview}
              </p>
            )}
          </div>
        </section>
      )}

      {navigationError ? (
        <AlertBanner
          tone="error"
          action={
            <div className="flex shrink-0 gap-2">
              <Button variant="secondary" size="sm" onClick={handleRefresh}>重试</Button>
              <Button variant="secondary" size="sm" onClick={() => goToNavigationIndex(-1)}>
                返回媒体库
              </Button>
            </div>
          }
        >
          {navigationError}
        </AlertBanner>
      ) : loading && !hasVisibleContent ? (
        <LoadingState />
      ) : showLibrarySections ? (
        librarySections.length === 0 || librarySections.every(section => section.items.length === 0) ? (
          <Card>
            <EmptyState icon={<Film className="h-5 w-5" />} title="媒体库为空" />
          </Card>
        ) : (
          <div className={cn('space-y-8 transition-opacity duration-150', loading && 'opacity-60 pointer-events-none')}>
            {librarySections
              .filter(section => section.items.length > 0)
              .map(section => (
                <section key={section.library.Id}>
                  <div className="mb-3 flex items-center gap-2">
                    <h2 className="text-[16px] font-semibold text-ink">{section.library.Name}</h2>
                    <Badge>{section.total}</Badge>
                  </div>
                  <div className="grid grid-cols-2 sm:grid-cols-3 md:grid-cols-5 lg:grid-cols-6 xl:grid-cols-7 gap-3.5">
                    {section.items.map(item => (
                      <ItemCard
                        key={item.Id}
                        item={item}
                        onClick={() => handleItemClick(item, section.library)}
                        onContextMenu={event => openContextMenu(item, event, section.library)}
                      />
                    ))}
                  </div>
                  <Pagination
                    page={section.page}
                    totalPages={Math.ceil(section.total / PAGE_SIZE)}
                    onChange={next => void loadLibrarySectionPage(section.library, next)}
                  />
                </section>
              ))}
          </div>
        )
      ) : items.length === 0 ? (
        <Card>
          <EmptyState icon={<Film className="h-5 w-5" />} title={search ? `无“${search}”相关结果` : '暂无媒体'} />
        </Card>
      ) : (
        <div className={cn('transition-opacity duration-150', loading && 'opacity-60 pointer-events-none')}>
          <div className="mb-3 flex items-center gap-2 text-xs text-ink-muted">
            <span className="font-medium text-ink">{rootTitle()}</span>
            <Badge>{total}</Badge>
            {search && <span>· {search}</span>}
          </div>
          <div className="grid grid-cols-2 sm:grid-cols-3 md:grid-cols-5 lg:grid-cols-6 xl:grid-cols-7 gap-3.5">
            {items.map(item => (
              <ItemCard
                key={item.Id}
                item={item}
                onClick={() => handleItemClick(item)}
                onContextMenu={event => openContextMenu(item, event)}
              />
            ))}
          </div>
          <Pagination page={page} totalPages={totalPages} total={total} disabled={loading} onChange={navigateToPage} />
        </div>
      )}

      {contextMenu && (
        <div
          className="popover-anim fixed z-[450] w-52 rounded-xl border border-line-strong bg-surface p-1.5 shadow-xl"
          style={{ left: contextMenu.x, top: contextMenu.y }}
          onClick={event => event.stopPropagation()}
        >
          {(contextMenu.item.Type === 'Series' || contextMenu.item.Type === 'Season' || contextMenu.item.Type === 'BoxSet') && !search && (
            <button
              type="button"
              className="flex w-full items-center rounded-lg px-2.5 py-2 text-left text-[13px] text-ink hover:bg-subtle"
              onClick={() => {
                setContextMenu(null)
                handleItemClick(contextMenu.item, contextMenu.library)
              }}
            >
              打开
            </button>
          )}
          {isAdmin && contextMenu.item.Type !== 'BoxSet' && (
            <button
              type="button"
              className="flex w-full items-center rounded-lg px-2.5 py-2 text-left text-[13px] text-ink hover:bg-subtle"
              onClick={() => {
                setContextMenu(null)
                handleIdentifyClick(contextMenu.item)
              }}
            >
              识别
            </button>
          )}
          <button
            type="button"
            className="flex w-full items-center rounded-lg px-2.5 py-2 text-left text-[13px] text-ink hover:bg-subtle"
            onClick={() => void handleUserState(contextMenu.item, 'favorite')}
          >
            {contextMenu.item.UserData?.IsFavorite ? '取消收藏' : '收藏'}
          </button>
          {contextMenu.item.Type !== 'BoxSet' && (
            <button
              type="button"
              className="flex w-full items-center rounded-lg px-2.5 py-2 text-left text-[13px] text-ink hover:bg-subtle"
              onClick={() => void handleUserState(contextMenu.item, 'played')}
            >
              {contextMenu.item.UserData?.Played ? '标为未播放' : '标为已播放'}
            </button>
          )}
          <button
            type="button"
            className="flex w-full items-center rounded-lg px-2.5 py-2 text-left text-[13px] text-ink hover:bg-subtle"
            onClick={() => { setContextMenu(null); openItemDetail(contextMenu.item, 'info') }}
          >
            查看详情
          </button>
          {isAdmin && contextMenu.item.Type !== 'BoxSet' && (
            <>
              <button
                type="button"
                className="flex w-full items-center rounded-lg px-2.5 py-2 text-left text-[13px] text-ink hover:bg-subtle"
                onClick={() => void handleContextRefresh(contextMenu.item, false)}
              >
                刷新元数据
              </button>
              <div className="my-1 h-px bg-line" />
              <button
                type="button"
                className="flex w-full items-center rounded-lg px-2.5 py-2 text-left text-[13px] text-danger hover:bg-danger-soft"
                onClick={() => void handleContextRefresh(contextMenu.item, true)}
              >
                重新刮削（覆盖）
              </button>
            </>
          )}
        </div>
      )}

      {detailModal && (
        <ItemDetailModal
          key={detailModal.id}
          itemId={detailModal.id}
          initialItem={detailModal.item}
          initialItemComplete={detailModal.full}
          initialTab={detailModal.tab}
          onClose={closeItemDetail}
          onRefresh={handleDetailRefresh}
        />
      )}
    </div>
  )
}
