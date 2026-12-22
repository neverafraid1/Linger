import { useEffect, useState, useCallback, useRef } from 'react'
import { Activity, RefreshCw } from 'lucide-react'
import { api, type ActivityEntry } from '../api'
import { Button } from '../components/ui/button'
import { AlertBanner, Badge, Card, EmptyState, LoadingState, PageHeader } from '../components/ui/primitives'
import { Select } from '../components/ui/select'
import { formatRelativeTime } from '../lib/format'
import { getCachedView, setCachedView } from '../lib/viewCache'
import { cn } from '../lib/utils'

const ACTIVITY_CACHE_KEY = 'page:activity'

interface ActivitySnapshot {
  entries: ActivityEntry[]
  total: number
}

function severityDotClass(severity: string): string {
  switch (severity) {
    case 'Error':
    case 'Fatal': return 'bg-danger'
    case 'Warn': return 'bg-warning'
    case 'Info': return 'bg-accent'
    default: return 'bg-ink-faint'
  }
}

export default function ActivityPage() {
  const cached = getCachedView<ActivitySnapshot>(ACTIVITY_CACHE_KEY)
  const [entries, setEntries] = useState<ActivityEntry[]>(() => cached?.entries || [])
  const [total, setTotal] = useState(() => cached?.total || 0)
  const [loading, setLoading] = useState(!cached)
  const [hasLoaded, setHasLoaded] = useState(Boolean(cached))
  const [error, setError] = useState('')
  const [limit, setLimit] = useState(50)
  const [severityFilter, setSeverityFilter] = useState('')
  const loadRequest = useRef(0)

  const load = useCallback(() => {
    const request = ++loadRequest.current
    setLoading(true)
    setError('')
    api.getActivityLog(limit)
      .then(r => {
        if (request === loadRequest.current) {
          setEntries(r.Items)
          setTotal(r.TotalRecordCount)
          setHasLoaded(true)
          if (limit === 50) {
            setCachedView<ActivitySnapshot>(ACTIVITY_CACHE_KEY, { entries: r.Items, total: r.TotalRecordCount })
          }
        }
      })
      .catch(e => {
        if (request === loadRequest.current) setError(e instanceof Error ? e.message : '加载失败')
      })
      .finally(() => {
        if (request === loadRequest.current) setLoading(false)
      })
  }, [limit])

  useEffect(() => { load() }, [load])

  const filtered = severityFilter ? entries.filter(e => e.Severity === severityFilter) : entries

  return (
    <div>
      <PageHeader
        title="活动"
        count={total}
        actions={
          <div className="flex items-center gap-2 flex-wrap">
            <div className="w-28">
              <Select
                value={severityFilter}
                onValueChange={setSeverityFilter}
                options={[
                  { value: '', label: '全部级别' },
                  { value: 'Info', label: 'Info' },
                  { value: 'Warn', label: 'Warn' },
                  { value: 'Error', label: 'Error' },
                  { value: 'Fatal', label: 'Fatal' },
                  { value: 'Debug', label: 'Debug' },
                ]}
              />
            </div>
            <div className="w-28">
              <Select
                value={String(limit)}
                onValueChange={v => setLimit(Number(v))}
                options={[
                  { value: '50', label: '最近 50 条' },
                  { value: '100', label: '最近 100 条' },
                  { value: '200', label: '最近 200 条' },
                ]}
              />
            </div>
            <Button variant="secondary" size="sm" onClick={load} disabled={loading}>
              <RefreshCw className={cn('h-3.5 w-3.5', loading && 'animate-spin')} />
              刷新
            </Button>
          </div>
        }
      />

      {error && <AlertBanner tone="error">{error}</AlertBanner>}

      {loading && !hasLoaded ? (
        <LoadingState />
      ) : filtered.length === 0 ? (
        <Card>
          <EmptyState icon={<Activity className="h-5 w-5" />} title="暂无活动记录" />
        </Card>
      ) : (
        <Card className={cn('divide-y divide-line overflow-hidden transition-opacity duration-150', loading && 'opacity-60')}>
          {filtered.map(entry => (
            <div key={entry.Id} className="flex items-start gap-3 px-4 py-3 transition-colors hover:bg-subtle/60">
              <span className={cn('mt-2 h-2 w-2 shrink-0 rounded-full', severityDotClass(entry.Severity))} />
              <div className="min-w-0 flex-1">
                <div className="flex items-center gap-2 flex-wrap">
                  <span className="text-sm font-medium text-ink">{entry.Name}</span>
                  {entry.UserName && <Badge>{entry.UserName}</Badge>}
                </div>
                {entry.ShortOverview && (
                  <div className="mt-0.5 text-xs text-ink-muted truncate">{entry.ShortOverview}</div>
                )}
                {entry.Overview && entry.Overview !== entry.ShortOverview && (
                  <div className="mt-0.5 text-xs text-ink-faint">{entry.Overview}</div>
                )}
              </div>
              <span className="shrink-0 text-xs text-ink-faint tabular-nums">
                {formatRelativeTime(entry.Date, { justNow: true, includeTimeOnFallback: true })}
              </span>
            </div>
          ))}
        </Card>
      )}
    </div>
  )
}
