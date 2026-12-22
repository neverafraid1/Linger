import { useCallback, useEffect, useState } from 'react'
import { useNavigate } from 'react-router-dom'
import { Film, RefreshCw, Star } from 'lucide-react'
import { api, type BaseItem } from '../api'
import { formatRuntime, itemImageUrl } from '../lib/format'
import ItemDetailModal from '../components/ItemDetailModal'
import SafeImage from '../components/SafeImage'
import { Button } from '../components/ui/button'
import { AlertBanner, Card, EmptyState, LoadingState } from '../components/ui/primitives'
import { getCachedView, setCachedView } from '../lib/viewCache'
import { cn } from '../lib/utils'

const ITEM_FIELDS = ['Overview', 'RunTimeTicks', 'OfficialRating', 'CommunityRating', 'UserData'].join(',')
const HOME_CACHE_KEY = 'page:home'

interface HomeSnapshot {
  views: BaseItem[]
  resume: BaseItem[]
  nextUp: BaseItem[]
  latest: BaseItem[]
  movies: BaseItem[]
  series: BaseItem[]
}

type OpenItemHandler = (item: BaseItem) => void | Promise<void>

function itemSubtitle(item: BaseItem) {
  if (item.Type === 'Episode') {
    const season = item.ParentIndexNumber ? `S${item.ParentIndexNumber}` : ''
    const episode = item.IndexNumber ? `E${item.IndexNumber}` : ''
    return [item.SeriesName, `${season}${episode}`].filter(Boolean).join(' · ')
  }
  return [item.ProductionYear, formatRuntime(item.RunTimeTicks)].filter(Boolean).join(' · ')
}

function posterUrl(item: BaseItem, height = 420) {
  if (item.ImageTags?.Primary) {
    return itemImageUrl(item.Id, 'Primary', { tag: item.ImageTags.Primary, maxHeight: height, quality: 86 })
  }
  const seriesImageItemId = item.SeriesPrimaryImageItemId || item.SeriesId
  if (seriesImageItemId && item.SeriesPrimaryImageTag) {
    return itemImageUrl(seriesImageItemId, 'Primary', {
      tag: item.SeriesPrimaryImageTag,
      maxHeight: height,
      quality: 86,
    })
  }
  return ''
}

function libraryImageUrl(view: BaseItem) {
  if (!view.ImageTags?.Primary) return ''
  return itemImageUrl(view.Id, 'Primary', { tag: view.ImageTags.Primary, maxWidth: 440, quality: 86 })
}

function backdropUrl(item: BaseItem, width = 1200) {
  if (item.BackdropImageTags?.length) {
    return itemImageUrl(item.Id, 'Backdrop', { tag: item.BackdropImageTags[0], maxWidth: width, quality: 84 })
  }
  if (item.ParentBackdropItemId && item.ParentBackdropImageTags?.length) {
    return itemImageUrl(item.ParentBackdropItemId, 'Backdrop', {
      tag: item.ParentBackdropImageTags[0],
      maxWidth: width,
      quality: 84,
    })
  }
  return posterUrl(item, 700)
}

function progressPercent(item: BaseItem) {
  const percent = item.UserData?.PlayedPercentage
    ?? (item.RunTimeTicks ? ((item.UserData?.PlaybackPositionTicks ?? 0) / item.RunTimeTicks) * 100 : 0)
  return Math.min(100, Math.max(0, percent))
}

function MediaPoster({ item, onOpen }: { item: BaseItem; onOpen: OpenItemHandler }) {
  const image = posterUrl(item)
  const progress = progressPercent(item)
  return (
    <button
      type="button"
      onClick={() => onOpen(item)}
      title={item.Name}
      className="group w-[144px] sm:w-[156px] shrink-0 text-left focus:outline-none"
    >
      <div className="relative aspect-[2/3] w-full overflow-hidden rounded-lg border border-line bg-subtle transition-all duration-150 group-hover:-translate-y-0.5 group-hover:border-accent group-hover:shadow-lg">
        <SafeImage
          src={image}
          alt={item.Name}
          loading="lazy"
          className="h-full w-full object-cover"
          fallback={
            <div className="flex h-full w-full items-center justify-center p-3 text-center text-xs font-medium text-ink-faint">
              {item.Name}
            </div>
          }
        />
        {progress > 0 && (
          <div className="absolute inset-x-0 bottom-0 h-1 bg-black/55">
            <div className="h-full bg-accent" style={{ width: `${progress}%` }} />
          </div>
        )}
      </div>
      <div className="mt-2 truncate text-[13px] font-medium text-ink">{item.Name}</div>
      <div className="truncate text-[11.5px] text-ink-muted">{itemSubtitle(item)}</div>
    </button>
  )
}

function LandscapeTile({ item, onOpen }: { item: BaseItem; onOpen: OpenItemHandler }) {
  const image = backdropUrl(item, 720)
  const progress = progressPercent(item)
  return (
    <button
      type="button"
      onClick={() => onOpen(item)}
      title={item.Name}
      className="group w-[260px] sm:w-[296px] shrink-0 text-left focus:outline-none"
    >
      <div className="relative aspect-video w-full overflow-hidden rounded-lg border border-line bg-subtle transition-all duration-150 group-hover:-translate-y-0.5 group-hover:border-accent group-hover:shadow-lg">
        <SafeImage
          src={image}
          alt={item.Name}
          loading="lazy"
          className="h-full w-full object-cover"
          fallback={
            <div className="flex h-full w-full items-center justify-center p-3 text-center text-xs font-medium text-ink-faint">
              {item.Name}
            </div>
          }
        />
        {progress > 0 && (
          <div className="absolute inset-x-0 bottom-0 h-1 bg-black/55">
            <div className="h-full bg-accent" style={{ width: `${progress}%` }} />
          </div>
        )}
      </div>
      <div className="mt-2 truncate text-[13px] font-medium text-ink">
        {item.SeriesName ? `${item.SeriesName} · ${item.Name}` : item.Name}
      </div>
      <div className="truncate text-[11.5px] text-ink-muted">{itemSubtitle(item)}</div>
    </button>
  )
}

function MediaRow({
  title,
  items,
  landscape = false,
  onOpen,
}: {
  title: string
  items: BaseItem[]
  landscape?: boolean
  onOpen: OpenItemHandler
}) {
  if (!items.length) return null
  return (
    <section className="space-y-3">
      <h2 className="text-[15px] font-semibold tracking-tight text-ink">{title}</h2>
      <div className="flex gap-3.5 overflow-x-auto pb-2">
        {items.map(item =>
          landscape ? (
            <LandscapeTile key={item.Id} item={item} onOpen={onOpen} />
          ) : (
            <MediaPoster key={item.Id} item={item} onOpen={onOpen} />
          ),
        )}
      </div>
    </section>
  )
}

export default function HomePage() {
  const navigate = useNavigate()
  const cached = getCachedView<HomeSnapshot>(HOME_CACHE_KEY)
  const [views, setViews] = useState<BaseItem[]>(() => cached?.views || [])
  const [resume, setResume] = useState<BaseItem[]>(() => cached?.resume || [])
  const [nextUp, setNextUp] = useState<BaseItem[]>(() => cached?.nextUp || [])
  const [latest, setLatest] = useState<BaseItem[]>(() => cached?.latest || [])
  const [movies, setMovies] = useState<BaseItem[]>(() => cached?.movies || [])
  const [series, setSeries] = useState<BaseItem[]>(() => cached?.series || [])
  const [hasLoaded, setHasLoaded] = useState(() => Boolean(cached))
  const [refreshing, setRefreshing] = useState(false)
  const [error, setError] = useState('')
  const [warning, setWarning] = useState('')
  const [detailItem, setDetailItem] = useState<BaseItem | null>(null)

  const loadHome = useCallback(async () => {
    setRefreshing(true)
    setError('')
    setWarning('')
    try {
      const userId = api.getCurrentUserId()
      const partialFailures: string[] = []
      const [viewsResult, resumeResult, nextUpResult, latestResult, movieResult, seriesResult] = await Promise.all([
        api.getUserViews(userId),
        api.getResumeItems(userId, 16, ITEM_FIELDS).catch(() => {
          partialFailures.push('继续观看')
          return { Items: [], TotalRecordCount: 0 }
        }),
        api.getNextUp(userId, 16, ITEM_FIELDS).catch(() => {
          partialFailures.push('下一集')
          return { Items: [], TotalRecordCount: 0 }
        }),
        api.getLatestItems(userId, { Limit: 24, IncludeItemTypes: 'Movie,Episode,Series', Fields: ITEM_FIELDS }),
        api.getItems({ UserId: userId, Recursive: true, IncludeItemTypes: 'Movie', SortBy: 'DateCreated', SortOrder: 'Descending', Limit: 24, Fields: ITEM_FIELDS }),
        api.getItems({ UserId: userId, Recursive: true, IncludeItemTypes: 'Series', SortBy: 'SortName', SortOrder: 'Ascending', Limit: 24, Fields: ITEM_FIELDS }),
      ])
      const snapshot: HomeSnapshot = {
        views: viewsResult.Items || [],
        resume: resumeResult.Items || [],
        nextUp: nextUpResult.Items || [],
        latest: latestResult || [],
        movies: movieResult.Items || [],
        series: seriesResult.Items || [],
      }
      setViews(snapshot.views)
      setResume(snapshot.resume)
      setNextUp(snapshot.nextUp)
      setLatest(snapshot.latest)
      setMovies(snapshot.movies)
      setSeries(snapshot.series)
      setCachedView(HOME_CACHE_KEY, snapshot)
      setHasLoaded(true)
      if (partialFailures.length > 0) {
        setWarning(`部分栏目加载失败：${partialFailures.join('、')}`)
      }
    } catch (e) {
      setError(e instanceof Error ? e.message : '加载失败')
    } finally {
      setRefreshing(false)
    }
  }, [])

  useEffect(() => { void loadHome() }, [loadHome])

  function openLibrary(view: BaseItem) {
    navigate(`/media?library=${encodeURIComponent(view.Id)}&origin=home`)
  }

  const openItemDetail = useCallback(
    (item: BaseItem) => {
      if (item.Type === 'Series' || item.Type === 'Season') {
        navigate(`/media?parent=${encodeURIComponent(item.Id)}&origin=home`, {
          state: { parentPreview: item },
        })
        return
      }
      setDetailItem(item)
    },
    [navigate],
  )

  const hero = resume[0] || latest[0] || movies[0] || series[0]

  if (!hasLoaded && refreshing) return <LoadingState />
  if (!hasLoaded && error) return <AlertBanner tone="error">{error}</AlertBanner>

  return (
    <div className="space-y-7 pb-8">
      {error && <AlertBanner tone="error">{error}</AlertBanner>}
      {warning && <AlertBanner tone="error">{warning}</AlertBanner>}

      {hero && (
        <section
          className="relative min-h-[300px] sm:min-h-[340px] overflow-hidden rounded-2xl border border-line bg-surface bg-cover bg-center"
          style={backdropUrl(hero, 1800) ? { backgroundImage: `url(${backdropUrl(hero, 1800)})` } : undefined}
        >
          <div className="absolute inset-0 bg-gradient-to-r from-slate-950/90 via-slate-950/60 to-slate-950/15" />
          <div className="absolute inset-0 bg-gradient-to-t from-slate-950/80 via-transparent to-transparent" />
          <div className="relative z-10 max-w-xl px-6 py-10 sm:px-10 sm:py-12 text-white">
            <div className="mb-2 text-[11px] font-semibold uppercase tracking-widest text-sky-300">
              {hero.Type === 'Episode' ? '继续观看' : '推荐'}
            </div>
            <h1 className="text-2xl sm:text-4xl font-bold tracking-tight leading-tight">
              {hero.SeriesName || hero.Name}
            </h1>
            {hero.SeriesName && <div className="mt-1 text-base font-medium text-white/80">{hero.Name}</div>}
            <div className="mt-2.5 flex flex-wrap items-center gap-3 text-xs text-white/75">
              {hero.ProductionYear && <span>{hero.ProductionYear}</span>}
              {hero.CommunityRating && (
                <span className="inline-flex items-center gap-1">
                  <Star className="h-3.5 w-3.5 fill-amber-400 text-amber-400" />
                  {hero.CommunityRating.toFixed(1)}
                </span>
              )}
              {hero.RunTimeTicks && <span>{formatRuntime(hero.RunTimeTicks)}</span>}
            </div>
            {hero.Overview && (
              <p className="mt-3 line-clamp-3 text-[13.5px] leading-relaxed text-white/75">{hero.Overview}</p>
            )}
            <div className="mt-5">
              <Button
                variant="secondary"
                className="bg-white/15 border-white/25 text-white hover:bg-white/25 backdrop-blur-sm"
                onClick={() => void openItemDetail(hero)}
              >
                查看详情
              </Button>
            </div>
          </div>
        </section>
      )}

      {views.length > 0 && (
        <section className="space-y-3">
          <div className="flex items-center justify-between">
            <h2 className="text-[15px] font-semibold tracking-tight text-ink">媒体库</h2>
            <Button variant="ghost" size="sm" onClick={() => void loadHome()} disabled={refreshing}>
              <RefreshCw className={cn('h-3.5 w-3.5', refreshing && 'animate-spin')} />
              刷新
            </Button>
          </div>
          <div className="flex gap-3 overflow-x-auto pb-1">
            {views.map(view => (
              <button
                key={view.Id}
                type="button"
                onClick={() => openLibrary(view)}
                className="group flex h-[74px] w-[228px] shrink-0 overflow-hidden rounded-xl border border-line bg-surface text-left transition-colors hover:border-accent"
              >
                <div className="h-full w-24 shrink-0 bg-subtle overflow-hidden">
                  <SafeImage
                    src={libraryImageUrl(view)}
                    alt={view.Name}
                    loading="lazy"
                    className="h-full w-full object-cover"
                    fallback={
                      <div className="flex h-full w-full items-center justify-center text-lg font-bold text-ink-faint">
                        {view.Name.slice(0, 1)}
                      </div>
                    }
                  />
                </div>
                <div className="flex min-w-0 flex-1 flex-col justify-center px-3">
                  <span className="truncate text-sm font-semibold text-ink group-hover:text-accent">
                    {view.Name}
                  </span>
                  <span className="mt-0.5 text-xs text-ink-faint">
                    {view.CollectionType === 'tvshows' ? '剧集' : view.CollectionType === 'movies' ? '电影' : '媒体'}
                  </span>
                </div>
              </button>
            ))}
          </div>
        </section>
      )}

      <MediaRow title="继续观看" items={resume} landscape onOpen={openItemDetail} />
      <MediaRow title="下一集" items={nextUp} landscape onOpen={openItemDetail} />
      <MediaRow title="最新添加" items={latest} onOpen={openItemDetail} />
      <MediaRow title="电影" items={movies} onOpen={openItemDetail} />
      <MediaRow title="剧集" items={series} onOpen={openItemDetail} />

      {!hero && (
        <Card>
          <EmptyState icon={<Film className="h-5 w-5" />} title="媒体库为空" />
        </Card>
      )}

      {detailItem && (
        <ItemDetailModal
          itemId={detailItem.Id}
          initialItem={detailItem}
          onClose={() => setDetailItem(null)}
          onRefresh={() => void loadHome()}
        />
      )}
    </div>
  )
}
