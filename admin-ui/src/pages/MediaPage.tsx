import { useEffect, useState, useCallback, useRef, type ChangeEvent, type MouseEvent as ReactMouseEvent } from 'react'
import { Download, Search, Trash2, Upload } from 'lucide-react'
import { useLocation, useNavigate, useSearchParams } from 'react-router-dom'
import { api, imageUrl, type RemoteSubtitle } from '../api'
import SafeImage from '../components/SafeImage'
import { mapSettledWithConcurrency } from '../concurrency'

interface MediaItem {
  Id: string
  Name: string
  Type: string
  ProductionYear?: number
  CommunityRating?: number
  OfficialRating?: string
  Overview?: string
  RunTimeTicks?: number
  ImageTags?: Record<string, string>
  BackdropImageTags?: string[]
  IsFolder?: boolean
  IndexNumber?: number
  ParentIndexNumber?: number
  SeriesName?: string
  SeriesId?: string
  Genres?: string[]
  Studios?: Array<{ Name: string }>
  People?: Array<{ Name: string; Role?: string; Type?: string }>
  ProviderIds?: Record<string, string>
  Container?: string
  Width?: number
  Height?: number
  Size?: number
  Path?: string
  TagLine?: string
  MediaStreams?: Array<{
    Type?: string
    Codec?: string
    Language?: string
    Width?: number
    Height?: number
    Channels?: number
    SampleRate?: number
    AverageFrameRate?: number
    IsDefault?: boolean
    IsExternal?: boolean
    Index?: number
    Title?: string
  }>
  ChildCount?: number
  RecursiveItemCount?: number
  EndDate?: string
  Status?: string
  DateModified?: string
  UserData?: { IsFavorite?: boolean; Played?: boolean }
}

interface Library {
  Id: string
  Name: string
  CollectionType: string
}

interface NavigationItem {
  Id: string
  Name: string
  Type: string
}

interface ItemCounts {
  MovieCount: number
  SeriesCount: number
  EpisodeCount: number
}

interface LibrarySection {
  library: Library
  items: MediaItem[]
  total: number
  page: number
}

interface MediaViewSnapshot {
  items: MediaItem[]
  librarySections: LibrarySection[]
  total: number
  page: number
  scrollTop: number
}

function mediaScrollContainer(): HTMLElement | null {
  return document.querySelector<HTMLElement>('.admin-main')
}

const TYPE_LABELS: Record<string, string> = {
  Movie: '电影', Series: '剧集', Episode: '剧集', Season: '季',
  MusicAlbum: '专辑', Audio: '音乐', Folder: '文件夹', CollectionFolder: '媒体库',
}

type DetailTab = 'info' | 'media' | 'people' | 'subtitles' | 'scrape'

const ITEM_FIELDS = [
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

const BROWSE_FIELDS = [
  'RunTimeTicks',
  'OfficialRating',
  'CommunityRating',
  'UserData',
  'ChildCount',
].join(',')

const SORT_OPTIONS = [
  { value: 'SortName', label: '名称' },
  { value: 'DateCreated', label: '添加时间' },
  { value: 'PremiereDate', label: '上映日期' },
  { value: 'CommunityRating', label: '评分' },
  { value: 'ProductionYear', label: '年份' },
]

function formatRuntime(ticks?: number) {
  if (!ticks) return ''
  const mins = Math.round(ticks / 600000000)
  if (mins < 60) return `${mins}分钟`
  return `${Math.floor(mins / 60)}小时${mins % 60 ? ` ${mins % 60}分钟` : ''}`
}

// ISO 639-2/3 语言代码映射
const LANG_MAP: Record<string, string> = {
  und: '', // undetermined — 不显示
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
  if (mapped === '') return '' // und → 不显示
  return mapped || lang.toUpperCase()
}

function ItemCard({ item, onClick, onContextMenu }: {
  item: MediaItem
  onClick: () => void
  onContextMenu: (event: ReactMouseEvent<HTMLDivElement>) => void
}) {
  const hasPoster = item.ImageTags?.Primary
  const imgUrl = hasPoster
    ? imageUrl(`/Items/${item.Id}/Images/Primary?maxHeight=300&quality=85`)
    : null

  return (
    <div
      onClick={onClick}
      onContextMenu={onContextMenu}
      style={{
        cursor: 'pointer', borderRadius: 'var(--radius)',
        overflow: 'hidden', background: 'var(--bg2)',
        border: '1px solid var(--border)', transition: 'transform 0.15s, border-color 0.15s',
      }}
      onMouseEnter={e => {
        e.currentTarget.style.transform = 'translateY(-2px)'
        e.currentTarget.style.borderColor = 'var(--accent)'
      }}
      onMouseLeave={e => {
        e.currentTarget.style.transform = ''
        e.currentTarget.style.borderColor = 'var(--border)'
      }}
    >
      {/* 封面 */}
      <div style={{ aspectRatio: '2/3', background: 'var(--bg3)', position: 'relative', overflow: 'hidden' }}>
        <SafeImage
          src={imgUrl}
          alt={item.Name}
          style={{ width: '100%', height: '100%', objectFit: 'cover' }}
          loading="lazy"
          fallback={
            <div style={{
              width: '100%', height: '100%', display: 'flex', alignItems: 'center',
              justifyContent: 'center', flexDirection: 'column', gap: 8,
            }}>
              <span style={{ fontSize: 32 }}>
                {item.Type === 'Movie' ? '🎬' : item.Type === 'Series' ? '📺' : '📄'}
              </span>
              <span className="text-muted text-sm" style={{ textAlign: 'center', padding: '0 8px' }}>
                {item.Name}
              </span>
            </div>
          }
        />
        {item.CommunityRating && (
          <div style={{
            position: 'absolute', top: 6, right: 6,
            background: 'rgba(0,0,0,0.75)', borderRadius: 4,
            padding: '2px 6px', fontSize: 11, color: '#ffd700',
          }}>
            ★ {item.CommunityRating.toFixed(1)}
          </div>
        )}
      </div>
      {/* 信息 */}
      <div style={{ padding: '8px 10px' }}>
        <div style={{ fontWeight: 500, fontSize: 13, overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>
          {item.Name}
        </div>
        <div className="text-muted text-sm" style={{ marginTop: 2 }}>
          {item.ProductionYear || ''}
          {item.OfficialRating && <span style={{ marginLeft: 6 }} className="badge badge-gray">{item.OfficialRating}</span>}
        </div>
      </div>
    </div>
  )
}

function ItemDetail({ item, onClose, onRefresh, initialTab = 'info' }: {
  item: MediaItem; onClose: () => void; onRefresh: () => void; initialTab?: DetailTab
}) {
  const [activeTab, setActiveTab] = useState<DetailTab>(initialTab)
  const [scraping, setScraping] = useState(false)
  const [scrapeMsg, setScrapeMsg] = useState('')
  const [scrapeError, setScrapeError] = useState('')
  const [searchResults, setSearchResults] = useState<Array<{
    Name: string; ProductionYear?: number; ImageUrl?: string; Overview?: string; SearchProviderName?: string; ProviderIds: Record<string, string>
  }>>([])
  const [searching, setSearching] = useState(false)
  const initialIdentifyName = (item.Type === 'Episode' || item.Type === 'Season')
    ? (item.SeriesName || item.Name)
    : item.Name
  const [searchName, setSearchName] = useState(initialIdentifyName)
  const [searchYear, setSearchYear] = useState(item.ProductionYear?.toString() || '')
  // 直接输入 ID
  const [tmdbId, setTmdbId] = useState('')
  const [tvdbId, setTvdbId] = useState('')
  const [imdbId, setImdbId] = useState('')
  const [subtitleLanguage, setSubtitleLanguage] = useState('chi')
  const [subtitleResults, setSubtitleResults] = useState<RemoteSubtitle[]>([])
  const [subtitleBusy, setSubtitleBusy] = useState(false)
  const [subtitleMessage, setSubtitleMessage] = useState('')
  const [subtitleError, setSubtitleError] = useState('')
  const mounted = useRef(true)

  useEffect(() => () => { mounted.current = false }, [])

  // Emby identifies a season/episode by first locating its owning series, but
  // the selected result is still applied to the season/episode itself. The
  // backend expands the series provider IDs with the S/E coordinates before
  // scraping the target item.
  useEffect(() => {
    let cancelled = false
    setSearchName(initialIdentifyName)
    setSearchYear(item.ProductionYear?.toString() || '')
    setTmdbId(item.ProviderIds?.Tmdb || '')
    setTvdbId(item.ProviderIds?.Tvdb || '')
    setImdbId(item.ProviderIds?.Imdb || '')
    setSearchResults([])
    if ((item.Type === 'Episode' || item.Type === 'Season') && item.SeriesId) {
      api.getItem(item.SeriesId, ITEM_FIELDS)
        .then(series => {
          if (cancelled) return
          setSearchName(series.Name || initialIdentifyName)
          setSearchYear(series.ProductionYear?.toString() || item.ProductionYear?.toString() || '')
        })
        .catch(() => undefined)
    }
    return () => { cancelled = true }
  }, [item.Id, item.Type, item.SeriesId, item.SeriesName])

  const backdropUrl = item.BackdropImageTags?.[0]
    ? imageUrl(`/Items/${item.Id}/Images/Backdrop?maxWidth=1200&quality=80`)
    : null
  const posterUrl = item.ImageTags?.Primary
    ? imageUrl(`/Items/${item.Id}/Images/Primary?maxHeight=400&quality=85`)
    : null
  const canProbeMedia = (item.Type === 'Movie' || item.Type === 'Episode') && Boolean(item.Path)
  const canRefreshChildren = item.Type === 'Series' || item.Type === 'Season'
  const [recursiveRefresh, setRecursiveRefresh] = useState(canRefreshChildren)

  // DateModified 会在服务端写回元数据后更新，即使刮削结果与原有字段相同。
  // 以它作为完成信号，避免同一份元数据被误判为一直在处理中。
  async function waitForScrapeAndRefresh(options: {
    watchMediaStreams?: boolean
    successText?: string
    timeoutText?: string
    target?: MediaItem
  } = {}) {
    const target = options.target || item
    const startOverview = target.Overview
    const startRating = target.CommunityRating
    const startStreamCount = target.MediaStreams?.length || 0
    const startDateModified = target.DateModified
    for (let i = 0; i < 15; i++) {
      await new Promise(r => setTimeout(r, i === 0 ? 500 : 1000))
      if (!mounted.current) return
      try {
        const updated = await api.getItem(target.Id, 'Overview,CommunityRating,ProviderIds,ImageTags,MediaStreams,MediaSources,Path,Container,Size,Width,Height,RunTimeTicks,DateModified')
        if (!mounted.current) return
        const providerChanged = updated.ProviderIds && Object.keys(updated.ProviderIds).length > 0
          && JSON.stringify(updated.ProviderIds) !== JSON.stringify(target.ProviderIds || {})
        const modified = Boolean(updated.DateModified && updated.DateModified !== startDateModified)
        const metadataChanged = modified || updated.Overview !== startOverview || updated.CommunityRating !== startRating || providerChanged
        const streamCount = updated.MediaStreams?.length || 0
        const mediaChanged = streamCount > 0 && (startStreamCount > 0 || streamCount !== startStreamCount)
        if ((options.watchMediaStreams && mediaChanged) || (!options.watchMediaStreams && metadataChanged)) {
          setScrapeMsg(options.successText || (options.watchMediaStreams ? '媒体探测完成' : '刮削完成'))
          onRefresh()
          return
        }
      } catch { /* ignore */ }
    }
    if (!mounted.current) return
    setScrapeMsg(options.timeoutText || (options.watchMediaStreams
      ? '扫描请求已提交，但暂未检测到媒体流变化；请检查文件路径/权限或服务器日志'
      : '刷新请求已提交，暂未检测到元数据变化'))
    onRefresh()
  }

  async function handleScrape(replaceAll = false) {
    setScraping(true); setScrapeMsg('刮削中，请稍候...'); setScrapeError('')
    try {
      await api.refreshItemMetadata(item.Id, replaceAll, canRefreshChildren && recursiveRefresh)
      await waitForScrapeAndRefresh()
    } catch (e: unknown) {
      setScrapeError(e instanceof Error ? e.message : String(e))
    } finally {
      setScraping(false)
    }
  }

  async function handleSearch() {
    if (!searchName.trim()) return
    setSearching(true)
    setScrapeError('')
    try {
      const type = ['Series', 'Season', 'Episode'].includes(item.Type) ? 'Series' : 'Movie'
      const year = searchYear ? parseInt(searchYear) : undefined
      const results = await api.searchRemote(type, searchName, year, item.Id)
      setSearchResults(results)
      if (results.length === 0) {
        setScrapeError('未找到匹配结果。请修改搜索词、年份后重试。')
      }
    } catch (e) {
      setScrapeError(e instanceof Error ? e.message : '搜索失败')
    } finally {
      setSearching(false)
    }
  }

  async function handleApply(providerIds: Record<string, string>, fromSeriesSearch = false) {
    setScraping(true); setScrapeMsg('刮削中，请稍候...'); setScrapeError('')
    try {
      await api.applySearchResult(item.Id, providerIds, fromSeriesSearch ? 'Series' : undefined)
      await waitForScrapeAndRefresh()
    } catch (e: unknown) {
      setScrapeError(e instanceof Error ? e.message : String(e))
    } finally {
      setScraping(false)
    }
  }

  async function handleMediaProbe() {
    if (!canProbeMedia) return
    setScraping(true); setScrapeMsg('扫描中，请稍候...'); setScrapeError('')
    try {
      await api.refreshItemMetadata(item.Id, false)
      await waitForScrapeAndRefresh({
        watchMediaStreams: true,
        successText: '媒体探测完成',
      })
    } catch (e: unknown) {
      setScrapeError(e instanceof Error ? e.message : String(e))
    } finally {
      setScraping(false)
    }
  }

  async function handleApplyIds() {
    const providerIds: Record<string, string> = {}
    if (tmdbId.trim()) providerIds['Tmdb'] = tmdbId.trim()
    if (tvdbId.trim()) providerIds['Tvdb'] = tvdbId.trim()
    if (imdbId.trim()) providerIds['Imdb'] = imdbId.trim()
    if (Object.keys(providerIds).length === 0) return
    await handleApply(providerIds)
  }

  function formatSize(bytes?: number) {
    if (!bytes) return '-'
    if (bytes > 1024 * 1024 * 1024) return `${(bytes / 1024 / 1024 / 1024).toFixed(2)} GB`
    if (bytes > 1024 * 1024) return `${(bytes / 1024 / 1024).toFixed(1)} MB`
    return `${(bytes / 1024).toFixed(0)} KB`
  }

  const videoStream = item.MediaStreams?.find(s => s.Type === 'Video')
  const audioStreams = item.MediaStreams?.filter(s => s.Type === 'Audio') || []
  const subtitleStreams = item.MediaStreams?.filter(s => s.Type === 'Subtitle') || []

  async function refreshSubtitles(message: string) {
    setSubtitleMessage(message)
    setSubtitleResults([])
    onRefresh()
  }

  async function handleSubtitleSearch() {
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

  async function handleSubtitleDownload(result: RemoteSubtitle) {
    setSubtitleBusy(true); setSubtitleError(''); setSubtitleMessage('')
    try {
      await api.downloadRemoteSubtitle(item.Id, result.Id)
      await refreshSubtitles('字幕已下载并添加到媒体信息')
    } catch (error) {
      setSubtitleError(error instanceof Error ? error.message : '字幕下载失败')
    } finally {
      setSubtitleBusy(false)
    }
  }

  async function handleSubtitleUpload(event: ChangeEvent<HTMLInputElement>) {
    const file = event.target.files?.[0]
    event.target.value = ''
    if (!file) return
    setSubtitleBusy(true); setSubtitleError(''); setSubtitleMessage('')
    try {
      await api.uploadSubtitle(item.Id, file)
      await refreshSubtitles('字幕已上传并添加到媒体信息')
    } catch (error) {
      setSubtitleError(error instanceof Error ? error.message : '字幕上传失败')
    } finally {
      setSubtitleBusy(false)
    }
  }

  async function handleSubtitleDelete(index?: number) {
    if (index === undefined || !window.confirm('确定删除这个字幕流吗？')) return
    setSubtitleBusy(true); setSubtitleError(''); setSubtitleMessage('')
    try {
      await api.deleteSubtitle(item.Id, index)
      await refreshSubtitles('字幕已删除')
    } catch (error) {
      setSubtitleError(error instanceof Error ? error.message : '字幕删除失败')
    } finally {
      setSubtitleBusy(false)
    }
  }

  return (
    <div className="modal-overlay" onClick={onClose}>
      <div
        className="modal"
        style={{ width: 800, maxWidth: '96vw', maxHeight: '92vh', overflow: 'auto', padding: 0 }}
        onClick={e => e.stopPropagation()}
      >
        {backdropUrl && (
          <div style={{ height: 180, background: `url(${backdropUrl}) center/cover`, position: 'relative', flexShrink: 0 }}>
            <div style={{ position: 'absolute', inset: 0, background: 'linear-gradient(to bottom, transparent 40%, var(--bg2))' }} />
          </div>
        )}

        <div style={{ padding: '20px 24px 0' }}>
          <div style={{ display: 'flex', gap: 20, marginBottom: 16 }}>
            <div style={{ flexShrink: 0 }}>
              <SafeImage
                src={posterUrl}
                alt={item.Name}
                style={{ width: 100, height: 150, objectFit: 'cover', borderRadius: 6 }}
                fallback={
                  <div style={{ width: 100, height: 150, background: 'var(--bg3)', borderRadius: 6, display: 'flex', alignItems: 'center', justifyContent: 'center', fontSize: 32 }}>
                    {item.Type === 'Movie' ? '🎬' : '📺'}
                  </div>
                }
              />
            </div>
            <div style={{ flex: 1, minWidth: 0 }}>
              <div className="flex justify-between items-start">
                <div>
                  <h2 style={{ fontSize: 20, fontWeight: 700, marginBottom: 4 }}>{item.Name}</h2>
                  {item.TagLine && <p style={{ fontSize: 13, color: 'var(--text2)', fontStyle: 'italic', marginBottom: 6 }}>{item.TagLine}</p>}
                </div>
                <button className="btn-ghost" style={{ padding: '4px 8px', flexShrink: 0 }} onClick={onClose}>✕</button>
              </div>
              <div className="flex gap-2" style={{ marginBottom: 10, flexWrap: 'wrap' }}>
                {item.ProductionYear && <span className="badge badge-gray">{item.ProductionYear}</span>}
                {item.OfficialRating && <span className="badge badge-gray">{item.OfficialRating}</span>}
                {item.CommunityRating && <span className="badge badge-blue">★ {item.CommunityRating.toFixed(1)}</span>}
                {item.RunTimeTicks && <span className="badge badge-gray">{formatRuntime(item.RunTimeTicks)}</span>}
                <span className="badge badge-gray">{TYPE_LABELS[item.Type] || item.Type}</span>
                {item.Container && <span className="badge badge-gray">{item.Container.toUpperCase()}</span>}
              </div>
              {item.Genres && item.Genres.length > 0 && (
                <div className="flex gap-1" style={{ flexWrap: 'wrap', marginBottom: 8 }}>
                  {item.Genres.map(g => <span key={g} className="badge badge-gray" style={{ fontSize: 11 }}>{g}</span>)}
                </div>
              )}
              {item.Overview && (
                <p style={{ fontSize: 13, lineHeight: 1.6, color: 'var(--text2)', maxHeight: 80, overflow: 'hidden' }}>
                  {item.Overview}
                </p>
              )}
            </div>
          </div>

          {/* Tabs */}
          <div className="flex" style={{ borderBottom: '1px solid var(--border)' }}>
            {(['info', 'media', 'people', ...((item.Type === 'Movie' || item.Type === 'Episode') ? ['subtitles' as const] : []), 'scrape'] as const).map(tab => (
              <button key={tab} onClick={() => setActiveTab(tab)} style={{
                padding: '8px 16px', fontSize: 13, border: 'none', background: 'none', cursor: 'pointer',
                borderBottom: activeTab === tab ? '2px solid var(--accent)' : '2px solid transparent',
                color: activeTab === tab ? 'var(--accent)' : 'var(--text2)',
                fontWeight: activeTab === tab ? 600 : 400,
              }}>
                {tab === 'info' ? '基本信息' : tab === 'media' ? '媒体信息' : tab === 'people' ? '演职人员' : tab === 'subtitles' ? '字幕' : '识别'}
              </button>
            ))}
          </div>
        </div>

        <div style={{ padding: '16px 24px 24px' }}>
          {activeTab === 'info' && (
            <table style={{ width: '100%', borderCollapse: 'collapse', fontSize: 13 }}>
              <tbody>
                {[
                  ['ID', item.Id],
                  ['类型', TYPE_LABELS[item.Type] || item.Type],
                  ['年份', item.ProductionYear],
                  ['评分', item.CommunityRating ? `${item.CommunityRating.toFixed(1)} / 10` : '-'],
                  ['分级', item.OfficialRating || '-'],
                  ['时长', item.RunTimeTicks ? formatRuntime(item.RunTimeTicks) : '-'],
                  ['文件大小', formatSize(item.Size)],
                  ['文件路径', item.Path || '-'],
                  ['TMDB ID', item.ProviderIds?.Tmdb || '-'],
                  ['IMDB ID', item.ProviderIds?.Imdb || '-'],
                  ['TVDB ID', item.ProviderIds?.Tvdb || '-'],
                ].map(([label, value]) => (
                  <tr key={label as string} style={{ borderBottom: '1px solid var(--border)' }}>
                    <td style={{ padding: '6px 12px 6px 0', color: 'var(--text2)', width: 100, whiteSpace: 'nowrap' }}>{label}</td>
                    <td style={{ padding: '6px 0', wordBreak: 'break-all', fontFamily: label === 'ID' || label === '文件路径' ? 'monospace' : undefined, fontSize: label === 'ID' || label === '文件路径' ? 11 : 13 }}>
                      {value as string}
                    </td>
                  </tr>
                ))}
                {item.Studios && item.Studios.length > 0 && (
                  <tr style={{ borderBottom: '1px solid var(--border)' }}>
                    <td style={{ padding: '6px 12px 6px 0', color: 'var(--text2)' }}>制作公司</td>
                    <td style={{ padding: '6px 0' }}>{item.Studios.map(s => s.Name).join(', ')}</td>
                  </tr>
                )}
              </tbody>
            </table>
          )}

          {activeTab === 'media' && (
            <div>
              {videoStream && (
                <div style={{ marginBottom: 16 }}>
                  <h4 style={{ fontSize: 13, fontWeight: 600, marginBottom: 8, color: 'var(--text2)' }}>视频流</h4>
                  <div className="card" style={{ padding: '10px 14px', fontSize: 13 }}>
                    <div className="flex gap-4" style={{ flexWrap: 'wrap' }}>
                      {videoStream.Codec && <span><span style={{ color: 'var(--text2)' }}>编码：</span>{videoStream.Codec.toUpperCase()}</span>}
                      {videoStream.Width && videoStream.Height && <span><span style={{ color: 'var(--text2)' }}>分辨率：</span>{videoStream.Width}×{videoStream.Height}</span>}
                      {videoStream.AverageFrameRate && <span><span style={{ color: 'var(--text2)' }}>帧率：</span>{videoStream.AverageFrameRate.toFixed(2)} fps</span>}
                    </div>
                  </div>
                </div>
              )}
              {audioStreams.length > 0 && (
                <div style={{ marginBottom: 16 }}>
                  <h4 style={{ fontSize: 13, fontWeight: 600, marginBottom: 8, color: 'var(--text2)' }}>音频流</h4>
                  {audioStreams.map((s, i) => (
                    <div key={i} className="card" style={{ padding: '8px 14px', fontSize: 13, marginBottom: 6 }}>
                      <div className="flex gap-4" style={{ flexWrap: 'wrap' }}>
                        {s.Codec && <span><span style={{ color: 'var(--text2)' }}>编码：</span>{s.Codec.toUpperCase()}</span>}
                        {s.Channels && <span><span style={{ color: 'var(--text2)' }}>声道：</span>{s.Channels}</span>}
                        {s.SampleRate && <span><span style={{ color: 'var(--text2)' }}>采样率：</span>{s.SampleRate} Hz</span>}
                        {formatLanguage(s.Language) && <span><span style={{ color: 'var(--text2)' }}>语言：</span>{formatLanguage(s.Language)}</span>}
                        {s.IsDefault && <span className="badge badge-blue" style={{ fontSize: 10 }}>默认</span>}
                      </div>
                    </div>
                  ))}
                </div>
              )}
              {subtitleStreams.length > 0 && (
                <div style={{ marginBottom: 16 }}>
                  <h4 style={{ fontSize: 13, fontWeight: 600, marginBottom: 8, color: 'var(--text2)' }}>字幕流</h4>
                  {subtitleStreams.map((s, i) => (
                    <div key={i} className="card" style={{ padding: '8px 14px', fontSize: 13, marginBottom: 6 }}>
                      <div className="flex gap-4">
                        {s.Codec && <span><span style={{ color: 'var(--text2)' }}>格式：</span>{s.Codec}</span>}
                        {formatLanguage(s.Language) && <span><span style={{ color: 'var(--text2)' }}>语言：</span>{formatLanguage(s.Language)}</span>}
                        {s.Title && <span><span style={{ color: 'var(--text2)' }}>标题：</span>{s.Title}</span>}
                        {s.IsDefault && <span className="badge badge-blue" style={{ fontSize: 10 }}>默认</span>}
                      </div>
                    </div>
                  ))}
                </div>
              )}
              {/* 无媒体流时显示触发扫描按钮 */}
              {!videoStream && audioStreams.length === 0 ? (
                <div style={{ textAlign: 'center', padding: '20px 0' }}>
                  <p className="text-muted text-sm" style={{ marginBottom: 12 }}>
                    {canProbeMedia
                      ? '暂无媒体流信息，需要触发媒体探测扫描'
                      : '此项目没有可探测的媒体文件'}
                  </p>
                  {canProbeMedia && (
                    <button
                      className="btn-ghost"
                      style={{ padding: '7px 16px' }}
                      disabled={scraping}
                      onClick={handleMediaProbe}
                    >
                      {scraping ? '扫描中...' : '🔍 触发媒体探测'}
                    </button>
                  )}
                  {scrapeMsg && <p style={{ color: 'var(--accent)', fontSize: 13, marginTop: 8 }}>{scrapeMsg}</p>}
                  {scrapeError && <p style={{ color: 'var(--danger)', fontSize: 13, marginTop: 8 }}>{scrapeError}</p>}
                </div>
              ) : (
                /* 有媒体流时也提供重新扫描按钮 */
                <div style={{ marginTop: 12, paddingTop: 12, borderTop: '1px solid var(--border)' }}>
                  {canProbeMedia && (
                    <button
                      className="btn-ghost"
                      style={{ padding: '5px 12px', fontSize: 12 }}
                      disabled={scraping}
                      onClick={handleMediaProbe}
                    >
                      {scraping ? '扫描中...' : '↻ 重新扫描媒体信息'}
                    </button>
                  )}
                  {scrapeMsg && <span style={{ color: 'var(--accent)', fontSize: 12, marginLeft: 8 }}>{scrapeMsg}</span>}
                </div>
              )}
            </div>
          )}

          {activeTab === 'people' && (
            <div>
              {item.People && item.People.length > 0 ? (
                <div style={{ display: 'grid', gridTemplateColumns: 'repeat(auto-fill, minmax(140px, 1fr))', gap: 10 }}>
                  {item.People.slice(0, 20).map((p, i) => (
                    <div key={i} className="card" style={{ padding: '10px 12px', fontSize: 12 }}>
                      <div style={{ fontWeight: 600, marginBottom: 2 }}>{p.Name}</div>
                      <div className="text-muted">{p.Role || p.Type || '-'}</div>
                    </div>
                  ))}
                </div>
              ) : (
                <p className="text-muted text-sm">暂无演职人员信息（需要先触发刮削）</p>
              )}
            </div>
          )}

          {activeTab === 'subtitles' && (
            <div className="subtitle-manager">
              <div className="subtitle-toolbar">
                <select value={subtitleLanguage} onChange={event => setSubtitleLanguage(event.target.value)} aria-label="字幕语言">
                  <option value="chi">简体中文</option>
                  <option value="zht">繁体中文</option>
                  <option value="eng">英语</option>
                  <option value="jpn">日语</option>
                  <option value="kor">韩语</option>
                </select>
                <button className="btn-primary" onClick={handleSubtitleSearch} disabled={subtitleBusy}><Search size={16} />搜索字幕</button>
                <label className="btn-ghost subtitle-upload"><Upload size={16} />上传 SRT<input type="file" accept=".srt,application/x-subrip,text/plain" onChange={handleSubtitleUpload} disabled={subtitleBusy} /></label>
              </div>

              {subtitleError && <div className="alert alert-error">{subtitleError}</div>}
              {subtitleMessage && <div className="alert alert-info">{subtitleMessage}</div>}

              <section className="subtitle-section">
                <h4>已有字幕 <span>{subtitleStreams.length}</span></h4>
                {subtitleStreams.length === 0 ? <p className="text-muted text-sm">当前没有字幕流</p> : subtitleStreams.map((stream, index) => (
                  <div className="subtitle-row" key={`${stream.Index ?? index}-${stream.Title || ''}`}>
                    <div><strong>{stream.Title || `${formatLanguage(stream.Language) || '未知语言'}字幕`}</strong><span>{formatLanguage(stream.Language) || '未知语言'} · {(stream.Codec || 'subtitle').toUpperCase()}{stream.IsExternal ? ' · 外部' : ' · 内嵌'}</span></div>
                    {stream.IsExternal && <button className="icon-btn danger" title="删除外部字幕" onClick={() => handleSubtitleDelete(stream.Index)} disabled={subtitleBusy}><Trash2 size={17} /></button>}
                  </div>
                ))}
              </section>

              {subtitleResults.length > 0 && <section className="subtitle-section"><h4>搜索结果 <span>{subtitleResults.length}</span></h4>{subtitleResults.map(result => (
                <div className="subtitle-row" key={result.Id}>
                  <div><strong>{result.Name}</strong><span>{formatLanguage(result.Language) || result.Language || '未知语言'} · {result.Format.toUpperCase()}{result.DownloadCount ? ` · ${result.DownloadCount} 次下载` : ''}{result.IsHearingImpaired ? ' · 听障字幕' : ''}</span></div>
                  <button className="icon-btn" title="下载字幕" onClick={() => handleSubtitleDownload(result)} disabled={subtitleBusy}><Download size={17} /></button>
                </div>
              ))}</section>}
            </div>
          )}

          {activeTab === 'scrape' && (
            <div>
              {/* 快速操作 */}
              {canRefreshChildren && (
                <label className="flex items-center gap-2 mb-3" style={{ fontSize: 13, color: 'var(--text2)' }}>
                  <input
                    type="checkbox"
                    checked={recursiveRefresh}
                    onChange={e => setRecursiveRefresh(e.target.checked)}
                  />
                  包含子项目
                </label>
              )}
              <div className="flex gap-2 mb-4">
                <button className="btn-ghost" disabled={scraping} onClick={() => handleScrape(false)} style={{ padding: '7px 14px' }}>
                  {scraping ? '处理中...' : '🔄 刷新元数据'}
                </button>
                <button className="btn-ghost" disabled={scraping} onClick={() => handleScrape(true)} style={{ padding: '7px 14px', color: 'var(--danger)' }}>
                  🗑 重新刮削（覆盖全部）
                </button>
              </div>

              {scrapeMsg && <div style={{ padding: '8px 12px', marginBottom: 14, fontSize: 13, color: 'var(--accent)', background: 'rgba(0,164,220,0.08)', borderRadius: 6 }}>{scrapeMsg}</div>}
              {scrapeError && <div style={{ padding: '8px 12px', marginBottom: 14, fontSize: 13, color: 'var(--danger)', background: 'rgba(229,57,53,0.08)', borderRadius: 6 }}>{scrapeError}</div>}

              {/* 直接输入 ID — 对照 Emby "识别" 界面 */}
              <div style={{ marginBottom: 20 }}>
                <h4 style={{ fontSize: 13, fontWeight: 600, marginBottom: 10, color: 'var(--text2)', textTransform: 'uppercase', letterSpacing: '0.5px' }}>
                  直接指定 ID
                </h4>
                {(item.Type === 'Episode' || item.Type === 'Season') && (
                  <div className="text-muted text-sm" style={{ marginBottom: 10 }}>
                    当前识别对象：{item.Type === 'Episode' ? `第 ${item.ParentIndexNumber ?? '?'} 季第 ${item.IndexNumber ?? '?'} 集《${item.Name}》` : `第 ${item.IndexNumber ?? '?'} 季`}。
                    搜索词使用剧名，应用后只更新当前{item.Type === 'Episode' ? '单集' : '季'}。
                  </div>
                )}
                <div style={{ display: 'grid', gridTemplateColumns: '1fr 1fr 1fr', gap: 10, marginBottom: 10 }}>
                  <div className="form-group" style={{ margin: 0 }}>
                    <label style={{ fontSize: 12 }}>TheMovieDb</label>
                    <input value={tmdbId} onChange={e => setTmdbId(e.target.value)} placeholder="TMDB ID" />
                  </div>
                  <div className="form-group" style={{ margin: 0 }}>
                    <label style={{ fontSize: 12 }}>TheTVDB</label>
                    <input value={tvdbId} onChange={e => setTvdbId(e.target.value)} placeholder="TVDB ID" />
                  </div>
                  <div className="form-group" style={{ margin: 0 }}>
                    <label style={{ fontSize: 12 }}>IMDb</label>
                    <input value={imdbId} onChange={e => setImdbId(e.target.value)} placeholder="tt0000000" />
                  </div>
                </div>
                <button
                  className="btn-ghost"
                  disabled={scraping || (!tmdbId.trim() && !tvdbId.trim() && !imdbId.trim())}
                  onClick={handleApplyIds}
                  style={{ padding: '7px 16px' }}
                >
                  {scraping ? '处理中...' : '✓ 应用指定 ID 并刮削'}
                </button>
              </div>

              {/* 搜索匹配 */}
              <div>
                <h4 style={{ fontSize: 13, fontWeight: 600, marginBottom: 10, color: 'var(--text2)', textTransform: 'uppercase', letterSpacing: '0.5px' }}>
                  搜索匹配
                </h4>
                <div className="flex gap-2 mb-3">
                  <input
                    value={searchName}
                    onChange={e => setSearchName(e.target.value)}
                    placeholder="名称"
                    style={{ flex: 1 }}
                    onKeyDown={e => e.key === 'Enter' && handleSearch()}
                  />
                  <input
                    value={searchYear}
                    onChange={e => setSearchYear(e.target.value)}
                    placeholder="年份"
                    style={{ width: 80 }}
                    onKeyDown={e => e.key === 'Enter' && handleSearch()}
                  />
                  <button className="btn-ghost" disabled={searching} onClick={handleSearch} style={{ padding: '6px 14px' }}>
                    {searching ? '搜索中...' : '搜索'}
                  </button>
                </div>

                {searchResults.length > 0 && (
                  <div style={{ display: 'flex', flexDirection: 'column', gap: 8, maxHeight: 320, overflow: 'auto' }}>
                    {searchResults.map((r, i) => (
                      <div key={i} className="card" style={{ padding: '10px 14px', display: 'flex', gap: 12, alignItems: 'center' }}>
                        <SafeImage
                          src={r.ImageUrl}
                          alt={r.Name}
                          style={{ width: 36, height: 54, objectFit: 'cover', borderRadius: 4, flexShrink: 0 }}
                          fallback={<div style={{ width: 36, height: 54, background: 'var(--bg3)', borderRadius: 4, flexShrink: 0 }} />}
                        />
                        <div style={{ flex: 1, minWidth: 0 }}>
                          <div style={{ fontWeight: 600, fontSize: 13 }}>{r.Name}</div>
                          <div className="text-muted" style={{ fontSize: 12 }}>
                            {r.ProductionYear && <span>{r.ProductionYear}</span>}
                            {r.ProviderIds?.Tmdb && <span style={{ marginLeft: 8 }}>TMDB: {r.ProviderIds.Tmdb}</span>}
                          </div>
                          {r.Overview && (
                            <div className="text-muted" style={{ fontSize: 12, overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap', marginTop: 2 }}>
                              {r.Overview}
                            </div>
                          )}
                        </div>
                        <button className="btn-ghost" disabled={scraping} onClick={() => handleApply(r.ProviderIds, item.Type === 'Episode' || item.Type === 'Season')} style={{ padding: '5px 12px', flexShrink: 0, fontSize: 12 }}>
                          应用
                        </button>
                      </div>
                    ))}
                  </div>
                )}
              </div>
            </div>
          )}
        </div>
      </div>
    </div>
  )
}

export default function MediaPage() {
  const [searchParams, setSearchParams] = useSearchParams()
  const location = useLocation()
  const navigate = useNavigate()
  const [libraries, setLibraries] = useState<Library[]>([])
  const [counts, setCounts] = useState<ItemCounts | null>(null)
  const [librarySections, setLibrarySections] = useState<LibrarySection[]>([])
  const [activeLibrary, setActiveLibrary] = useState<Library | null>(null)
  const [items, setItems] = useState<MediaItem[]>([])
  const [total, setTotal] = useState(0)
  const [loading, setLoading] = useState(false)
  const [page, setPage] = useState(0)
  const [sortBy, setSortBy] = useState('SortName')
  const [sortOrder, setSortOrder] = useState<'Ascending' | 'Descending'>('Ascending')
  const [search, setSearch] = useState('')
  const [searchInput, setSearchInput] = useState('')
  const [selectedItem, setSelectedItem] = useState<MediaItem | null>(null)
  const [selectedDetailTab, setSelectedDetailTab] = useState<DetailTab>('info')
  const [navigation, setNavigation] = useState<NavigationItem[]>([])
  const [parentDetail, setParentDetail] = useState<MediaItem | null>(null)
  const [contextMenu, setContextMenu] = useState<{ item: MediaItem; library?: Library; x: number; y: number } | null>(null)
  const [actionMsg, setActionMsg] = useState('')
  const listRequest = useRef(0)
  const sectionRequests = useRef<Record<string, number>>({})
  const handledRequestedItem = useRef<string | null>(null)
  const refreshTimer = useRef<number | undefined>(undefined)
  const viewSnapshots = useRef(new Map<string, MediaViewSnapshot>())
  const appliedViewKey = useRef<string | null>(null)
  const PAGE_SIZE = 50
  const currentParent = navigation[navigation.length - 1]
  const requestedLibraryId = searchParams.get('library')
  const requestedItemId = searchParams.get('item')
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
  const browseViewKey = JSON.stringify({
    library: requestedLibraryId || '',
    parents: requestedParentKey,
    page: requestedPage,
    sortBy,
    sortOrder,
    search,
  })
  const standaloneRequestedItem = !!requestedItemId && !activeLibrary && navigation.length === 0
  const hierarchyRoutePending = !requestedItemId && navigationKey !== requestedParentKey
  // 仅在未选择具体媒体库时显示首页分区；选中媒体库后使用完整的可分页列表。
  const showLibrarySections = !standaloneRequestedItem && !search && !activeLibrary && navigation.length === 0

  useEffect(() => {
    Promise.all([
      api.getLibraries(),
      api.getItemCounts(),
    ]).then(([libs, c]) => {
      setLibraries(libs.Items)
      setCounts(c as ItemCounts)
    }).catch(error => setActionMsg(error instanceof Error ? error.message : '媒体页面初始化失败'))
  }, [])

  useEffect(() => {
    if (!libraries.length) return
    if (!requestedLibraryId) {
      setActiveLibrary(null)
      if (!requestedParentKey && !requestedItemId) setNavigation([])
      return
    }
    const requestedLibrary = libraries.find(library => library.Id === requestedLibraryId)
    if (!requestedLibrary) return
    setActiveLibrary(current => current?.Id === requestedLibrary.Id ? current : requestedLibrary)
    if (!requestedParentKey) setNavigation([])
    setSearch('')
    setSearchInput('')
  }, [libraries, requestedLibraryId, requestedParentKey])

  useEffect(() => {
    const parentIds = requestedParentKey ? requestedParentKey.split('\u001f') : []
    if (parentIds.length === 0) {
      if (!requestedItemId) setNavigation([])
      return
    }

    // Keep the matching prefix visible while a browser back/forward navigation
    // resolves any missing labels from the server.
    setNavigation(current => {
      let matching = 0
      while (matching < current.length
        && matching < parentIds.length
        && current[matching].Id === parentIds[matching]) {
        matching += 1
      }
      return current.slice(0, matching)
    })

    let cancelled = false
    Promise.all(parentIds.map(id => api.getItem(id, ITEM_FIELDS)))
      .then(parents => {
        if (cancelled) return
        setNavigation(parents.map(parent => ({
          Id: parent.Id,
          Name: parent.Name,
          Type: parent.Type,
        })))
        setPage(0)
      })
      .catch(error => {
        if (!cancelled) {
          setNavigation([])
          setActionMsg(error instanceof Error ? error.message : '恢复媒体导航失败')
        }
      })

    return () => { cancelled = true }
  }, [requestedParentKey, requestedItemId])

  useEffect(() => {
    if (!requestedItemId) {
      handledRequestedItem.current = null
      setSelectedItem(null)
      setSelectedDetailTab('info')
      return
    }
    setSelectedDetailTab(requestedDetailTab)
    const requestKey = `${requestedItemId}:${requestedDetailMode ? 'detail' : 'browse'}`
    if (handledRequestedItem.current === requestKey) return
    handledRequestedItem.current = requestKey
    setSelectedItem(current => current?.Id === requestedItemId ? current : null)
    let cancelled = false

    api.getItem(requestedItemId, ITEM_FIELDS)
      .then(item => {
        if (cancelled) return
        const mediaItem = item as unknown as MediaItem
        if (!requestedDetailMode && (mediaItem.Type === 'Series' || mediaItem.Type === 'Season')) {
          setSearch('')
          setSearchInput('')
          if (!requestedLibraryId) setActiveLibrary(null)
          setNavigation([{ Id: mediaItem.Id, Name: mediaItem.Name, Type: mediaItem.Type }])
          setPage(0)
          const nextParams = new URLSearchParams(searchParams)
          nextParams.delete('item')
          nextParams.delete('detail')
          nextParams.delete('tab')
          nextParams.delete('parent')
          nextParams.delete('page')
          nextParams.append('parent', mediaItem.Id)
          setSearchParams(nextParams, { replace: true })
          return
        }
        setSelectedItem(mediaItem)
      })
      .catch(error => {
        if (!cancelled) setActionMsg(error instanceof Error ? error.message : '加载媒体详情失败')
      })

    return () => { cancelled = true }
  }, [requestedItemId, requestedDetailMode, requestedDetailTab, requestedLibraryId, searchParams, setSearchParams])

  useEffect(() => () => {
    listRequest.current += 1
    if (refreshTimer.current !== undefined) window.clearTimeout(refreshTimer.current)
  }, [])

  useEffect(() => {
    if (!currentParent) {
      setParentDetail(null)
      return
    }
    let cancelled = false
    setParentDetail(null)
    api.getItem(currentParent.Id, ITEM_FIELDS)
      .then(item => {
        if (!cancelled) setParentDetail(item as unknown as MediaItem)
      })
      .catch(() => {
        if (!cancelled) setParentDetail({
          Id: currentParent.Id,
          Name: currentParent.Name,
          Type: currentParent.Type,
        })
      })
    return () => { cancelled = true }
  }, [currentParent?.Id])

  useEffect(() => {
    if (hierarchyRoutePending) {
      if (!restoreViewSnapshot(browseViewKey)) {
        listRequest.current += 1
        setLoading(true)
      }
    } else if (standaloneRequestedItem) {
      listRequest.current += 1
      setLoading(false)
    } else if (showLibrarySections) {
      if (!restoreViewSnapshot(browseViewKey)) loadLibrarySections()
    } else {
      if (!restoreViewSnapshot(browseViewKey)) loadItems(requestedPage)
    }
  }, [libraries, sortBy, sortOrder, search, currentParent?.Id, currentParent?.Type, activeLibrary?.Id, hierarchyRoutePending, standaloneRequestedItem, requestedPage, browseViewKey])

  useEffect(() => {
    if (!contextMenu) return
    const close = () => setContextMenu(null)
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === 'Escape') close()
    }
    window.addEventListener('click', close)
    window.addEventListener('keydown', onKeyDown)
    return () => {
      window.removeEventListener('click', close)
      window.removeEventListener('keydown', onKeyDown)
    }
  }, [contextMenu])

  function includeTypesForLibrary(library?: Library | null): string {
    if (library?.CollectionType === 'tvshows') return 'Series'
    if (library?.CollectionType === 'movies') return 'Movie'
    return 'Movie,Series'
  }

  function includeTypesForCurrentView(): string {
    if (search) return 'Movie,Series,Season,Episode'
    if (currentParent?.Type === 'Series') return 'Season'
    if (currentParent?.Type === 'Season') return 'Episode'
    return includeTypesForLibrary(activeLibrary)
  }

  function rootTitle(): string {
    if (currentParent) return currentParent.Name
    if (activeLibrary) return activeLibrary.Name
    return '全部媒体库'
  }

  function rememberCurrentView() {
    if (hierarchyRoutePending || standaloneRequestedItem) return
    viewSnapshots.current.set(browseViewKey, {
      items,
      librarySections,
      total,
      page,
      scrollTop: mediaScrollContainer()?.scrollTop || 0,
    })
    // Navigation depth is small; cap defensive history retention anyway.
    if (viewSnapshots.current.size > 20) {
      const oldest = viewSnapshots.current.keys().next().value
      if (oldest !== undefined) viewSnapshots.current.delete(oldest)
    }
  }

  function restoreViewSnapshot(key: string): boolean {
    if (appliedViewKey.current === key) return viewSnapshots.current.has(key)
    appliedViewKey.current = key
    const snapshot = viewSnapshots.current.get(key)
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

  const loadLibrarySections = useCallback(() => {
    const request = ++listRequest.current
    sectionRequests.current = {}
    if (!libraries.length) {
      setLibrarySections([])
      setItems([])
      setTotal(0)
      setLoading(false)
      return
    }
    setLoading(true)
    setPage(0)
    mapSettledWithConcurrency(libraries, 4, async library => {
      const userId = api.getCurrentUserId()
      const data = await api.getItems({
        ...(userId ? { UserId: userId } : {}),
        Recursive: false,
        ParentId: library.Id,
        SortBy: sortBy,
        SortOrder: sortOrder,
        StartIndex: 0,
        Limit: PAGE_SIZE,
        Fields: BROWSE_FIELDS,
        IncludeItemTypes: includeTypesForLibrary(library),
        ExcludeItemTypes: 'Folder,CollectionFolder',
      })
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
        const failure = results.find(result => result.status === 'rejected')
        setActionMsg(failure ? '部分媒体库加载失败，请刷新重试' : '')
      })
      .catch(error => {
        if (request === listRequest.current) setActionMsg(error instanceof Error ? error.message : '加载媒体库失败')
      })
      .finally(() => {
        if (request === listRequest.current) setLoading(false)
      })
  }, [libraries, sortBy, sortOrder])

  async function loadLibrarySectionPage(library: Library, pageNum: number) {
    const request = (sectionRequests.current[library.Id] || 0) + 1
    sectionRequests.current[library.Id] = request
    try {
      const userId = api.getCurrentUserId()
      const data = await api.getItems({
        ...(userId ? { UserId: userId } : {}),
        Recursive: false,
        ParentId: library.Id,
        SortBy: sortBy,
        SortOrder: sortOrder,
        StartIndex: pageNum * PAGE_SIZE,
        Limit: PAGE_SIZE,
        Fields: BROWSE_FIELDS,
        IncludeItemTypes: includeTypesForLibrary(library),
        ExcludeItemTypes: 'Folder,CollectionFolder',
      })
      if (sectionRequests.current[library.Id] !== request) return
      setLibrarySections(sections => sections.map(section => section.library.Id === library.Id
        ? { ...section, items: data.Items || [], total: data.TotalRecordCount || 0, page: pageNum }
        : section))
    } catch (error) {
      if (sectionRequests.current[library.Id] === request) {
        setActionMsg(error instanceof Error ? error.message : '加载媒体库失败')
      }
    }
  }

  const loadItems = useCallback((pageNum: number) => {
    const request = ++listRequest.current
    setLoading(true)
    setPage(pageNum)
    const params: Record<string, string | number | boolean> = {
      Recursive: !!search,
      SortBy: currentParent ? 'IndexNumber' : sortBy,
      SortOrder: currentParent ? 'Ascending' : sortOrder,
      StartIndex: pageNum * PAGE_SIZE,
      Limit: PAGE_SIZE,
      Fields: BROWSE_FIELDS,
      IncludeItemTypes: includeTypesForCurrentView(),
      ExcludeItemTypes: 'Folder,CollectionFolder',
    }
    const userId = api.getCurrentUserId()
    if (userId) params.UserId = userId
    if (currentParent) {
      params.ParentId = currentParent.Id
    } else if (activeLibrary) {
      params.ParentId = activeLibrary.Id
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
        if (request === listRequest.current) setActionMsg(error instanceof Error ? error.message : '加载媒体失败')
      })
      .finally(() => {
        if (request === listRequest.current) setLoading(false)
      })
  }, [sortBy, sortOrder, search, currentParent, activeLibrary])

  function handleSearch(e: React.FormEvent) {
    e.preventDefault()
    const nextParams = new URLSearchParams(searchParams)
    nextParams.delete('library')
    nextParams.delete('parent')
    nextParams.delete('page')
    nextParams.delete('item')
    nextParams.delete('detail')
    nextParams.delete('tab')
    setNavigation([])
    setActiveLibrary(null)
    setSearch(searchInput)
    setSearchParams(nextParams, { replace: true })
  }

  function openItemDetail(item: MediaItem, tab: DetailTab = 'info') {
    rememberCurrentView()
    const nextParams = new URLSearchParams(searchParams)
    nextParams.set('item', item.Id)
    nextParams.set('detail', '1')
    if (tab === 'info') nextParams.delete('tab')
    else nextParams.set('tab', tab)

    setSelectedDetailTab(tab)
    setSelectedItem(item)
    setSearchParams(nextParams, {
      state: {
        ...(location.state && typeof location.state === 'object' ? location.state : {}),
        mediaOverlay: true,
      },
    })
  }

  function handleItemClick(item: MediaItem, library?: Library) {
    if (!search && (item.Type === 'Series' || item.Type === 'Season')) {
      rememberCurrentView()
      const nextLibrary = library || activeLibrary
      const nextNavigation = [...navigation, { Id: item.Id, Name: item.Name, Type: item.Type }]
      const nextParams = new URLSearchParams(searchParams)
      nextParams.delete('item')
      nextParams.delete('detail')
      nextParams.delete('tab')
      nextParams.delete('parent')
      nextParams.delete('page')
      if (nextLibrary) nextParams.set('library', nextLibrary.Id)
      nextNavigation.forEach(parent => nextParams.append('parent', parent.Id))

      setActiveLibrary(nextLibrary)
      setNavigation(nextNavigation)
      setPage(0)
      setSearchParams(nextParams)
      return
    }
    openItemDetail(item, 'info')
  }

  function handleIdentifyClick(item: MediaItem) {
    openItemDetail(item, 'scrape')
  }

  function openContextMenu(item: MediaItem, event: ReactMouseEvent<HTMLDivElement>, library?: Library) {
    event.preventDefault()
    event.stopPropagation()
    const menuWidth = 240
    const menuHeight = 300
    setContextMenu({
      item,
      library,
      x: Math.min(event.clientX, window.innerWidth - menuWidth - 8),
      y: Math.min(event.clientY, window.innerHeight - menuHeight - 8),
    })
  }

  async function handleContextRefresh(item: MediaItem, replaceAll = false) {
    setContextMenu(null)
    setActionMsg(replaceAll ? '重新刮削请求已提交' : '刷新元数据请求已提交')
    try {
      const recursive = item.Type === 'Series' || item.Type === 'Season'
      await api.refreshItemMetadata(item.Id, replaceAll, recursive)
      setActionMsg(replaceAll ? '重新刮削请求已提交，正在后台处理' : '刷新元数据请求已提交，正在后台处理')
      if (refreshTimer.current !== undefined) window.clearTimeout(refreshTimer.current)
      refreshTimer.current = window.setTimeout(() => {
        refreshTimer.current = undefined
        if (showLibrarySections) {
          loadLibrarySections()
        } else {
          loadItems(page)
        }
      }, 1500)
    } catch (e) {
      setActionMsg(e instanceof Error ? e.message : '刷新失败')
    }
  }

  async function handleUserState(item: MediaItem, field: 'favorite' | 'played') {
    setContextMenu(null)
    try {
      if (field === 'favorite') {
        await api.setFavorite(item.Id, !item.UserData?.IsFavorite)
        setActionMsg(item.UserData?.IsFavorite ? '已取消收藏' : '已添加到收藏')
      } else {
        await api.setPlayed(item.Id, !item.UserData?.Played)
        setActionMsg(item.UserData?.Played ? '已标记为未播放' : '已标记为已播放')
      }
      if (showLibrarySections) loadLibrarySections(); else loadItems(page)
    } catch (error) {
      setActionMsg(error instanceof Error ? error.message : '更新用户状态失败')
    }
  }

  function goToNavigationIndex(index: number) {
    rememberCurrentView()
    if (index < 0 && !activeLibrary && entryOrigin === 'home') {
      navigate('/home')
      return
    }

    const nextNavigation = index < 0 ? [] : navigation.slice(0, index + 1)
    const nextParams = new URLSearchParams(searchParams)
    nextParams.delete('item')
    nextParams.delete('detail')
    nextParams.delete('tab')
    nextParams.delete('parent')
    nextParams.delete('page')
    if (activeLibrary) nextParams.set('library', activeLibrary.Id)
    nextNavigation.forEach(parent => nextParams.append('parent', parent.Id))

    setSelectedItem(null)
    setSelectedDetailTab('info')
    setPage(0)
    setNavigation(nextNavigation)
    setSearchParams(nextParams)
  }

  function navigateToPage(pageNumber: number) {
    const nextParams = new URLSearchParams(searchParams)
    if (pageNumber > 0) nextParams.set('page', String(pageNumber))
    else nextParams.delete('page')
    setSearchParams(nextParams)
  }

  function closeItemDetail() {
    setSelectedItem(null)
    setSelectedDetailTab('info')
    if (!requestedItemId) return

    const routeState = location.state as { mediaOverlay?: boolean } | null
    if (routeState?.mediaOverlay) {
      navigate(-1)
      return
    }
    if (entryOrigin === 'home' && !activeLibrary && navigation.length === 0) {
      navigate('/home', { replace: true })
      return
    }

    const nextParams = new URLSearchParams(searchParams)
    nextParams.delete('item')
    nextParams.delete('detail')
    nextParams.delete('tab')
    setSearchParams(nextParams, { replace: true })
  }

  function handleRefresh() {
    if (showLibrarySections) {
      loadLibrarySections()
    } else {
      loadItems(page)
    }
    // 重新加载选中项的最新数据
    if (selectedItem) {
      api.getItem(selectedItem.Id, ITEM_FIELDS)
        .then(d => setSelectedItem(d as unknown as MediaItem))
        .catch(error => setActionMsg(error instanceof Error ? error.message : '刷新媒体详情失败'))
    }
  }

  const totalPages = Math.ceil(total / PAGE_SIZE)

  return (
    <div>
      <h1 className="page-title">
        {standaloneRequestedItem ? (selectedItem?.Name || '媒体详情') : '媒体内容'}
      </h1>

      {/* 统计 */}
      {!standaloneRequestedItem && counts && (
        <div className="stat-grid mb-6">
          <div className="stat-card">
            <div className="stat-value">{counts.MovieCount}</div>
            <div className="stat-label">🎬 电影</div>
          </div>
          <div className="stat-card">
            <div className="stat-value">{counts.SeriesCount}</div>
            <div className="stat-label">📺 剧集</div>
          </div>
          <div className="stat-card">
            <div className="stat-value">{counts.EpisodeCount}</div>
            <div className="stat-label">📋 单集</div>
          </div>
        </div>
      )}

      {/* 工具栏 */}
      {!standaloneRequestedItem && <div className="flex gap-2 mb-4 items-center" style={{ flexWrap: 'wrap' }}>
        {/* 排序 */}
        <select value={sortBy} onChange={e => setSortBy(e.target.value)} style={{ width: 120 }}>
          {SORT_OPTIONS.map(o => <option key={o.value} value={o.value}>{o.label}</option>)}
        </select>
        <button
          className="btn-ghost"
          style={{ padding: '6px 10px' }}
          onClick={() => setSortOrder(o => o === 'Ascending' ? 'Descending' : 'Ascending')}
          title={sortOrder === 'Ascending' ? '升序' : '降序'}
        >
          {sortOrder === 'Ascending' ? '↑' : '↓'}
        </button>

        {/* 搜索 */}
        <form onSubmit={handleSearch} className="flex gap-2" style={{ marginLeft: 'auto' }}>
          <input
            value={searchInput}
            onChange={e => setSearchInput(e.target.value)}
            placeholder="搜索..."
            style={{ width: 200 }}
          />
          <button type="submit" className="btn-ghost" style={{ padding: '6px 12px' }}>搜索</button>
          {search && (
            <button type="button" className="btn-ghost" style={{ padding: '6px 10px' }}
              onClick={() => { setSearch(''); setSearchInput('') }}>✕</button>
          )}
        </form>
      </div>}

      {(activeLibrary || navigation.length > 0) && (
      <div className="flex items-center gap-2 mb-4" style={{ flexWrap: 'wrap' }}>
        <button
          className="btn-ghost"
          style={{ padding: '5px 10px', fontSize: 13 }}
          onClick={() => goToNavigationIndex(-1)}
        >
          {activeLibrary?.Name || (entryOrigin === 'home' ? '首页' : '全部媒体库')}
        </button>
        {navigation.map((node, index) => (
          <span key={node.Id} className="flex items-center gap-2">
            <span className="text-muted">/</span>
            <button
              className="btn-ghost"
              style={{ padding: '5px 10px', fontSize: 13 }}
              disabled={index === navigation.length - 1}
              onClick={() => goToNavigationIndex(index)}
            >
              {node.Name}
            </button>
          </span>
        ))}
      </div>
      )}

      {actionMsg && (
        <div className="alert alert-info mb-4" style={{ fontSize: 13 }}>
          {actionMsg}
        </div>
      )}

      {currentParent && parentDetail && (
        <section
          aria-label={`${parentDetail.Name}简介`}
          style={{
            display: 'flex', gap: 20, alignItems: 'flex-start', flexWrap: 'wrap',
            padding: '0 0 20px', marginBottom: 20, borderBottom: '1px solid var(--border)',
          }}
        >
          <SafeImage
            src={parentDetail.ImageTags?.Primary
              ? imageUrl(`/Items/${parentDetail.Id}/Images/Primary?maxHeight=300&quality=85`)
              : null}
            alt={parentDetail.Name}
            style={{ width: 112, height: 168, objectFit: 'cover', borderRadius: 4, background: 'var(--bg3)' }}
            fallback={<div style={{ width: 112, height: 168, background: 'var(--bg3)', borderRadius: 4 }} />}
          />
          <div style={{ flex: '1 1 320px', minWidth: 0 }}>
            <h2 style={{ margin: '0 0 8px', fontSize: 22 }}>{parentDetail.Name}</h2>
            <div className="text-muted text-sm" style={{ marginBottom: 12 }}>
              {parentDetail.ProductionYear || ''}
              {parentDetail.CommunityRating && <span style={{ marginLeft: 8 }}>★ {parentDetail.CommunityRating.toFixed(1)}</span>}
            </div>
            {parentDetail.Overview && (
              <p style={{ margin: 0, maxWidth: 900, color: 'var(--text2)', lineHeight: 1.65, whiteSpace: 'pre-wrap' }}>
                {parentDetail.Overview}
              </p>
            )}
          </div>
        </section>
      )}

      {/* 内容区 */}
      {standaloneRequestedItem ? (
        <div className="card" style={{ textAlign: 'center', padding: 48 }}>
          <p className="text-muted">{selectedItem ? '媒体详情已打开' : '正在加载媒体详情...'}</p>
        </div>
      ) : loading ? (
        <div className="text-muted" style={{ padding: 40, textAlign: 'center' }}>加载中...</div>
      ) : showLibrarySections ? (
        librarySections.length === 0 || librarySections.every(section => section.items.length === 0) ? (
          <div className="card" style={{ textAlign: 'center', padding: 60 }}>
            <div style={{ fontSize: 48, marginBottom: 16 }}>📭</div>
            <p style={{ fontSize: 16, fontWeight: 500 }}>媒体库为空</p>
            <p className="text-muted text-sm" style={{ marginTop: 8 }}>
              请先在媒体库页面添加媒体目录并触发扫描
            </p>
          </div>
        ) : (
          <div style={{ display: 'flex', flexDirection: 'column', gap: 28 }}>
            {librarySections.filter(section => section.items.length > 0).map(section => (
              <section key={section.library.Id}>
                <div className="flex items-center justify-between mb-3">
                  <div>
                    <h2 style={{ fontSize: 17, fontWeight: 700, margin: 0 }}>{section.library.Name}</h2>
                    <div className="text-muted text-sm" style={{ marginTop: 2 }}>
                      {section.library.CollectionType === 'tvshows' ? '剧集' : section.library.CollectionType === 'movies' ? '电影' : section.library.CollectionType} · 共 {section.total} 个项目
                    </div>
                  </div>
                </div>
                <div style={{
                  display: 'grid',
                  gridTemplateColumns: 'repeat(auto-fill, minmax(140px, 1fr))',
                  gap: 12,
                }}>
                  {section.items.map(item => (
                    <ItemCard
                      key={item.Id}
                      item={item}
                      onClick={() => handleItemClick(item, section.library)}
                      onContextMenu={(event) => openContextMenu(item, event, section.library)}
                    />
                  ))}
                </div>
                {Math.ceil(section.total / PAGE_SIZE) > 1 && (
                  <div className="flex gap-2 items-center justify-between mt-4">
                    <button
                      className="btn-ghost"
                      disabled={section.page === 0}
                      onClick={() => void loadLibrarySectionPage(section.library, section.page - 1)}
                    >
                      ← 上一页
                    </button>
                    <span className="text-muted text-sm">
                      第 {section.page + 1} / {Math.ceil(section.total / PAGE_SIZE)} 页
                    </span>
                    <button
                      className="btn-ghost"
                      disabled={section.page >= Math.ceil(section.total / PAGE_SIZE) - 1}
                      onClick={() => void loadLibrarySectionPage(section.library, section.page + 1)}
                    >
                      下一页 →
                    </button>
                  </div>
                )}
              </section>
            ))}
          </div>
        )
      ) : items.length === 0 ? (
        <div className="card" style={{ textAlign: 'center', padding: 60 }}>
          <div style={{ fontSize: 48, marginBottom: 16 }}>📭</div>
          <p style={{ fontSize: 16, fontWeight: 500 }}>
            {search ? `没有找到 "${search}" 的相关内容` : '媒体库为空'}
          </p>
          <p className="text-muted text-sm" style={{ marginTop: 8 }}>
            {search ? '尝试其他关键词' : '请先在媒体库页面添加媒体目录并触发扫描'}
          </p>
        </div>
      ) : (
        <>
          <div className="text-muted text-sm mb-3">
            {rootTitle()} · 共 {total} 个项目{search ? `（搜索：${search}）` : ''}
          </div>
          <div style={{
            display: 'grid',
            gridTemplateColumns: 'repeat(auto-fill, minmax(140px, 1fr))',
            gap: 12,
          }}>
            {items.map(item => (
              <ItemCard
                key={item.Id}
                item={item}
                onClick={() => handleItemClick(item)}
                onContextMenu={(event) => openContextMenu(item, event)}
              />
            ))}
          </div>

          {/* 分页 */}
          {totalPages > 1 && (
            <div className="flex gap-2 items-center justify-between mt-6">
              <button
                className="btn-ghost"
                disabled={page === 0}
                onClick={() => navigateToPage(page - 1)}
              >
                ← 上一页
              </button>
              <span className="text-muted text-sm">
                第 {page + 1} / {totalPages} 页
              </span>
              <button
                className="btn-ghost"
                disabled={page >= totalPages - 1}
                onClick={() => navigateToPage(page + 1)}
              >
                下一页 →
              </button>
            </div>
          )}
        </>
      )}

      {contextMenu && (
        <div
          className="context-menu"
          style={{
            left: contextMenu.x,
            top: contextMenu.y,
          }}
          onClick={event => event.stopPropagation()}
        >
          {(contextMenu.item.Type === 'Series' || contextMenu.item.Type === 'Season') && !search && (
            <button
              className="context-menu-item"
              onClick={() => {
                setContextMenu(null)
                handleItemClick(contextMenu.item, contextMenu.library)
              }}
            >
              打开
            </button>
          )}
          <button
            className="context-menu-item"
            onClick={() => {
              setContextMenu(null)
              handleIdentifyClick(contextMenu.item)
            }}
          >
            识别
          </button>
          <button className="context-menu-item" onClick={() => void handleUserState(contextMenu.item, 'favorite')}>
            {contextMenu.item.UserData?.IsFavorite ? '取消收藏' : '添加到收藏'}
          </button>
          <button className="context-menu-item" onClick={() => void handleUserState(contextMenu.item, 'played')}>
            {contextMenu.item.UserData?.Played ? '标记为未播放' : '标记为已播放'}
          </button>
          <button className="context-menu-item" onClick={() => { setContextMenu(null); openItemDetail(contextMenu.item, 'info') }}>
            查看详情
          </button>
          <button
            className="context-menu-item"
            onClick={() => void handleContextRefresh(contextMenu.item, false)}
          >
            刷新元数据
          </button>
          <button
            className="context-menu-item danger"
            onClick={() => void handleContextRefresh(contextMenu.item, true)}
          >
            重新刮削（覆盖全部）
          </button>
        </div>
      )}

      {/* 详情弹窗 */}
      {selectedItem && requestedItemId && (
        <ItemDetail
          item={selectedItem}
          onClose={closeItemDetail}
          onRefresh={handleRefresh}
          initialTab={selectedDetailTab}
        />
      )}
    </div>
  )
}
