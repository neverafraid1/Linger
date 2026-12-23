import { useState, useCallback, useRef, useEffect } from 'react'
import { useNavigate, useSearchParams } from 'react-router-dom'
import { Film, Search, Star, Tv, UserRound, X } from 'lucide-react'
import { api } from '../api'
import { formatRuntime, itemImageUrl } from '../lib/format'
import ItemDetailModal from '../components/ItemDetailModal'
import SafeImage from '../components/SafeImage'
import { Button } from '../components/ui/button'
import { Input } from '../components/ui/input'
import { AlertBanner, Badge, Card, EmptyState, LoadingState, PageHeader, Pagination } from '../components/ui/primitives'
import { cn } from '../lib/utils'

const PAGE_SIZE = 50

interface SearchResult {
  Id: string
  Name: string
  Type: string
  ProductionYear?: number
  CommunityRating?: number
  Overview?: string
  ImageTags?: Record<string, string>
  BackdropImageTags?: string[]
  SeriesName?: string
  RunTimeTicks?: number
}

const TYPE_LABELS: Record<string, string> = {
  Movie: '电影',
  Series: '剧集',
  Episode: '单集',
  Season: '季',
  Person: '人物',
}

const DEFAULT_INCLUDE_TYPES = 'Movie,Series,Episode,Person'

const TYPE_FILTER_OPTIONS = [
  { value: 'all', label: '全部' },
  { value: 'Movie', label: '电影' },
  { value: 'Series', label: '剧集' },
  { value: 'Episode', label: '单集' },
  { value: 'Person', label: '人物' },
] as const

export default function SearchPage() {
  const navigate = useNavigate()
  const [searchParams, setSearchParams] = useSearchParams()
  const initialQuery = searchParams.get('q') || ''
  const [query, setQuery] = useState(initialQuery)
  const [committedQuery, setCommittedQuery] = useState(initialQuery.trim())
  const [results, setResults] = useState<SearchResult[]>([])
  const [loading, setLoading] = useState(false)
  const [searched, setSearched] = useState(false)
  const [typeFilter, setTypeFilter] = useState('all')
  const [error, setError] = useState('')
  const [page, setPage] = useState(0)
  const [total, setTotal] = useState(0)
  const [detailItem, setDetailItem] = useState<SearchResult | null>(null)
  const requestSequence = useRef(0)

  const search = useCallback(async (q: string, pageNumber = 0, nextType = 'all') => {
    const trimmed = q.trim()
    if (!trimmed) return
    const sequence = ++requestSequence.current
    setCommittedQuery(trimmed)
    setTypeFilter(nextType)
    setLoading(true)
    setSearched(true)
    setError('')
    try {
      const data = await api.getItems({
        UserId: api.getCurrentUserId(),
        SearchTerm: trimmed,
        Recursive: true,
        StartIndex: pageNumber * PAGE_SIZE,
        Limit: PAGE_SIZE,
        Fields: 'Overview,RunTimeTicks,OfficialRating,CommunityRating',
        IncludeItemTypes: nextType === 'all' ? DEFAULT_INCLUDE_TYPES : nextType,
      })
      if (sequence === requestSequence.current) {
        setResults(data.Items || [])
        setTotal(data.TotalRecordCount || 0)
        setPage(pageNumber)
      }
    } catch (e) {
      if (sequence === requestSequence.current) {
        setError(e instanceof Error ? e.message : '搜索失败')
        setResults([])
        setTotal(0)
      }
    } finally {
      if (sequence === requestSequence.current) setLoading(false)
    }
  }, [])

  useEffect(() => {
    const paramQ = searchParams.get('q') || ''
    if (paramQ) {
      setQuery(paramQ)
      void search(paramQ, 0, 'all')
    }
  }, [searchParams, search])

  function handleSubmit(e: React.FormEvent) {
    e.preventDefault()
    const trimmed = query.trim()
    if (!trimmed) return
    if (trimmed === (searchParams.get('q') || '').trim()) {
      void search(trimmed, 0, 'all')
    } else {
      setSearchParams({ q: trimmed })
    }
  }

  function openResult(item: SearchResult) {
    if (item.Type === 'Series' || item.Type === 'Season') {
      navigate(`/media?parent=${encodeURIComponent(item.Id)}`, {
        state: { parentPreview: item },
      })
      return
    }
    if (item.Type === 'Movie' || item.Type === 'Episode') {
      setDetailItem(item)
    }
  }

  return (
    <div>
      <PageHeader title="搜索" />
      {error && <AlertBanner tone="error">{error}</AlertBanner>}

      <form onSubmit={handleSubmit} className="mb-5 flex max-w-xl gap-2">
        <div className="relative flex-1">
          <Search className="pointer-events-none absolute left-3 top-1/2 h-4 w-4 -translate-y-1/2 text-ink-faint" />
          <Input
            value={query}
            onChange={e => setQuery(e.target.value)}
            placeholder="电影、剧集、演员..."
            className="pl-9 pr-9"
            autoFocus
          />
          {query && (
            <button
              type="button"
              aria-label="清空"
              onClick={() => {
                requestSequence.current += 1
                setQuery('')
                setCommittedQuery('')
                setTypeFilter('all')
                setResults([])
                setTotal(0)
                setPage(0)
                setSearched(false)
                setSearchParams({})
              }}
              className="absolute right-2 top-1/2 -translate-y-1/2 rounded p-1 text-ink-faint hover:text-ink"
            >
              <X className="h-3.5 w-3.5" />
            </button>
          )}
        </div>
        <Button type="submit" variant="primary" disabled={loading}>
          {loading ? '搜索中...' : '搜索'}
        </Button>
      </form>

      {searched && committedQuery && (
        <div className="mb-4 flex flex-wrap gap-1.5">
          {TYPE_FILTER_OPTIONS.map(option => {
            const active = typeFilter === option.value
            const label = active && !loading ? `${option.label} (${total})` : option.label
            return (
              <button
                key={option.value}
                type="button"
                disabled={loading}
                onClick={() => void search(committedQuery, 0, option.value)}
                className={cn(
                  'rounded-full px-3 py-1 text-xs font-medium transition-colors',
                  active
                    ? 'bg-accent-soft text-accent'
                    : 'bg-subtle text-ink-muted hover:text-ink',
                )}
              >
                {label}
              </button>
            )
          })}
        </div>
      )}

      {loading && results.length === 0 ? (
        <LoadingState label="搜索中..." />
      ) : searched && results.length === 0 ? (
        <Card>
          <EmptyState icon={<Search className="h-5 w-5" />} title="无匹配结果" />
        </Card>
      ) : results.length > 0 ? (
        <div className={cn('transition-opacity duration-150', loading && 'opacity-60 pointer-events-none')}>
          <Card className="divide-y divide-line overflow-hidden">
            {results.map(item => {
              const posterUrl = item.ImageTags?.Primary
                ? itemImageUrl(item.Id, 'Primary', { tag: item.ImageTags.Primary, maxHeight: 96, quality: 80 })
                : null
              const clickable = item.Type !== 'Person'
              return (
                <div
                  key={item.Id}
                  onClick={() => clickable && openResult(item)}
                  className={cn(
                    'flex items-start gap-3.5 px-4 py-3 transition-colors',
                    clickable && 'cursor-pointer hover:bg-subtle/60',
                  )}
                >
                  <SafeImage
                    src={posterUrl}
                    alt={item.Name}
                    className="h-16 w-11 shrink-0 rounded-md object-cover"
                    fallback={
                      <div className="flex h-16 w-11 shrink-0 items-center justify-center rounded-md bg-subtle text-ink-faint">
                        {item.Type === 'Series' ? (
                          <Tv className="h-4 w-4" />
                        ) : item.Type === 'Person' ? (
                          <UserRound className="h-4 w-4" />
                        ) : (
                          <Film className="h-4 w-4" />
                        )}
                      </div>
                    }
                  />
                  <div className="min-w-0 flex-1">
                    <div className="flex flex-wrap items-center gap-2">
                      <span className="text-sm font-semibold text-ink">
                        {item.SeriesName ? `${item.SeriesName} · ` : ''}
                        {item.Name}
                      </span>
                      <Badge>{TYPE_LABELS[item.Type] || item.Type}</Badge>
                      {item.ProductionYear && <span className="text-xs text-ink-muted tabular-nums">{item.ProductionYear}</span>}
                      {item.CommunityRating && (
                        <Badge tone="accent">
                          <Star className="h-3 w-3 fill-current" />
                          {item.CommunityRating.toFixed(1)}
                        </Badge>
                      )}
                      {item.RunTimeTicks && <span className="text-xs text-ink-faint">{formatRuntime(item.RunTimeTicks)}</span>}
                    </div>
                    {item.Overview && (
                      <p className="mt-1 line-clamp-2 text-xs leading-relaxed text-ink-muted">{item.Overview}</p>
                    )}
                  </div>
                </div>
              )
            })}
          </Card>
          <Pagination
            page={page}
            totalPages={Math.ceil(total / PAGE_SIZE)}
            total={total}
            disabled={loading}
            onChange={next => void search(committedQuery, next, typeFilter)}
          />
        </div>
      ) : (
        <Card>
          <EmptyState icon={<Search className="h-5 w-5" />} title="输入关键词搜索" />
        </Card>
      )}

      {detailItem && (
        <ItemDetailModal
          itemId={detailItem.Id}
          initialItem={detailItem}
          onClose={() => setDetailItem(null)}
          onRefresh={() => { if (committedQuery) void search(committedQuery, page, typeFilter) }}
        />
      )}
    </div>
  )
}
