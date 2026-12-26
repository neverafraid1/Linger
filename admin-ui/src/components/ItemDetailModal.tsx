import { useCallback, useEffect, useRef, useState, type ChangeEvent } from 'react'
import {
  Check,
  Download,
  Film,
  RefreshCw,
  Search,
  Star,
  Tv,
  Upload,
} from 'lucide-react'
import { api, isAdminEventsConnected, subscribeAdminEvents, type BaseItem, type RemoteSearchResult, type RemoteSubtitle } from '../api'
import { useCurrentUser } from '../lib/useCurrentUser'
import { formatBytes, formatRuntime, itemImageUrl } from '../lib/format'
import SafeImage from './SafeImage'
import { useFeedback } from './Feedback'
import { Button, DeleteIconButton } from './ui/button'
import { Dialog, DialogContent, DialogHeader, DialogTitle } from './ui/dialog'
import { Field, Input } from './ui/input'
import { AlertBanner, Badge, LoadingState } from './ui/primitives'
import { Select } from './ui/select'
import { Tabs, TabsContent, TabsList, TabsTrigger } from './ui/tabs'
import { cn } from '../lib/utils'

export function matchesMetadataRefreshEvent(data: Record<string, unknown> | undefined, targetId: string): boolean {
  if (!data || !targetId) return false
  const itemId = typeof data.ItemId === 'string'
    ? data.ItemId
    : typeof data.ItemId === 'number'
      ? String(data.ItemId)
      : ''
  return targetId === itemId
}

export type DetailTab = 'info' | 'media' | 'people' | 'subtitles' | 'scrape'

export const ITEM_FIELDS = [
  'Overview',
  'RunTimeTicks',
  'OfficialRating',
  'CommunityRating',
  'Genres',
  'Studios',
  'People',
  'ProviderIds',
  'MediaStreams',
  'MediaSources',
  'Path',
  'Container',
  'Size',
  'Width',
  'Height',
  'Tagline',
  'ChildCount',
  'RecursiveItemCount',
  'EndDate',
  'Status',
  'DateModified',
].join(',')

const TYPE_LABELS: Record<string, string> = {
  Movie: '电影', Series: '剧集', Episode: '单集', Season: '季',
  MusicAlbum: '专辑', Audio: '音乐', Folder: '文件夹', CollectionFolder: '媒体库',
}

const LANG_MAP: Record<string, string> = {
  und: '',
  zho: '中文', chi: '中文', zh: '中文',
  eng: '英语', en: '英语',
  jpn: '日语', ja: '日语',
  kor: '韩语', ko: '韩语',
  fra: '法语', fre: '法语', fr: '法语',
  deu: '德语', ger: '德语', de: '德语',
  spa: '西班牙语', es: '西班牙语',
  por: '葡萄牙语', pt: '葡萄牙语',
  rus: '俄语', ru: '俄语',
  ita: '意大利语', it: '意大利语',
  ara: '阿拉伯语', ar: '阿拉伯语',
  tha: '泰语', th: '泰语',
  vie: '越南语', vi: '越南语',
}

function formatLanguage(lang?: string): string {
  if (!lang) return ''
  const mapped = LANG_MAP[lang.toLowerCase()]
  if (mapped === '') return ''
  return mapped || lang.toUpperCase()
}

const SEARCH_PROVIDER_OPTIONS = [
  { value: '', label: '全部' },
  { value: 'TheMovieDb', label: 'TMDB' },
  { value: 'TheTVDB', label: 'TVDB' },
  { value: 'Bangumi', label: 'Bangumi' },
]

function normalizeProviderKey(name?: string): string {
  const key = (name || '').trim().toLowerCase()
  if (key === 'themoviedb' || key === 'tmdb') return 'themoviedb'
  if (key === 'thetvdb' || key === 'the tvdb' || key === 'tvdb') return 'thetvdb'
  if (key === 'bangumi' || key === 'bgm') return 'bangumi'
  return key
}

function formatSearchProviderLabel(name?: string): string {
  const key = normalizeProviderKey(name)
  if (key === 'themoviedb') return 'TMDB'
  if (key === 'thetvdb') return 'TVDB'
  if (key === 'bangumi') return 'Bangumi'
  return name || ''
}

function resultProviderLabel(result: RemoteSearchResult): string {
  const fromName = formatSearchProviderLabel(result.SearchProviderName)
  if (fromName) return fromName
  if (result.ProviderIds?.Bangumi) return 'Bangumi'
  if (result.ProviderIds?.Tmdb) return 'TMDB'
  if (result.ProviderIds?.Tvdb) return 'TVDB'
  return ''
}

function matchesSearchProvider(result: RemoteSearchResult, filter: string): boolean {
  if (!filter) return true
  const target = normalizeProviderKey(filter)
  const resultProvider = normalizeProviderKey(result.SearchProviderName)
  if (resultProvider) return resultProvider === target
  if (target === 'themoviedb') return Boolean(result.ProviderIds?.Tmdb)
  if (target === 'thetvdb') return Boolean(result.ProviderIds?.Tvdb)
  if (target === 'bangumi') return Boolean(result.ProviderIds?.Bangumi)
  return false
}

function bangumiExternalUrl(itemType: string, rawId?: string): string | undefined {
  const id = rawId?.trim()
  if (!id || !/^\d+$/.test(id)) return undefined
  return itemType === 'Episode'
    ? `https://bgm.tv/ep/${encodeURIComponent(id)}`
    : `https://bgm.tv/subject/${encodeURIComponent(id)}`
}

function toBaseItem(itemId: string, candidate?: Partial<BaseItem> | null): BaseItem | null {
  if (!candidate) return null
  return {
    ...candidate,
    Id: candidate.Id || itemId,
    Name: candidate.Name || '',
    Type: candidate.Type || 'Movie',
  }
}

interface ItemDetailModalProps {
  itemId: string
  initialItem?: Partial<BaseItem> | null
  initialItemComplete?: boolean
  initialTab?: DetailTab
  onClose: () => void
  onRefresh?: () => void
}

export default function ItemDetailModal({
  itemId,
  initialItem,
  initialItemComplete = false,
  initialTab = 'info',
  onClose,
  onRefresh,
}: ItemDetailModalProps) {
  const { confirm } = useFeedback()
  const { isAdmin } = useCurrentUser()
  const clampTab = useCallback(
    (tab: DetailTab): DetailTab => (!isAdmin && tab === 'scrape' ? 'info' : tab),
    [isAdmin],
  )
  const [item, setItem] = useState<BaseItem | null>(() => toBaseItem(itemId, initialItem))
  const [detailLoading, setDetailLoading] = useState(true)
  const [detailError, setDetailError] = useState('')
  const [activeTab, setActiveTab] = useState<DetailTab>(() => clampTab(initialTab))
  const [scraping, setScraping] = useState(false)
  const [scrapeMsg, setScrapeMsg] = useState('')
  const [scrapeError, setScrapeError] = useState('')
  const [searchResults, setSearchResults] = useState<RemoteSearchResult[]>([])
  const searchSeqRef = useRef(0)
  const seriesLookup = useRef<string | null>(null)
  const searchEdited = useRef(false)
  const [searching, setSearching] = useState(false)
  const [searchProvider, setSearchProvider] = useState('')
  const [searchName, setSearchName] = useState('')
  const [searchYear, setSearchYear] = useState('')
  const [tmdbId, setTmdbId] = useState('')
  const [tvdbId, setTvdbId] = useState('')
  const [imdbId, setImdbId] = useState('')
  const [bangumiId, setBangumiId] = useState('')
  const [subtitleLanguage, setSubtitleLanguage] = useState('chi')
  const [subtitleResults, setSubtitleResults] = useState<RemoteSubtitle[]>([])
  const [subtitleBusy, setSubtitleBusy] = useState(false)
  const [subtitleMessage, setSubtitleMessage] = useState('')
  const [subtitleError, setSubtitleError] = useState('')
  const [recursiveRefresh, setRecursiveRefresh] = useState(false)
  const mounted = useRef(true)
  const detailRequestSeq = useRef(0)
  const initialItemRef = useRef(initialItem)
  initialItemRef.current = initialItem
  const tabBodyRef = useRef<HTMLDivElement>(null)

  useEffect(() => {
    mounted.current = true
    return () => { mounted.current = false }
  }, [])

  useEffect(() => {
    setActiveTab(clampTab(initialTab))
  }, [clampTab, initialTab, itemId])

  useEffect(() => {
    if (tabBodyRef.current) tabBodyRef.current.scrollTop = 0
  }, [activeTab])

  const loadDetail = useCallback(async (showSpinner = false) => {
    const seq = ++detailRequestSeq.current
    if (showSpinner) setDetailLoading(true)
    setDetailError('')
    try {
      const full = await api.getItem(itemId, ITEM_FIELDS)
      if (!mounted.current || seq !== detailRequestSeq.current) return
      setItem(full)
    } catch (error) {
      if (!mounted.current || seq !== detailRequestSeq.current) return
      setDetailError(error instanceof Error ? error.message : '加载媒体详情失败')
    } finally {
      if (mounted.current && seq === detailRequestSeq.current) setDetailLoading(false)
    }
  }, [itemId])

  const resetSearch = useCallback(() => {
    searchSeqRef.current++
    setSearching(false)
    setSearchResults([])
  }, [])

  useEffect(() => {
    const preview = toBaseItem(itemId, initialItemRef.current)
    setItem(preview)
    setScrapeMsg('')
    setScrapeError('')
    setSearchProvider('')
    setSubtitleMessage('')
    setSubtitleError('')
    setSubtitleResults([])
    resetSearch()
    seriesLookup.current = null
    searchEdited.current = false
    if (initialItemComplete && preview?.Id === itemId) {
      detailRequestSeq.current++
      setDetailLoading(false)
      setDetailError('')
    } else {
      void loadDetail(!preview)
    }
  }, [itemId, initialItemComplete, loadDetail, resetSearch])

  useEffect(() => {
    if (!item) return
    const initialIdentifyName = (item.Type === 'Episode' || item.Type === 'Season')
      ? (item.SeriesName || item.Name)
      : item.Name
    if (!searchEdited.current) {
      setSearchName(initialIdentifyName)
      setSearchYear(item.ProductionYear?.toString() || '')
      resetSearch()
    }
    setTmdbId(item.ProviderIds?.Tmdb || '')
    setTvdbId(item.ProviderIds?.Tvdb || '')
    setImdbId(item.ProviderIds?.Imdb || '')
    setBangumiId(item.ProviderIds?.Bangumi || '')
    setRecursiveRefresh(item.Type === 'Series' || item.Type === 'Season')
  }, [resetSearch, item?.Id, item?.Name, item?.ProductionYear, item?.Type, item?.SeriesId, item?.SeriesName, item?.ProviderIds?.Tmdb, item?.ProviderIds?.Tvdb, item?.ProviderIds?.Imdb, item?.ProviderIds?.Bangumi])

  useEffect(() => {
    if (!isAdmin || activeTab !== 'scrape' || detailLoading || item?.Id !== itemId) return
    if (item.Type !== 'Episode' && item.Type !== 'Season') return
    if (searchEdited.current || !item.SeriesId || seriesLookup.current === item.SeriesId) return
    seriesLookup.current = item.SeriesId
    const seq = searchSeqRef.current
    void api.getItem(item.SeriesId, 'ProductionYear').then(series => {
      if (!mounted.current || seq !== searchSeqRef.current) return
      if (series.Name) setSearchName(series.Name)
      if (series.ProductionYear) setSearchYear(String(series.ProductionYear))
    }).catch(() => undefined)
  }, [isAdmin, activeTab, detailLoading, itemId, item?.Id, item?.Type, item?.SeriesId])

  const notifyRefresh = useCallback(() => {
    void loadDetail(false)
    onRefresh?.()
  }, [loadDetail, onRefresh])

  const backdropUrl = item?.BackdropImageTags?.[0]
    ? itemImageUrl(item.Id, 'Backdrop', { tag: item.BackdropImageTags[0], maxWidth: 1200, quality: 80 })
    : null
  const posterUrl = item?.ImageTags?.Primary
    ? itemImageUrl(item.Id, 'Primary', { tag: item.ImageTags.Primary, maxHeight: 400, quality: 85 })
    : null
  const canProbeMedia = isAdmin && !!item && (item.Type === 'Movie' || item.Type === 'Episode') && Boolean(item.Path)
  const canRefreshChildren = !!item && (item.Type === 'Series' || item.Type === 'Season')

  async function runAndWaitForRefresh(trigger: () => Promise<void>, watchMediaStreams = false) {
    if (!item) return
    const successText = watchMediaStreams ? '媒体探测完成' : '刮削完成'
    const startOverview = item.Overview
    const startRating = item.CommunityRating
    const startStreamCount = item.MediaStreams?.length || 0
    const startDateModified = item.DateModified

    let resolveEvent: ((result: { status: string; error: string }) => void) | null = null
    const eventPromise = new Promise<{ status: string; error: string }>(resolve => {
      resolveEvent = resolve
    })
    const unsubscribe = subscribeAdminEvents(event => {
      if (event.MessageType !== 'MetadataRefreshCompleted') return
      if (!matchesMetadataRefreshEvent(event.Data, item.Id)) return
      resolveEvent?.({
        status: typeof event.Data?.Status === 'string' ? event.Data.Status : 'Completed',
        error: typeof event.Data?.Error === 'string' ? event.Data.Error : '',
      })
    })

    let lastCheckError = ''
    const checkItemUpdated = async (): Promise<boolean> => {
      try {
        const updated = await api.getItem(
          item.Id,
          'Overview,CommunityRating,ProviderIds,ImageTags,MediaStreams,MediaSources,Path,Container,Size,Width,Height,RunTimeTicks,DateModified',
        )
        if (!mounted.current) return true
        const providerChanged = Boolean(
          updated.ProviderIds
          && Object.keys(updated.ProviderIds).length > 0
          && JSON.stringify(updated.ProviderIds) !== JSON.stringify(item.ProviderIds || {}),
        )
        const modified = Boolean(updated.DateModified && updated.DateModified !== startDateModified)
        const metadataChanged = modified || updated.Overview !== startOverview || updated.CommunityRating !== startRating || providerChanged
        const streamCount = updated.MediaStreams?.length || 0
        const mediaChanged = modified || streamCount !== startStreamCount
        return watchMediaStreams ? mediaChanged : metadataChanged
      } catch (reason) {
        lastCheckError = reason instanceof Error ? reason.message : String(reason)
        return false
      }
    }

    try {
      await trigger()
      if (!mounted.current) return

      const wsResult = await new Promise<{ status: string; error: string } | null>(resolve => {
        let settled = false
        let fallbackTimer: number | undefined
        const done = (value: { status: string; error: string } | null) => {
          if (settled) return
          settled = true
          if (timeoutTimer !== undefined) window.clearTimeout(timeoutTimer)
          if (fallbackTimer !== undefined) window.clearTimeout(fallbackTimer)
          resolve(value)
        }

        const timeoutTimer = window.setTimeout(() => done(null), 20_000)
        void eventPromise.then(done)

        const scheduleFallback = (attempt: number) => {
          if (settled || !mounted.current) return
          if (isAdminEventsConnected()) {
            fallbackTimer = window.setTimeout(() => scheduleFallback(attempt), 3000)
            return
          }
          if (attempt >= 8) {
            done(null)
            return
          }
          fallbackTimer = window.setTimeout(async () => {
            if (settled || !mounted.current) return
            if (await checkItemUpdated()) {
              done({ status: 'Completed', error: '' })
              return
            }
            scheduleFallback(attempt + 1)
          }, attempt === 0 ? 1000 : 2000)
        }

        scheduleFallback(0)
      })

      if (!mounted.current) return

      if (wsResult) {
        if (wsResult.status === 'Failed') {
          setScrapeMsg('')
          setScrapeError(wsResult.error || '后台处理失败，请检查服务器日志')
          notifyRefresh()
          return
        }
        setScrapeMsg(successText)
        notifyRefresh()
        return
      }

      if (await checkItemUpdated()) {
        if (!mounted.current) return
        setScrapeMsg(successText)
        notifyRefresh()
        return
      }

      if (!mounted.current) return
      if (lastCheckError) {
        setScrapeMsg('')
        setScrapeError(`无法确认刷新状态：${lastCheckError}`)
      } else {
        setScrapeMsg(watchMediaStreams
          ? '扫描请求已提交，但暂未检测到媒体流变化；请检查文件路径/权限或服务器日志'
          : '刷新请求已提交，暂未检测到元数据变化')
      }
      notifyRefresh()
    } finally {
      unsubscribe()
    }
  }

  async function runScrape(trigger: () => Promise<void>, watchMediaStreams?: boolean) {
    setScraping(true)
    setScrapeMsg(watchMediaStreams ? '扫描中，请稍候...' : '刮削中，请稍候...')
    setScrapeError('')
    try {
      await runAndWaitForRefresh(trigger, watchMediaStreams)
    } catch (e: unknown) {
      setScrapeMsg('')
      setScrapeError(e instanceof Error ? e.message : String(e))
    } finally {
      setScraping(false)
    }
  }

  async function handleScrape(replaceAll = false) {
    if (!item) return
    await runScrape(() => api.refreshItemMetadata(item.Id, replaceAll, canRefreshChildren && recursiveRefresh))
  }

  function editSearch() {
    searchEdited.current = true
    resetSearch()
  }

  async function handleSearch() {
    if (!item || searching || !searchName.trim()) return
    searchEdited.current = true
    const seq = ++searchSeqRef.current
    setSearchResults([])
    setSearching(true)
    setScrapeError('')
    try {
      const type = ['Series', 'Season', 'Episode'].includes(item.Type) ? 'Series' : 'Movie'
      const year = searchYear ? parseInt(searchYear) : undefined
      const results = await api.searchRemote(
        type,
        searchName,
        year,
        item.Id,
        searchProvider || undefined,
      )
      if (!mounted.current || seq !== searchSeqRef.current) return
      setSearchResults(results)
      const matched = searchProvider
        ? results.filter(result => matchesSearchProvider(result, searchProvider))
        : results
      if (matched.length === 0) {
        setScrapeError(
          searchProvider === 'Bangumi'
            ? '未找到 Bangumi 匹配结果。请修改搜索词、年份后重试。'
            : '未找到匹配结果。请修改搜索词、年份后重试。',
        )
      }
    } catch (e) {
      if (!mounted.current || seq !== searchSeqRef.current) return
      setScrapeError(e instanceof Error ? e.message : '搜索失败')
    } finally {
      if (mounted.current && seq === searchSeqRef.current) setSearching(false)
    }
  }

  async function handleApply(providerIds: Record<string, string>, fromSeriesSearch = false) {
    if (!item) return
    await runScrape(() => api.applySearchResult(item.Id, providerIds, fromSeriesSearch ? 'Series' : undefined))
  }

  async function handleMediaProbe() {
    if (!item || !canProbeMedia) return
    await runScrape(() => api.refreshItemMetadata(item.Id, false), true)
  }

  async function handleApplyIds() {
    const providerIds: Record<string, string> = {}
    if (tmdbId.trim()) providerIds['Tmdb'] = tmdbId.trim()
    if (tvdbId.trim()) providerIds['Tvdb'] = tvdbId.trim()
    if (imdbId.trim()) providerIds['Imdb'] = imdbId.trim()
    if (bangumiId.trim()) providerIds['Bangumi'] = bangumiId.trim()
    if (Object.keys(providerIds).length === 0) return
    await handleApply(providerIds)
  }

  const visibleSearchResults = searchProvider
    ? searchResults.filter(result => matchesSearchProvider(result, searchProvider))
    : searchResults

  const videoStream = item?.MediaStreams?.find(s => s.Type === 'Video')
  const audioStreams = item?.MediaStreams?.filter(s => s.Type === 'Audio') || []
  const subtitleStreams = item?.MediaStreams?.filter(s => s.Type === 'Subtitle') || []

  async function refreshSubtitles(message: string) {
    setSubtitleMessage(message)
    setSubtitleResults([])
    notifyRefresh()
  }

  async function handleSubtitleSearch() {
    if (!item) return
    setSubtitleBusy(true); setSubtitleError(''); setSubtitleMessage('')
    try {
      const results = await api.searchRemoteSubtitles(item.Id, subtitleLanguage)
      setSubtitleResults(results)
      if (results.length === 0) setSubtitleMessage('没有找到匹配的字幕')
    } catch (error) {
      setSubtitleError(error instanceof Error ? error.message : '字幕搜索失败')
    } finally {
      setSubtitleBusy(false)
    }
  }

  async function runSubtitleMutation(mutate: () => Promise<void>, message: string, fallback: string) {
    setSubtitleBusy(true)
    setSubtitleError('')
    setSubtitleMessage('')
    try {
      await mutate()
      await refreshSubtitles(message)
    } catch (error) {
      setSubtitleError(error instanceof Error ? error.message : fallback)
    } finally {
      setSubtitleBusy(false)
    }
  }

  async function handleSubtitleDownload(result: RemoteSubtitle) {
    if (!item) return
    await runSubtitleMutation(
      () => api.downloadRemoteSubtitle(item.Id, result.Id),
      '字幕已下载并添加到媒体信息',
      '字幕下载失败',
    )
  }

  async function handleSubtitleUpload(event: ChangeEvent<HTMLInputElement>) {
    if (!item) return
    const file = event.target.files?.[0]
    event.target.value = ''
    if (!file) return
    await runSubtitleMutation(
      () => api.uploadSubtitle(item.Id, file, subtitleLanguage),
      '字幕已上传并添加到媒体信息',
      '字幕上传失败',
    )
  }

  async function handleSubtitleDelete(index?: number) {
    if (!item || index === undefined) return
    const ok = await confirm({ title: '删除外部字幕', confirmLabel: '删除', danger: true })
    if (!ok) return
    await runSubtitleMutation(() => api.deleteSubtitle(item.Id, index), '字幕已删除', '字幕删除失败')
  }

  const tagline = item?.TagLine || item?.Tagline || item?.Taglines?.[0]

  return (
    <Dialog open onOpenChange={open => { if (!open) onClose() }}>
      <DialogContent className="w-[min(820px,calc(100vw-32px))] h-[min(760px,88vh)] p-0 flex flex-col overflow-hidden">
        {!item ? (
          <div className="flex flex-1 flex-col">
            <div className="px-6 pt-5 pb-3 border-b border-line shrink-0">
              <DialogHeader className="mb-0">
                <DialogTitle>媒体详情</DialogTitle>
              </DialogHeader>
            </div>
            <div className="flex-1 flex items-center justify-center p-6">
              {detailError ? <AlertBanner tone="error">{detailError}</AlertBanner> : <LoadingState />}
            </div>
          </div>
        ) : (
          <>
            {backdropUrl && (
              <div
                className="relative h-40 shrink-0 bg-cover bg-center"
                style={{ backgroundImage: `url("${backdropUrl}")` }}
              >
                <div className="absolute inset-0 bg-gradient-to-b from-slate-950/20 via-transparent to-surface" />
              </div>
            )}

            <div className="px-6 pt-5 pb-3 border-b border-line shrink-0">
              <div className="flex gap-4">
                <SafeImage
                  src={posterUrl}
                  alt={item.Name}
                  className="h-36 w-24 shrink-0 rounded-lg border border-line object-cover"
                  fallback={
                    <div className="flex h-36 w-24 shrink-0 items-center justify-center rounded-lg border border-line bg-subtle text-ink-faint">
                      {item.Type === 'Series' ? <Tv className="h-7 w-7" /> : <Film className="h-7 w-7" />}
                    </div>
                  }
                />
                <div className="min-w-0 flex-1 pr-7">
                  <DialogHeader className="mb-1.5 pr-0">
                    <DialogTitle className="text-lg">{item.Name}</DialogTitle>
                  </DialogHeader>
                  {tagline && <p className="mb-2 text-xs italic text-ink-muted">{tagline}</p>}
                  <div className="mb-2 flex flex-wrap gap-1.5">
                    {item.ProductionYear && <Badge>{item.ProductionYear}</Badge>}
                    {item.OfficialRating && <Badge>{item.OfficialRating}</Badge>}
                    {item.CommunityRating && (
                      <Badge tone="accent">
                        <Star className="h-3 w-3 fill-current" />
                        {item.CommunityRating.toFixed(1)}
                      </Badge>
                    )}
                    {item.RunTimeTicks && <Badge>{formatRuntime(item.RunTimeTicks, 'zh')}</Badge>}
                    <Badge>{TYPE_LABELS[item.Type] || item.Type}</Badge>
                    {item.Container && <Badge>{item.Container.toUpperCase()}</Badge>}
                  </div>
                  {item.Genres && item.Genres.length > 0 && (
                    <div className="mb-2 flex flex-wrap gap-1">
                      {item.Genres.map(g => <Badge key={g}>{g}</Badge>)}
                    </div>
                  )}
                  {item.Overview && (
                    <p className="line-clamp-3 text-xs leading-relaxed text-ink-muted">{item.Overview}</p>
                  )}
                </div>
              </div>
            </div>

            <Tabs
              value={activeTab}
              onValueChange={v => setActiveTab(v as DetailTab)}
              className="flex min-h-0 flex-1 flex-col"
            >
              <div className="px-6 border-b border-line shrink-0 bg-surface">
                <TabsList className="border-b-0">
                  <TabsTrigger value="info">基本信息</TabsTrigger>
                  <TabsTrigger value="media">媒体信息</TabsTrigger>
                  <TabsTrigger value="people">演职人员</TabsTrigger>
                  {(item.Type === 'Movie' || item.Type === 'Episode') && (
                    <TabsTrigger value="subtitles">字幕</TabsTrigger>
                  )}
                  {isAdmin && <TabsTrigger value="scrape">识别</TabsTrigger>}
                </TabsList>
              </div>

              <div ref={tabBodyRef} className="flex-1 overflow-y-auto px-6 py-5">
                {detailError && <AlertBanner tone="error">{detailError}</AlertBanner>}

                <TabsContent value="info">
                  <div className="divide-y divide-line text-[13px]">
                    {([
                      { label: 'ID', value: item.Id, mono: true },
                      { label: '类型', value: TYPE_LABELS[item.Type] || item.Type },
                      { label: '年份', value: item.ProductionYear || '-' },
                      { label: '评分', value: item.CommunityRating ? `${item.CommunityRating.toFixed(1)} / 10` : '-' },
                      { label: '分级', value: item.OfficialRating || '-' },
                      { label: '时长', value: item.RunTimeTicks ? formatRuntime(item.RunTimeTicks, 'zh') : '-' },
                      { label: '文件大小', value: formatBytes(item.Size, { zeroAsEmpty: true, empty: '-' }) },
                      { label: '文件路径', value: item.Path || '-', mono: true },
                      { label: 'TMDB', value: item.ProviderIds?.Tmdb || '-', mono: true },
                      { label: 'IMDB', value: item.ProviderIds?.Imdb || '-', mono: true },
                      { label: 'TVDB', value: item.ProviderIds?.Tvdb || '-', mono: true },
                      {
                        label: 'Bangumi',
                        value: item.ProviderIds?.Bangumi || '-',
                        mono: true,
                        href: bangumiExternalUrl(item.Type, item.ProviderIds?.Bangumi),
                      },
                      ...(item.Studios && item.Studios.length > 0
                        ? [{ label: '制作公司', value: item.Studios.map(s => s.Name).join(', ') }]
                        : []),
                    ] as Array<{ label: string; value: string | number; mono?: boolean; href?: string }>).map(row => (
                      <div key={row.label} className="grid grid-cols-[96px_minmax(0,1fr)] gap-3 py-2">
                        <span className="text-ink-faint">{row.label}</span>
                        <span className={cn('text-ink break-all', row.mono && 'font-mono text-xs')}>
                          {row.href ? (
                            <a
                              href={row.href}
                              target="_blank"
                              rel="noopener noreferrer"
                              className="text-accent hover:underline"
                            >
                              {String(row.value)}
                            </a>
                          ) : (
                            String(row.value)
                          )}
                        </span>
                      </div>
                    ))}
                  </div>
                </TabsContent>

                <TabsContent value="media" className="space-y-4">
                  {detailLoading && !item.MediaStreams ? (
                    <LoadingState />
                  ) : (
                    <>
                      {videoStream && (
                        <div className="space-y-1.5">
                          <div className="text-xs font-semibold text-ink-muted">视频</div>
                          <div className="flex flex-wrap gap-4 rounded-xl border border-line bg-canvas/40 px-4 py-2.5 text-[13px]">
                            {videoStream.Codec && <span><span className="text-ink-faint">编码 </span>{videoStream.Codec.toUpperCase()}</span>}
                            {videoStream.Width && videoStream.Height && (
                              <span><span className="text-ink-faint">分辨率 </span>{videoStream.Width}×{videoStream.Height}</span>
                            )}
                            {videoStream.AverageFrameRate && (
                              <span><span className="text-ink-faint">帧率 </span>{videoStream.AverageFrameRate.toFixed(2)} fps</span>
                            )}
                          </div>
                        </div>
                      )}

                      {audioStreams.length > 0 && (
                        <div className="space-y-1.5">
                          <div className="text-xs font-semibold text-ink-muted">音频</div>
                          <div className="space-y-1.5">
                            {audioStreams.map((s, i) => (
                              <div key={i} className="flex flex-wrap items-center gap-4 rounded-xl border border-line bg-canvas/40 px-4 py-2.5 text-[13px]">
                                {s.Codec && <span><span className="text-ink-faint">编码 </span>{s.Codec.toUpperCase()}</span>}
                                {s.Channels && <span><span className="text-ink-faint">声道 </span>{s.Channels}</span>}
                                {s.SampleRate && <span><span className="text-ink-faint">采样率 </span>{s.SampleRate} Hz</span>}
                                {formatLanguage(s.Language) && <span><span className="text-ink-faint">语言 </span>{formatLanguage(s.Language)}</span>}
                                {s.IsDefault && <Badge tone="accent">默认</Badge>}
                              </div>
                            ))}
                          </div>
                        </div>
                      )}

                      {subtitleStreams.length > 0 && (
                        <div className="space-y-1.5">
                          <div className="text-xs font-semibold text-ink-muted">字幕</div>
                          <div className="space-y-1.5">
                            {subtitleStreams.map((s, i) => (
                              <div key={i} className="flex flex-wrap items-center gap-4 rounded-xl border border-line bg-canvas/40 px-4 py-2.5 text-[13px]">
                                {s.Codec && <span>{s.Codec.toUpperCase()}</span>}
                                {formatLanguage(s.Language) && <span>{formatLanguage(s.Language)}</span>}
                                {s.Title && <span className="text-ink-muted">{s.Title}</span>}
                                {s.IsDefault && <Badge tone="accent">默认</Badge>}
                              </div>
                            ))}
                          </div>
                        </div>
                      )}

                      {!videoStream && audioStreams.length === 0 && subtitleStreams.length === 0 && (
                        <div className="py-6 text-center text-xs text-ink-faint">暂无媒体流信息</div>
                      )}

                      {canProbeMedia && (
                        <div className="flex flex-wrap items-center gap-3 pt-2 border-t border-line">
                          <Button variant="secondary" size="sm" disabled={scraping} onClick={() => void handleMediaProbe()}>
                            <RefreshCw className={cn('h-3.5 w-3.5', scraping && 'animate-spin')} />
                            {videoStream || audioStreams.length > 0 ? '重新探测媒体信息' : '探测媒体信息'}
                          </Button>
                          {scrapeMsg && <span className="text-xs text-accent">{scrapeMsg}</span>}
                          {scrapeError && <span className="text-xs text-danger">{scrapeError}</span>}
                        </div>
                      )}
                    </>
                  )}
                </TabsContent>

                <TabsContent value="people">
                  {detailLoading && !item.People ? (
                    <LoadingState />
                  ) : item.People && item.People.length > 0 ? (
                    <div className="grid grid-cols-2 sm:grid-cols-3 md:grid-cols-4 gap-2.5">
                      {item.People.slice(0, 24).map((p, i) => (
                        <div key={i} className="rounded-xl border border-line bg-canvas/40 px-3 py-2.5">
                          <div className="truncate text-[13px] font-medium text-ink">{p.Name}</div>
                          <div className="truncate text-xs text-ink-faint">{p.Role || p.Type || '-'}</div>
                        </div>
                      ))}
                    </div>
                  ) : (
                    <div className="py-8 text-center text-xs text-ink-faint">暂无演职人员</div>
                  )}
                </TabsContent>

                <TabsContent value="subtitles" className="space-y-4">
                  <div className="flex flex-wrap items-center gap-2">
                    <div className="w-32">
                      <Select
                        value={subtitleLanguage}
                        onValueChange={setSubtitleLanguage}
                        aria-label="字幕语言"
                        options={[
                          { value: 'chi', label: '简体中文' },
                          { value: 'zht', label: '繁体中文' },
                          { value: 'eng', label: '英语' },
                          { value: 'jpn', label: '日语' },
                          { value: 'kor', label: '韩语' },
                        ]}
                      />
                    </div>
                    <Button variant="primary" size="sm" onClick={() => void handleSubtitleSearch()} disabled={subtitleBusy}>
                      <Search className="h-3.5 w-3.5" />
                      搜索字幕
                    </Button>
                    {isAdmin && (
                      <label className="inline-flex h-8 items-center gap-1.5 rounded-md border border-line-strong bg-subtle px-3 text-xs font-medium text-ink cursor-pointer hover:bg-muted-bg">
                        <Upload className="h-3.5 w-3.5" />
                        上传字幕
                        <input
                          type="file"
                          accept=".srt,.ass,.ssa,.vtt,.webvtt,.sub,.smi,.ttml,application/x-subrip,text/vtt,text/plain"
                          hidden
                          onChange={handleSubtitleUpload}
                          disabled={subtitleBusy}
                        />
                      </label>
                    )}
                  </div>

                  {subtitleError && <AlertBanner tone="error">{subtitleError}</AlertBanner>}
                  {subtitleMessage && <AlertBanner tone="info">{subtitleMessage}</AlertBanner>}

                  <div className="space-y-2">
                    <div className="text-xs font-semibold text-ink-muted">已有字幕 ({subtitleStreams.length})</div>
                    {subtitleStreams.length === 0 ? (
                      <div className="text-xs text-ink-faint">暂无字幕</div>
                    ) : (
                      <div className="rounded-xl border border-line bg-canvas/40 divide-y divide-line">
                        {subtitleStreams.map((stream, index) => (
                          <div key={`${stream.Index ?? index}-${stream.Title || ''}`} className="flex items-center justify-between gap-3 px-3.5 py-2.5">
                            <div className="min-w-0">
                              <div className="truncate text-[13px] font-medium text-ink">
                                {stream.Title || `${formatLanguage(stream.Language) || '未知语言'}字幕`}
                              </div>
                              <div className="text-xs text-ink-faint">
                                {formatLanguage(stream.Language) || '未知语言'} · {(stream.Codec || 'subtitle').toUpperCase()} · {stream.IsExternal ? '外部' : '内嵌'}
                              </div>
                            </div>
                            {isAdmin && stream.IsExternal && (
                              <DeleteIconButton
                                title="删除外部字幕"
                                onClick={() => void handleSubtitleDelete(stream.Index)}
                                disabled={subtitleBusy}
                              />
                            )}
                          </div>
                        ))}
                      </div>
                    )}
                  </div>

                  {subtitleResults.length > 0 && (
                    <div className="space-y-2">
                      <div className="text-xs font-semibold text-ink-muted">搜索结果 ({subtitleResults.length})</div>
                      <div className="rounded-xl border border-line bg-canvas/40 divide-y divide-line">
                        {subtitleResults.map(result => (
                          <div key={result.Id} className="flex items-center justify-between gap-3 px-3.5 py-2.5">
                            <div className="min-w-0">
                              <div className="truncate text-[13px] font-medium text-ink">{result.Name}</div>
                              <div className="text-xs text-ink-faint">
                                {formatLanguage(result.Language) || result.Language || '未知语言'} · {result.Format.toUpperCase()}
                                {result.DownloadCount ? ` · ${result.DownloadCount} 次下载` : ''}
                                {result.IsHearingImpaired ? ' · 听障' : ''}
                              </div>
                            </div>
                            <Button variant="ghost" size="icon-sm" title="下载" onClick={() => void handleSubtitleDownload(result)} disabled={subtitleBusy}>
                              <Download className="h-4 w-4" />
                            </Button>
                          </div>
                        ))}
                      </div>
                    </div>
                  )}
                </TabsContent>

                {isAdmin && <TabsContent value="scrape" className="space-y-5">
                  <div className="flex flex-wrap items-center gap-2">
                    {canRefreshChildren && (
                      <label className="mr-2 inline-flex items-center gap-2 text-xs text-ink-muted cursor-pointer">
                        <input
                          type="checkbox"
                          className="h-4 w-4 accent-sky-500"
                          checked={recursiveRefresh}
                          onChange={e => setRecursiveRefresh(e.target.checked)}
                        />
                        包含子项目
                      </label>
                    )}
                    <Button variant="secondary" size="sm" disabled={scraping} onClick={() => void handleScrape(false)}>
                      <RefreshCw className={cn('h-3.5 w-3.5', scraping && 'animate-spin')} />
                      刷新元数据
                    </Button>
                    <Button variant="danger-subtle" size="sm" disabled={scraping} onClick={() => void handleScrape(true)}>
                      重新刮削
                    </Button>
                  </div>

                  {scrapeMsg && <AlertBanner tone="info">{scrapeMsg}</AlertBanner>}
                  {scrapeError && <AlertBanner tone="error">{scrapeError}</AlertBanner>}

                  <div className="space-y-3 rounded-xl border border-line bg-canvas/40 p-4">
                    <div className="text-xs font-semibold text-ink-muted">指定 Provider ID</div>
                    <div className="grid grid-cols-1 sm:grid-cols-2 lg:grid-cols-4 gap-2.5">
                      <Field label="TheMovieDb">
                        <Input value={tmdbId} onChange={e => setTmdbId(e.target.value)} placeholder="TMDB ID" />
                      </Field>
                      <Field label="TheTVDB">
                        <Input value={tvdbId} onChange={e => setTvdbId(e.target.value)} placeholder="TVDB ID" />
                      </Field>
                      <Field label="IMDb">
                        <Input value={imdbId} onChange={e => setImdbId(e.target.value)} placeholder="tt0000000" />
                      </Field>
                      <Field label="Bangumi">
                        <Input value={bangumiId} onChange={e => setBangumiId(e.target.value)} placeholder="Bangumi ID" />
                      </Field>
                    </div>
                    <Button
                      variant="secondary"
                      size="sm"
                      disabled={scraping || (!tmdbId.trim() && !tvdbId.trim() && !imdbId.trim() && !bangumiId.trim())}
                      onClick={() => void handleApplyIds()}
                    >
                      <Check className="h-3.5 w-3.5" />
                      应用 ID 并刮削
                    </Button>
                  </div>

                  <div className="space-y-3 rounded-xl border border-line bg-canvas/40 p-4">
                    <div className="text-xs font-semibold text-ink-muted">搜索匹配</div>
                    <div className="flex flex-wrap sm:flex-nowrap gap-2">
                      <div className="w-28 shrink-0">
                        <Select
                          value={searchProvider}
                          onValueChange={value => {
                            setSearchProvider(value)
                            setScrapeError('')
                          }}
                          aria-label="元数据源"
                          options={SEARCH_PROVIDER_OPTIONS}
                        />
                      </div>
                      <Input
                        value={searchName}
                        onChange={e => { editSearch(); setSearchName(e.target.value) }}
                        placeholder="名称"
                        className="min-w-0 flex-1"
                        onKeyDown={e => e.key === 'Enter' && void handleSearch()}
                      />
                      <Input
                        value={searchYear}
                        onChange={e => { editSearch(); setSearchYear(e.target.value) }}
                        placeholder="年份"
                        className="w-24 shrink-0"
                        onKeyDown={e => e.key === 'Enter' && void handleSearch()}
                      />
                      <Button variant="secondary" disabled={searching} onClick={() => void handleSearch()} className="shrink-0">
                        {searching ? '搜索中...' : '搜索'}
                      </Button>
                    </div>

                    {visibleSearchResults.length > 0 && (
                      <div className="max-h-72 space-y-2 overflow-y-auto pt-1">
                        {visibleSearchResults.map((r, i) => {
                          const providerLabel = resultProviderLabel(r)
                          return (
                            <div key={i} className="flex items-center gap-3 rounded-lg border border-line bg-surface p-2.5">
                              <SafeImage
                                src={r.ImageUrl}
                                alt={r.Name}
                                className="h-14 w-9 shrink-0 rounded object-cover"
                                fallback={<div className="h-14 w-9 shrink-0 rounded bg-subtle" />}
                              />
                              <div className="min-w-0 flex-1">
                                <div className="flex items-center gap-1.5 min-w-0">
                                  <div className="truncate text-[13px] font-semibold text-ink">{r.Name}</div>
                                  {providerLabel && (
                                    <Badge
                                      tone={providerLabel === 'Bangumi' ? 'accent' : 'neutral'}
                                      className="shrink-0"
                                    >
                                      {providerLabel}
                                    </Badge>
                                  )}
                                </div>
                                <div className="mt-0.5 flex flex-wrap items-center gap-x-2 gap-y-0.5 text-xs text-ink-faint">
                                  {r.ProductionYear && <span>{r.ProductionYear}</span>}
                                  {r.ProviderIds?.Tmdb && <span className="font-mono">TMDB:{r.ProviderIds.Tmdb}</span>}
                                  {r.ProviderIds?.Tvdb && <span className="font-mono">TVDB:{r.ProviderIds.Tvdb}</span>}
                                  {r.ProviderIds?.Bangumi && <span className="font-mono">BGM:{r.ProviderIds.Bangumi}</span>}
                                  {r.ProviderIds?.Imdb && <span className="font-mono">{r.ProviderIds.Imdb}</span>}
                                </div>
                                {r.Overview && <div className="mt-0.5 truncate text-xs text-ink-muted">{r.Overview}</div>}
                              </div>
                              <Button
                                variant="secondary"
                                size="sm"
                                disabled={scraping}
                                onClick={() => void handleApply(r.ProviderIds, item.Type === 'Episode' || item.Type === 'Season')}
                              >
                                应用
                              </Button>
                            </div>
                          )
                        })}
                      </div>
                    )}

                    {searchResults.length > 0 && visibleSearchResults.length === 0 && !scrapeError && (
                      <div className="py-3 text-center text-xs text-ink-faint">
                        当前来源下无匹配结果，可切换来源或修改搜索词后重试。
                      </div>
                    )}
                  </div>
                </TabsContent>}
              </div>
            </Tabs>
          </>
        )}
      </DialogContent>
    </Dialog>
  )
}
