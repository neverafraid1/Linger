import { useState, useCallback, useRef } from 'react'
import { api, imageUrl } from '../api'
import SafeImage from '../components/SafeImage'

const PAGE_SIZE = 50

interface SearchResult {
  Id: string
  Name: string
  Type: string
  ProductionYear?: number
  CommunityRating?: number
  Overview?: string
  ImageTags?: Record<string, string>
  SeriesName?: string
  IndexNumber?: number
  ParentIndexNumber?: number
  RunTimeTicks?: number
}

const TYPE_LABELS: Record<string, string> = {
  Movie: '电影', Series: '剧集', Episode: '单集', Season: '季',
  Person: '人物', Genre: '类型', Studio: '制片公司',
}

function formatRuntime(ticks?: number): string {
  if (!ticks) return ''
  const mins = Math.round(ticks / 600_000_000)
  if (mins < 60) return `${mins}分钟`
  return `${Math.floor(mins / 60)}小时${mins % 60 ? ` ${mins % 60}分钟` : ''}`
}

export default function SearchPage() {
  const [query, setQuery] = useState('')
  const [results, setResults] = useState<SearchResult[]>([])
  const [loading, setLoading] = useState(false)
  const [searched, setSearched] = useState(false)
  const [typeFilter, setTypeFilter] = useState('all')
  const [error, setError] = useState('')
  const [page, setPage] = useState(0)
  const [total, setTotal] = useState(0)
  const inputRef = useRef<HTMLInputElement>(null)
  const requestSequence = useRef(0)

  const search = useCallback(async (q: string, pageNumber = 0) => {
    if (!q.trim()) return
    const sequence = ++requestSequence.current
    setLoading(true)
    setSearched(true)
    setError('')
    try {
      const data = await api.getItems({
        UserId: api.getCurrentUserId(),
        SearchTerm: q,
        Recursive: true,
        StartIndex: pageNumber * PAGE_SIZE,
        Limit: PAGE_SIZE,
        Fields: 'Overview,RunTimeTicks,OfficialRating,CommunityRating',
        IncludeItemTypes: 'Movie,Series,Episode,Person',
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
      }
    } finally {
      if (sequence === requestSequence.current) setLoading(false)
    }
  }, [])

  function handleSubmit(e: React.FormEvent) {
    e.preventDefault()
    void search(query, 0)
  }

  const filtered = typeFilter === 'all'
    ? results
    : results.filter(r => r.Type === typeFilter)

  const typeCounts = results.reduce((acc, r) => {
    acc[r.Type] = (acc[r.Type] || 0) + 1
    return acc
  }, {} as Record<string, number>)

  const availableTypes = Object.keys(typeCounts)
  const totalPages = Math.ceil(total / PAGE_SIZE)

  return (
    <div>
      <h1 className="page-title">搜索</h1>
      {error && <div className="alert alert-error mb-4">{error}</div>}

      {/* 搜索框 */}
      <form onSubmit={handleSubmit} style={{ marginBottom: 24 }}>
        <div className="flex gap-2" style={{ maxWidth: 600 }}>
          <input
            ref={inputRef}
            value={query}
            onChange={e => setQuery(e.target.value)}
            placeholder="搜索电影、剧集、演员..."
            style={{ flex: 1, fontSize: 15, padding: '10px 14px' }}
            autoFocus
          />
          <button type="submit" className="btn-primary" style={{ padding: '10px 20px' }} disabled={loading}>
            {loading ? '搜索中...' : '搜索'}
          </button>
          {query && (
            <button type="button" className="btn-ghost" style={{ padding: '10px 12px' }}
              onClick={() => { requestSequence.current += 1; setQuery(''); setResults([]); setTotal(0); setPage(0); setSearched(false); setLoading(false); setError(''); inputRef.current?.focus() }}>
              ✕
            </button>
          )}
        </div>
      </form>

      {/* 类型过滤 */}
      {searched && results.length > 0 && (
        <div className="flex gap-2 mb-4 flex-wrap">
          <button
            className={`badge ${typeFilter === 'all' ? 'badge-blue' : 'badge-gray'}`}
            style={{ cursor: 'pointer', padding: '4px 12px', fontSize: 12 }}
            onClick={() => setTypeFilter('all')}
          >
            全部 ({results.length})
          </button>
          {availableTypes.map(t => (
            <button
              key={t}
              className={`badge ${typeFilter === t ? 'badge-blue' : 'badge-gray'}`}
              style={{ cursor: 'pointer', padding: '4px 12px', fontSize: 12 }}
              onClick={() => setTypeFilter(t)}
            >
              {TYPE_LABELS[t] || t} ({typeCounts[t]})
            </button>
          ))}
        </div>
      )}

      {/* 结果 */}
      {loading ? (
        <div className="text-muted">搜索中...</div>
      ) : searched && filtered.length === 0 ? (
        <div className="empty-state">
          <div className="empty-state-icon">🔍</div>
          <div className="empty-state-title">没有找到结果</div>
          <div className="empty-state-desc">尝试其他关键词</div>
        </div>
      ) : filtered.length > 0 ? (
        <>
          <div className="text-muted text-sm mb-3">共 {total} 条结果</div>
          <div className="card-flat" style={{ border: '1px solid var(--border)' }}>
            {filtered.map(item => {
              const posterUrl = item.ImageTags?.Primary
                ? imageUrl(`/Items/${item.Id}/Images/Primary?maxHeight=80&quality=80`)
                : null
              return (
                <div key={item.Id} className="list-item" style={{ alignItems: 'flex-start' }}>
                  {/* 封面 */}
                  <SafeImage
                    src={posterUrl}
                    alt={item.Name}
                    style={{ width: 40, height: 60, objectFit: 'cover', borderRadius: 4, flexShrink: 0 }}
                    fallback={
                      <div style={{
                        width: 40, height: 60, background: 'var(--bg3)', borderRadius: 4,
                        flexShrink: 0, display: 'flex', alignItems: 'center', justifyContent: 'center', fontSize: 18,
                      }}>
                        {item.Type === 'Movie' ? '🎬' : item.Type === 'Series' ? '📺' : item.Type === 'Person' ? '👤' : '📄'}
                      </div>
                    }
                  />

                  {/* 内容 */}
                  <div style={{ flex: 1, minWidth: 0 }}>
                    <div className="flex items-center gap-2 mb-1 flex-wrap">
                      <span style={{ fontSize: 14, fontWeight: 500 }}>
                        {item.SeriesName ? `${item.SeriesName} · ` : ''}{item.Name}
                      </span>
                      <span className="badge badge-gray" style={{ fontSize: 10 }}>
                        {TYPE_LABELS[item.Type] || item.Type}
                      </span>
                      {item.ProductionYear && (
                        <span className="text-muted text-sm">{item.ProductionYear}</span>
                      )}
                      {item.CommunityRating && (
                        <span className="badge badge-blue" style={{ fontSize: 10 }}>
                          ★ {item.CommunityRating.toFixed(1)}
                        </span>
                      )}
                      {item.RunTimeTicks && (
                        <span className="text-muted text-sm">{formatRuntime(item.RunTimeTicks)}</span>
                      )}
                    </div>
                    {item.Overview && (
                      <p className="text-muted text-sm" style={{
                        overflow: 'hidden', display: '-webkit-box',
                        WebkitLineClamp: 2, WebkitBoxOrient: 'vertical',
                        lineHeight: 1.5,
                      }}>
                        {item.Overview}
                      </p>
                    )}
                    <div className="text-muted" style={{ fontSize: 11, marginTop: 4, fontFamily: 'monospace' }}>
                      {item.Id}
                    </div>
                  </div>
                </div>
              )
            })}
          </div>
          {totalPages > 1 && (
            <div className="flex gap-2 items-center justify-between mt-4">
              <button className="btn-ghost" disabled={page === 0 || loading} onClick={() => void search(query, page - 1)}>← 上一页</button>
              <span className="text-muted text-sm">第 {page + 1} / {totalPages} 页</span>
              <button className="btn-ghost" disabled={page >= totalPages - 1 || loading} onClick={() => void search(query, page + 1)}>下一页 →</button>
            </div>
          )}
        </>
      ) : !searched ? (
        <div className="empty-state">
          <div className="empty-state-icon">🔍</div>
          <div className="empty-state-title">输入关键词开始搜索</div>
          <div className="empty-state-desc">支持搜索电影、剧集、演员名称</div>
        </div>
      ) : null}
    </div>
  )
}
