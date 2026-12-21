import { useEffect, useState, useCallback } from 'react'
import { Link } from 'react-router-dom'
import { api, SystemInfo, Session, ScheduledTask, ActivityEntry } from '../api'

function formatRelativeTime(dateStr: string): string {
  const diff = Date.now() - new Date(dateStr).getTime()
  const secs = Math.floor(diff / 1000)
  if (secs < 60) return `${secs}秒前`
  const mins = Math.floor(secs / 60)
  if (mins < 60) return `${mins}分钟前`
  const hours = Math.floor(mins / 60)
  if (hours < 24) return `${hours}小时前`
  return new Date(dateStr).toLocaleDateString('zh-CN')
}

function formatDuration(ticks?: number): string {
  if (!ticks) return ''
  const totalSecs = Math.floor(ticks / 10_000_000)
  const h = Math.floor(totalSecs / 3600)
  const m = Math.floor((totalSecs % 3600) / 60)
  const s = totalSecs % 60
  if (h > 0) return `${h}:${String(m).padStart(2, '0')}:${String(s).padStart(2, '0')}`
  return `${m}:${String(s).padStart(2, '0')}`
}

function avatarColor(name: string): string {
  const colors = ['#e53935','#d81b60','#8e24aa','#5e35b1','#1e88e5','#00897b','#43a047','#fb8c00']
  let h = 0
  for (let i = 0; i < name.length; i++) h = name.charCodeAt(i) + ((h << 5) - h)
  return colors[Math.abs(h) % colors.length]
}

// ── 服务器信息卡片 ──────────────────────────────────────────
function ServerInfoCard({ info, counts }: { info: SystemInfo; counts: Record<string, number> }) {
  const [scanning, setScanning] = useState(false)
  const [scanMsg, setScanMsg] = useState('')
  const [scanError, setScanError] = useState('')

  async function handleScan() {
    setScanning(true); setScanMsg(''); setScanError('')
    try {
      await api.refreshLibrary()
      setScanMsg('扫描任务已提交')
    } catch (error) { setScanError(error instanceof Error ? error.message : '扫描任务提交失败') }
    finally { setScanning(false) }
  }

  return (
    <div className="card" style={{ marginBottom: 16 }}>
      <div className="flex items-center justify-between mb-4">
        <h2 style={{ fontSize: 16, fontWeight: 600 }}>{info.ServerName}</h2>
        <div className="flex gap-2">
          <button className="btn-ghost" style={{ padding: '5px 12px', fontSize: 12 }} onClick={handleScan} disabled={scanning}>
            {scanning ? '扫描中...' : '🔄 扫描媒体库'}
          </button>
        </div>
      </div>

      {scanMsg && <div className="alert alert-success mb-3">{scanMsg}</div>}
      {scanError && <div className="alert alert-error mb-3">{scanError}</div>}

      <div style={{ display: 'grid', gridTemplateColumns: '1fr 1fr', gap: '8px 24px', fontSize: 13 }}>
        {[
          ['版本', info.Version],
          ['操作系统', info.OperatingSystem],
          ['服务器 ID', info.Id?.slice(0, 16) + '...'],
          ['本地地址', info.LocalAddress || '-'],
        ].map(([label, value]) => (
          <div key={label} className="flex gap-2" style={{ padding: '6px 0', borderBottom: '1px solid var(--border)' }}>
            <span className="text-muted" style={{ minWidth: 80, flexShrink: 0 }}>{label}</span>
            <span className="truncate font-mono" style={{ fontSize: 12 }}>{value}</span>
          </div>
        ))}
      </div>

      {/* 媒体统计 */}
      <div style={{ display: 'grid', gridTemplateColumns: 'repeat(auto-fit, minmax(100px, 1fr))', gap: 10, marginTop: 16 }}>
        {[
          { label: '电影', value: counts.MovieCount ?? 0, icon: '🎬' },
          { label: '剧集', value: counts.SeriesCount ?? 0, icon: '📺' },
          { label: '单集', value: counts.EpisodeCount ?? 0, icon: '📋' },
        ].map(item => (
          <div key={item.label} style={{
            background: 'var(--bg3)', borderRadius: 'var(--radius)',
            padding: '12px 14px', textAlign: 'center',
          }}>
            <div style={{ fontSize: 20, marginBottom: 4 }}>{item.icon}</div>
            <div style={{ fontSize: 20, fontWeight: 700, color: 'var(--accent)', lineHeight: 1 }}>{item.value}</div>
            <div className="text-muted text-sm" style={{ marginTop: 3 }}>{item.label}</div>
          </div>
        ))}
      </div>
    </div>
  )
}

// ── 正在播放 ────────────────────────────────────────────────
function NowPlayingCard({ sessions }: { sessions: Session[] }) {
  const playing = sessions.filter(s => s.NowPlayingItem)

  return (
    <div className="card" style={{ marginBottom: 16 }}>
      <div className="flex items-center justify-between mb-3">
        <h3 style={{ fontSize: 14, fontWeight: 600 }}>正在播放</h3>
        <span className="badge badge-blue">{playing.length}</span>
      </div>
      {playing.length === 0 ? (
        <div className="text-muted text-sm" style={{ padding: '12px 0' }}>暂无播放活动</div>
      ) : (
        <div style={{ display: 'flex', flexDirection: 'column', gap: 10 }}>
          {playing.map(s => {
            const item = s.NowPlayingItem!
            const ps = s.PlayState
            const progress = item.RunTimeTicks && ps?.PositionTicks
              ? (ps.PositionTicks / item.RunTimeTicks) * 100 : null
            const userName = s.UserName || '未知'
            return (
              <div key={s.Id} style={{ display: 'flex', gap: 12, alignItems: 'flex-start' }}>
                <div style={{
                  width: 32, height: 32, borderRadius: '50%',
                  background: avatarColor(userName),
                  display: 'flex', alignItems: 'center', justifyContent: 'center',
                  fontSize: 13, fontWeight: 700, color: '#fff', flexShrink: 0,
                }}>
                  {userName.charAt(0).toUpperCase()}
                </div>
                <div style={{ flex: 1, minWidth: 0 }}>
                  <div className="flex gap-2 items-center" style={{ marginBottom: 3 }}>
                    <span style={{ fontSize: 13, fontWeight: 500 }}>{userName}</span>
                    <span className="text-muted text-sm">·</span>
                    <span className="text-muted text-sm">{s.Client}</span>
                    <span style={{
                      fontSize: 11, fontWeight: 600,
                      color: ps?.IsPaused ? 'var(--text2)' : 'var(--success)',
                    }}>
                      {ps?.IsPaused ? '⏸' : '▶'}
                    </span>
                  </div>
                  <div className="truncate" style={{ fontSize: 13 }}>
                    {item.SeriesName ? `${item.SeriesName} · ` : ''}{item.Name}
                  </div>
                  {progress !== null && (
                    <div className="flex gap-2 items-center" style={{ marginTop: 5 }}>
                      <div className="progress-bar" style={{ flex: 1, maxWidth: 200 }}>
                        <div className="progress-bar-fill" style={{ width: `${Math.min(progress, 100)}%` }} />
                      </div>
                      <span className="text-muted" style={{ fontSize: 11 }}>
                        {formatDuration(ps?.PositionTicks)} / {formatDuration(item.RunTimeTicks)}
                      </span>
                    </div>
                  )}
                </div>
              </div>
            )
          })}
        </div>
      )}
    </div>
  )
}

// ── 运行中的任务 ─────────────────────────────────────────────
function RunningTasksCard({ tasks }: { tasks: ScheduledTask[] }) {
  const running = tasks.filter(t => t.State === 'Running')
  if (running.length === 0) return null

  return (
    <div className="card" style={{ marginBottom: 16 }}>
      <div className="flex items-center justify-between mb-3">
        <h3 style={{ fontSize: 14, fontWeight: 600 }}>运行中的任务</h3>
        <span className="badge badge-orange">{running.length}</span>
      </div>
      {running.map(t => (
        <div key={t.Id} style={{ marginBottom: 10 }}>
          <div className="flex justify-between items-center mb-2">
            <span style={{ fontSize: 13 }}>{t.Name}</span>
            <span className="text-muted text-sm">
              {t.CurrentProgressPercentage != null ? `${t.CurrentProgressPercentage.toFixed(0)}%` : ''}
            </span>
          </div>
          <div className="progress-bar">
            <div className="progress-bar-fill running" style={{ width: `${t.CurrentProgressPercentage ?? 0}%` }} />
          </div>
        </div>
      ))}
    </div>
  )
}

// ── 活动日志 ─────────────────────────────────────────────────
function ActivityCard({ entries }: { entries: ActivityEntry[] }) {
  const severityColor = (s: string) => {
    if (s === 'Error' || s === 'Fatal') return 'var(--danger)'
    if (s === 'Warn') return 'var(--warning)'
    return 'var(--text2)'
  }

  return (
    <div className="card">
      <div className="flex items-center justify-between mb-3">
        <h3 style={{ fontSize: 14, fontWeight: 600 }}>最近活动</h3>
        <Link to="/activity" style={{ fontSize: 12, color: 'var(--accent)' }}>查看全部</Link>
      </div>
      {entries.length === 0 ? (
        <div className="text-muted text-sm" style={{ padding: '12px 0' }}>暂无活动记录</div>
      ) : (
        <div>
          {entries.slice(0, 8).map(e => (
            <div key={e.Id} style={{
              display: 'flex', gap: 10, alignItems: 'flex-start',
              padding: '8px 0', borderBottom: '1px solid var(--border)',
            }}>
              <div style={{
                width: 6, height: 6, borderRadius: '50%',
                background: severityColor(e.Severity),
                marginTop: 6, flexShrink: 0,
              }} />
              <div style={{ flex: 1, minWidth: 0 }}>
                <div className="truncate" style={{ fontSize: 13 }}>{e.Name}</div>
                {e.ShortOverview && (
                  <div className="truncate text-muted text-sm">{e.ShortOverview}</div>
                )}
              </div>
              <div className="text-muted" style={{ fontSize: 11, whiteSpace: 'nowrap', flexShrink: 0 }}>
                {formatRelativeTime(e.Date)}
              </div>
            </div>
          ))}
        </div>
      )}
    </div>
  )
}

// ── 主页面 ───────────────────────────────────────────────────
export default function DashboardPage() {
  const [info, setInfo] = useState<SystemInfo | null>(null)
  const [counts, setCounts] = useState<Record<string, number>>({})
  const [sessions, setSessions] = useState<Session[]>([])
  const [tasks, setTasks] = useState<ScheduledTask[]>([])
  const [activity, setActivity] = useState<ActivityEntry[]>([])
  const [loading, setLoading] = useState(true)
  const [error, setError] = useState('')

  const load = useCallback(async () => {
    setLoading(true)
    setError('')
    try {
      const [sysInfo, itemCounts, sess, taskList, actLog] = await Promise.all([
        api.getSystemInfo(),
        api.getItemCounts(),
        api.getSessions(),
        api.getScheduledTasks(),
        api.getActivityLog(20),
      ])
      setInfo(sysInfo)
      setCounts(itemCounts as Record<string, number>)
      setSessions(sess)
      setTasks(taskList)
      setActivity(actLog.Items)
    } catch (e) {
      setError(e instanceof Error ? e.message : '加载失败')
    } finally {
      setLoading(false)
    }
  }, [])

  useEffect(() => { load() }, [load])

  // 每 30 秒刷新 sessions 和 tasks
  useEffect(() => {
    let disposed = false
    let timer: number | undefined
    const refresh = async () => {
      try {
        const [nextSessions, nextTasks] = await Promise.all([api.getSessions(), api.getScheduledTasks()])
        if (!disposed) { setSessions(nextSessions); setTasks(nextTasks) }
      } catch { /* keep the last successful snapshot */ }
      if (!disposed) timer = window.setTimeout(() => void refresh(), 30_000)
    }
    timer = window.setTimeout(() => void refresh(), 30_000)
    return () => { disposed = true; if (timer !== undefined) window.clearTimeout(timer) }
  }, [])

  if (loading) return <div className="text-muted">加载中...</div>
  if (error) return <div className="alert alert-error">{error}</div>
  if (!info) return null

  return (
    <div>
      <div className="flex items-center justify-between mb-6">
        <h1 className="page-title" style={{ marginBottom: 0 }}>仪表盘</h1>
        <button className="btn-ghost" style={{ padding: '5px 12px', fontSize: 12 }} onClick={load}>
          ↻ 刷新
        </button>
      </div>

      <div style={{ display: 'grid', gridTemplateColumns: '1fr 340px', gap: 20, alignItems: 'start' }}>
        {/* 左列 */}
        <div>
          <ServerInfoCard info={info} counts={counts} />
          <RunningTasksCard tasks={tasks} />
          <NowPlayingCard sessions={sessions} />
        </div>
        {/* 右列 */}
        <div>
          <ActivityCard entries={activity} />
        </div>
      </div>
    </div>
  )
}
