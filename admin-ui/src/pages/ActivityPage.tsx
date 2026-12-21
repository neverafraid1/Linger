import { useEffect, useState, useCallback, useRef } from 'react'
import { api, ActivityEntry } from '../api'

function formatDate(dateStr: string): string {
  const d = new Date(dateStr)
  const diff = Date.now() - d.getTime()
  const mins = Math.floor(diff / 60000)
  if (mins < 1) return '刚刚'
  if (mins < 60) return `${mins} 分钟前`
  const hours = Math.floor(mins / 60)
  if (hours < 24) return `${hours} 小时前`
  return d.toLocaleString('zh-CN', { month: '2-digit', day: '2-digit', hour: '2-digit', minute: '2-digit' })
}

function severityDot(severity: string): { color: string; label: string } {
  switch (severity) {
    case 'Error':
    case 'Fatal':   return { color: 'var(--danger)',  label: '错误' }
    case 'Warn':    return { color: 'var(--warning)', label: '警告' }
    case 'Info':    return { color: 'var(--accent)',  label: '信息' }
    case 'Debug':   return { color: 'var(--text3)',   label: '调试' }
    default:        return { color: 'var(--text2)',   label: severity }
  }
}

const SEVERITY_OPTIONS = ['', 'Info', 'Warn', 'Error', 'Fatal', 'Debug']

export default function ActivityPage() {
  const [entries, setEntries] = useState<ActivityEntry[]>([])
  const [total, setTotal] = useState(0)
  const [loading, setLoading] = useState(true)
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
        }
      })
      .catch(e => { if (request === loadRequest.current) setError(e instanceof Error ? e.message : '加载失败') })
      .finally(() => { if (request === loadRequest.current) setLoading(false) })
  }, [limit])

  useEffect(() => { load() }, [load])

  const filtered = severityFilter
    ? entries.filter(e => e.Severity === severityFilter)
    : entries

  return (
    <div>
      <div className="flex items-center justify-between mb-6">
        <div className="flex items-center gap-3">
          <h1 className="page-title" style={{ marginBottom: 0 }}>活动日志</h1>
          <span className="badge badge-gray">{total}</span>
        </div>
        <div className="flex gap-2 items-center">
          <select
            value={severityFilter}
            onChange={e => setSeverityFilter(e.target.value)}
            style={{ width: 100 }}
          >
            <option value="">全部级别</option>
            {SEVERITY_OPTIONS.filter(Boolean).map(s => (
              <option key={s} value={s}>{s}</option>
            ))}
          </select>
          <select
            value={limit}
            onChange={e => setLimit(Number(e.target.value))}
            style={{ width: 100 }}
          >
            <option value={50}>最近 50 条</option>
            <option value={100}>最近 100 条</option>
            <option value={200}>最近 200 条</option>
          </select>
          <button className="btn-ghost" style={{ padding: '5px 12px', fontSize: 12 }} onClick={load}>
            ↻ 刷新
          </button>
        </div>
      </div>

      {error && <div className="alert alert-error mb-4">{error}</div>}

      {loading ? (
        <div className="text-muted">加载中...</div>
      ) : filtered.length === 0 ? (
        <div className="empty-state">
          <div className="empty-state-icon">📊</div>
          <div className="empty-state-title">暂无活动记录</div>
        </div>
      ) : (
        <div className="card-flat" style={{ border: '1px solid var(--border)' }}>
          {filtered.map(e => {
            const { color, label } = severityDot(e.Severity)
            return (
              <div key={e.Id} className="list-item">
                {/* 严重性指示点 */}
                <div style={{
                  width: 8, height: 8, borderRadius: '50%',
                  background: color, flexShrink: 0, marginTop: 6,
                }} title={label} />

                {/* 内容 */}
                <div style={{ flex: 1, minWidth: 0 }}>
                  <div className="flex items-center gap-2 mb-1">
                    <span style={{ fontSize: 14, fontWeight: 500 }}>{e.Name}</span>
                    {e.UserName && (
                      <span className="badge badge-gray" style={{ fontSize: 10 }}>
                        👤 {e.UserName}
                      </span>
                    )}
                  </div>
                  {e.ShortOverview && (
                    <div className="text-muted text-sm truncate">{e.ShortOverview}</div>
                  )}
                  {e.Overview && e.Overview !== e.ShortOverview && (
                    <div className="text-muted text-sm" style={{ marginTop: 2, fontSize: 12 }}>
                      {e.Overview}
                    </div>
                  )}
                </div>

                {/* 时间 */}
                <div className="text-muted" style={{ fontSize: 11, whiteSpace: 'nowrap', flexShrink: 0 }}>
                  {formatDate(e.Date)}
                </div>
              </div>
            )
          })}
        </div>
      )}
    </div>
  )
}
