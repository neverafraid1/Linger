import { useCallback, useEffect, useState } from 'react'
import { useNavigate } from 'react-router-dom'
import { api, BaseItem, imageUrl } from '../api'
import SafeImage from '../components/SafeImage'

const ITEM_FIELDS = [
  'Overview',
  'RunTimeTicks',
  'OfficialRating',
  'CommunityRating',
  'UserData',
].join(',')

type OpenItemHandler = (item: BaseItem) => void | Promise<void>

function formatRuntime(ticks?: number) {
  if (!ticks) return ''
  const mins = Math.round(ticks / 600_000_000)
  if (mins < 60) return `${mins}分钟`
  return `${Math.floor(mins / 60)}小时${mins % 60 ? ` ${mins % 60}分钟` : ''}`
}

function itemSubtitle(item: BaseItem) {
  if (item.Type === 'Episode') {
    const season = item.ParentIndexNumber ? `第 ${item.ParentIndexNumber} 季` : ''
    const episode = item.IndexNumber ? `第 ${item.IndexNumber} 集` : ''
    return [item.SeriesName, season, episode].filter(Boolean).join(' · ')
  }
  return [item.ProductionYear, formatRuntime(item.RunTimeTicks)].filter(Boolean).join(' · ')
}

function posterUrl(item: BaseItem, height = 420) {
  if (item.ImageTags?.Primary) {
    return imageUrl(`/Items/${item.Id}/Images/Primary?maxHeight=${height}&quality=86`)
  }
  const seriesImageItemId = item.SeriesPrimaryImageItemId || item.SeriesId
  if (seriesImageItemId && item.SeriesPrimaryImageTag) {
    return imageUrl(`/Items/${seriesImageItemId}/Images/Primary?maxHeight=${height}&quality=86`)
  }
  return ''
}

function libraryImageUrl(view: BaseItem) {
  if (!view.ImageTags?.Primary) return ''
  return imageUrl(`/Items/${view.Id}/Images/Primary?maxWidth=440&quality=86`)
}

function backdropUrl(item: BaseItem, width = 1200) {
  if (item.BackdropImageTags?.length) {
    return imageUrl(`/Items/${item.Id}/Images/Backdrop?maxWidth=${width}&quality=84`)
  }
  if (item.ParentBackdropItemId && item.ParentBackdropImageTags?.length) {
    return imageUrl(`/Items/${item.ParentBackdropItemId}/Images/Backdrop?maxWidth=${width}&quality=84`)
  }
  return posterUrl(item, 700)
}

function progressPercent(item: BaseItem) {
  const pos = item.UserData?.PlaybackPositionTicks || 0
  if (!item.RunTimeTicks || pos <= 0) return 0
  return Math.min(100, Math.max(0, (pos / item.RunTimeTicks) * 100))
}

function MediaPoster({ item, onOpen }: { item: BaseItem; onOpen: OpenItemHandler }) {
  const image = posterUrl(item)
  const progress = progressPercent(item)
  return (
    <button className="media-poster" onClick={() => onOpen(item)} title={item.Name}>
      <div className="media-poster-art">
        <SafeImage
          src={image}
          alt={item.Name}
          loading="lazy"
          fallback={<div className="media-poster-fallback">{item.Name}</div>}
        />
        {progress > 1 && (
          <div className="media-progress">
            <span style={{ width: `${progress}%` }} />
          </div>
        )}
      </div>
      <span className="media-poster-title">{item.Name}</span>
      <span className="media-poster-subtitle">{itemSubtitle(item)}</span>
    </button>
  )
}

function LandscapeTile({ item, onOpen }: { item: BaseItem; onOpen: OpenItemHandler }) {
  const image = backdropUrl(item, 720)
  const progress = progressPercent(item)
  return (
    <button className="landscape-tile" onClick={() => onOpen(item)} title={item.Name}>
      <div className="landscape-art">
        <SafeImage
          src={image}
          alt={item.Name}
          loading="lazy"
          fallback={<div className="media-poster-fallback">{item.Name}</div>}
        />
        {progress > 1 && (
          <div className="media-progress">
            <span style={{ width: `${progress}%` }} />
          </div>
        )}
      </div>
      <div className="landscape-title">{item.SeriesName ? `${item.SeriesName} · ${item.Name}` : item.Name}</div>
      <div className="landscape-subtitle">{itemSubtitle(item)}</div>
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
    <section className="media-row">
      <div className="section-title">{title}</div>
      <div className={landscape ? 'landscape-strip' : 'poster-strip'}>
        {items.map(item => landscape
          ? <LandscapeTile key={item.Id} item={item} onOpen={onOpen} />
          : <MediaPoster key={item.Id} item={item} onOpen={onOpen} />
        )}
      </div>
    </section>
  )
}

export default function HomePage() {
  const navigate = useNavigate()
  const [views, setViews] = useState<BaseItem[]>([])
  const [resume, setResume] = useState<BaseItem[]>([])
  const [nextUp, setNextUp] = useState<BaseItem[]>([])
  const [latest, setLatest] = useState<BaseItem[]>([])
  const [movies, setMovies] = useState<BaseItem[]>([])
  const [series, setSeries] = useState<BaseItem[]>([])
  const [loading, setLoading] = useState(true)
  const [error, setError] = useState('')

  const loadHome = useCallback(async () => {
    setLoading(true)
    setError('')
    try {
      const userId = api.getCurrentUserId()
      const [viewsResult, resumeResult, nextUpResult, latestResult, movieResult, seriesResult] = await Promise.all([
        api.getUserViews(userId),
        api.getResumeItems(userId, 16, ITEM_FIELDS).catch(() => ({ Items: [], TotalRecordCount: 0 })),
        api.getNextUp(userId, 16, ITEM_FIELDS).catch(() => ({ Items: [], TotalRecordCount: 0 })),
        api.getLatestItems(userId, { Limit: 24, IncludeItemTypes: 'Movie,Episode,Series', Fields: ITEM_FIELDS }),
        api.getItems({ Recursive: true, IncludeItemTypes: 'Movie', SortBy: 'DateCreated', SortOrder: 'Descending', Limit: 24, Fields: ITEM_FIELDS }),
        api.getItems({ Recursive: true, IncludeItemTypes: 'Series', SortBy: 'SortName', SortOrder: 'Ascending', Limit: 24, Fields: ITEM_FIELDS }),
      ])
      setViews(viewsResult.Items || [])
      setResume(resumeResult.Items || [])
      setNextUp(nextUpResult.Items || [])
      setLatest(latestResult || [])
      setMovies(movieResult.Items || [])
      setSeries(seriesResult.Items || [])
    } catch (e) {
      setError(e instanceof Error ? e.message : '加载首页失败')
    } finally {
      setLoading(false)
    }
  }, [])

  useEffect(() => { loadHome() }, [loadHome])

  function openLibrary(view: BaseItem) {
    navigate(`/media?library=${encodeURIComponent(view.Id)}&origin=home`)
  }

  const openItemDetail = useCallback((item: BaseItem) => {
    if (item.Type === 'Series' || item.Type === 'Season') {
      navigate(`/media?parent=${encodeURIComponent(item.Id)}&origin=home`)
      return
    }
    navigate(`/media?item=${encodeURIComponent(item.Id)}&origin=home`, {
      state: { mediaOverlay: true },
    })
  }, [navigate])

  const hero = resume[0] || latest[0] || movies[0] || series[0]

  if (loading) return <div className="text-muted">加载中...</div>
  if (error) return <div className="alert alert-error">{error}</div>

  return (
    <div className="home-page">
      {hero && (
        <section className="home-hero" style={backdropUrl(hero, 1800) ? { backgroundImage: `url(${backdropUrl(hero, 1800)})` } : undefined}>
          <div className="home-hero-shade" />
          <div className="home-hero-content">
            <div className="hero-eyebrow">{hero.Type === 'Episode' ? '继续观看' : '推荐'}</div>
            <h1>{hero.SeriesName || hero.Name}</h1>
            {hero.SeriesName && <h2>{hero.Name}</h2>}
            <div className="detail-meta hero-meta">
              {hero.ProductionYear && <span>{hero.ProductionYear}</span>}
              {hero.CommunityRating && <span>★ {hero.CommunityRating.toFixed(1)}</span>}
              {hero.RunTimeTicks && <span>{formatRuntime(hero.RunTimeTicks)}</span>}
            </div>
            {hero.Overview && <p>{hero.Overview}</p>}
            <div className="detail-actions">
              <button className="btn-ghost" onClick={() => void openItemDetail(hero)}>详情</button>
            </div>
          </div>
        </section>
      )}

      <div className="home-toolbar">
        <div>
          <div className="section-title" style={{ marginBottom: 2 }}>媒体库</div>
          <div className="text-muted text-sm">{views.length} 个媒体库</div>
        </div>
        <button className="btn-ghost" onClick={loadHome}>刷新</button>
      </div>

      {views.length > 0 && (
        <div className="library-strip">
          {views.map(view => (
            <button
              key={view.Id}
              className="library-pill"
              onClick={() => openLibrary(view)}
            >
              <div className="library-pill-art">
                <SafeImage
                  src={libraryImageUrl(view)}
                  alt={view.Name}
                  loading="lazy"
                  fallback={<div className="library-pill-fallback">{view.Name.slice(0, 1)}</div>}
                />
              </div>
              <div className="library-pill-copy">
                <span>{view.Name}</span>
                <small>{view.CollectionType === 'tvshows' ? '剧集' : view.CollectionType === 'movies' ? '电影' : view.CollectionType || '视频'}</small>
              </div>
            </button>
          ))}
        </div>
      )}

      <MediaRow title="继续观看" items={resume} landscape onOpen={openItemDetail} />
      <MediaRow title="下一集" items={nextUp} landscape onOpen={openItemDetail} />
      <MediaRow title="最新添加" items={latest} onOpen={openItemDetail} />
      <MediaRow title="电影" items={movies} onOpen={openItemDetail} />
      <MediaRow title="剧集" items={series} onOpen={openItemDetail} />

      {!hero && (
        <div className="empty-state">
          <div className="empty-state-icon">L</div>
          <div className="empty-state-title">还没有可浏览的视频</div>
          <div className="empty-state-desc">先创建媒体库并扫描目录，然后这里会显示电影和剧集。</div>
        </div>
      )}

    </div>
  )
}
