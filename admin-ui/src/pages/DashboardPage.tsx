import { useEffect, useState } from 'react'
import { Link } from 'react-router-dom'
import { Activity, Clock3, Film, ListVideo, Pause, Play, RefreshCw, Server, Tv } from 'lucide-react'
import { api, type ActivityEntry, type ItemCounts, type ScheduledTask, type Session, type SystemInfo } from '../api'
import { useFeedback } from '../components/Feedback'
import { Button, RefreshButton } from '../components/ui/button'
import { AlertBanner, Badge, LoadingState, PageHeader, SectionCard, StatCard } from '../components/ui/primitives'
import { formatDuration, formatRelativeTime } from '../lib/format'
import { getCachedView, setCachedView } from '../lib/viewCache'
import { cn } from '../lib/utils'

const DASHBOARD_CACHE_KEY = 'page:dashboard'

interface DashboardSnapshot {
  info: SystemInfo | null
  counts: ItemCounts
  sessions: Session[]
  tasks: ScheduledTask[]
  activity: ActivityEntry[]
}

export default function DashboardPage() {
  const { toast } = useFeedback()
  const cached = getCachedView<DashboardSnapshot>(DASHBOARD_CACHE_KEY)
  const [snapshot, setSnapshot] = useState<DashboardSnapshot>(() => cached ?? {
    info: null, counts: {}, sessions: [], tasks: [], activity: [],
  })
  const { info, counts, sessions, tasks, activity } = snapshot
  const [refreshing, setRefreshing] = useState(!cached)
  const [scanning, setScanning] = useState(false)
  const [reload, setReload] = useState(0)
  const [loadError, setLoadError] = useState('')
  const [liveError, setLiveError] = useState('')
  const error = [loadError, liveError].filter(Boolean).join('。')

  useEffect(() => {
    if (snapshot.info) setCachedView(DASHBOARD_CACHE_KEY, snapshot)
  }, [snapshot])

  useEffect(() => {
    let disposed = false
    let timer: number | undefined
    let inFlight = false
    let queuedOnVisible = false
    let nextFull = true

    const isDocumentHidden = () =>
      typeof document !== 'undefined' && document.visibilityState === 'hidden'

    function clearScheduledTimer() {
      if (timer !== undefined) {
        window.clearTimeout(timer)
        timer = undefined
      }
    }

    function scheduleNext() {
      clearScheduledTimer()
      if (disposed || inFlight || isDocumentHidden()) return
      timer = window.setTimeout(() => {
        timer = undefined
        if (isDocumentHidden()) return
        void refresh(nextFull)
      }, 30_000)
    }

    async function refresh(full: boolean) {
      if (disposed) return
      if (inFlight) {
        queuedOnVisible = true
        return
      }
      clearScheduledTimer()
      inFlight = true
      try {
        const [sessionResult, taskResult, systemResult, countResult, logResult] = await Promise.allSettled([
          api.getSessions(),
          api.getScheduledTasks(),
          full ? api.getSystemInfo() : null,
          full ? api.getItemCounts() : null,
          full ? api.getActivityLog(12) : null,
        ])
        if (disposed) return

        const patch: Partial<DashboardSnapshot> = {}
        const failed: string[] = []
        if (sessionResult.status === 'fulfilled') patch.sessions = sessionResult.value
        else failed.push('会话')
        if (taskResult.status === 'fulfilled') patch.tasks = taskResult.value
        else failed.push('计划任务')
        setLiveError(failed.length ? `${failed.join('、')}刷新失败，数据可能已过期` : '')

        if (full) {
          const unavailable: string[] = []
          if (systemResult.status === 'fulfilled' && systemResult.value) patch.info = systemResult.value
          else unavailable.push('服务器信息')
          if (countResult.status === 'fulfilled' && countResult.value) patch.counts = countResult.value
          else unavailable.push('媒体统计')
          if (logResult.status === 'fulfilled' && logResult.value) patch.activity = logResult.value.Items
          else unavailable.push('活动记录')
          nextFull = unavailable.length > 0
          setLoadError(unavailable.length ? `${unavailable.join('、')}加载失败` : '')
          setRefreshing(false)
        }
        setSnapshot(current => ({ ...current, ...patch }))
      } finally {
        inFlight = false
        if (!disposed) {
          if (queuedOnVisible && !isDocumentHidden()) {
            queuedOnVisible = false
            void refresh(nextFull)
          } else {
            queuedOnVisible = false
            scheduleNext()
          }
        }
      }
    }

    function onVisibilityChange() {
      if (disposed) return
      if (isDocumentHidden()) {
        queuedOnVisible = false
        clearScheduledTimer()
      } else {
        void refresh(nextFull)
      }
    }

    if (typeof document !== 'undefined') {
      document.addEventListener('visibilitychange', onVisibilityChange)
    }

    setRefreshing(true)
    void refresh(true)
    return () => {
      disposed = true
      clearScheduledTimer()
      if (typeof document !== 'undefined') {
        document.removeEventListener('visibilitychange', onVisibilityChange)
      }
    }
  }, [reload])

  function load() {
    setReload(value => value + 1)
  }

  async function handleScan() {
    setScanning(true)
    try {
      await api.refreshLibrary()
      toast.info('已触发媒体库扫描')
      load()
    } catch (e) {
      toast.error(e instanceof Error ? e.message : '触发扫描失败')
    } finally {
      setScanning(false)
    }
  }

  if (!info && refreshing) return <LoadingState />
  if (!info) {
    return <AlertBanner action={<Button onClick={load}>重试</Button>}>{error || '服务器信息不可用'}</AlertBanner>
  }

  const playing = sessions.filter(s => s.NowPlayingItem)
  const runningTasks = tasks.filter(t => t.State === 'Running')

  const stats = [
    { label: '电影', value: counts.MovieCount ?? 0, icon: Film },
    { label: '剧集', value: counts.SeriesCount ?? 0, icon: Tv },
    { label: '单集', value: counts.EpisodeCount ?? 0, icon: ListVideo },
    { label: '正在播放', value: playing.length, icon: Play },
  ]

  return (
    <div>
      <PageHeader
        title="控制台"
        actions={
          <>
            <Button variant="secondary" size="sm" onClick={() => void handleScan()} disabled={scanning}>
              <RefreshCw className={cn('h-3.5 w-3.5', scanning && 'animate-spin')} />
              扫描媒体库
            </Button>
            <RefreshButton variant="ghost" onClick={load} spinning={refreshing} disabled={refreshing} />
          </>
        }
      />

      {error && <AlertBanner tone="error">{error}</AlertBanner>}

      <div className="mb-5 grid grid-cols-2 lg:grid-cols-4 gap-3">
        {stats.map(stat => (
          <StatCard key={stat.label} label={stat.label} value={stat.value.toLocaleString()} icon={stat.icon} />
        ))}
      </div>

      <div className="grid grid-cols-1 xl:grid-cols-[minmax(0,1fr)_360px] gap-5 items-start">
        <div className="space-y-4">
          <SectionCard
            title={info.ServerName}
            icon={<Server className="h-4 w-4" />}
            action={
              error ? <Badge tone="warning">刷新异常</Badge>
                : refreshing ? <Badge>检查中</Badge> : <Badge tone="success">在线</Badge>
            }
          >
            <div className="grid grid-cols-1 sm:grid-cols-2 gap-x-6">
              {[
                ['版本', info.Version, true],
                ['操作系统', info.OperatingSystemDisplayName || info.OperatingSystem, false],
                ['本地地址', info.LocalAddress || info.LocalAddresses?.[0] || '-', true],
                ['服务器 ID', info.Id || '-', true],
              ].map(([label, value, mono]) => (
                <div key={label as string} className="flex items-center justify-between gap-3 border-b border-line py-2.5 text-[13px]">
                  <span className="text-ink-faint shrink-0">{label}</span>
                  <span className={cn('text-ink font-medium truncate', mono && 'font-mono text-xs')}>
                    {value}
                  </span>
                </div>
              ))}
            </div>
          </SectionCard>

          {runningTasks.length > 0 && (
            <SectionCard
              title="运行中任务"
              icon={<Clock3 className="h-4 w-4" />}
              action={<Badge tone="warning">{runningTasks.length}</Badge>}
            >
              <div className="space-y-3.5">
                {runningTasks.map(task => (
                  <div key={task.Id} className="space-y-1.5">
                    <div className="flex items-center justify-between text-[13px]">
                      <span className="font-medium text-ink">{task.Name}</span>
                      <span className="text-xs text-ink-muted tabular-nums">
                        {task.CurrentProgressPercentage != null ? `${task.CurrentProgressPercentage.toFixed(0)}%` : ''}
                      </span>
                    </div>
                    <div className="h-1.5 overflow-hidden rounded-full bg-subtle">
                      <div
                        className="h-full rounded-full bg-success transition-all"
                        style={{ width: `${task.CurrentProgressPercentage ?? 0}%` }}
                      />
                    </div>
                  </div>
                ))}
              </div>
            </SectionCard>
          )}

          <SectionCard
            title="正在播放"
            icon={<Play className="h-4 w-4" />}
            action={
              <Link to="/sessions" className="text-xs font-medium text-accent hover:text-accent-hover">
                查看会话
              </Link>
            }
          >
            {playing.length === 0 ? (
              <div className="py-4 text-center text-xs text-ink-faint">暂无播放</div>
            ) : (
              <div className="divide-y divide-line">
                {playing.map(session => {
                  const item = session.NowPlayingItem!
                  const ps = session.PlayState
                  const progress =
                    item.RunTimeTicks && ps?.PositionTicks
                      ? Math.min(100, (ps.PositionTicks / item.RunTimeTicks) * 100)
                      : null
                  const userName = session.UserName || '未知'
                  return (
                    <div key={session.Id} className="flex items-start gap-3 py-3 first:pt-0 last:pb-0">
                      <div className="flex h-8 w-8 shrink-0 items-center justify-center rounded-full bg-accent-soft text-xs font-bold text-accent">
                        {userName.charAt(0).toUpperCase()}
                      </div>
                      <div className="min-w-0 flex-1">
                        <div className="flex items-center gap-2 text-xs text-ink-muted">
                          <span className="font-medium text-ink">{userName}</span>
                          <span>·</span>
                          <span className="truncate">{session.Client || '-'}</span>
                          <span className={ps?.IsPaused ? 'text-ink-faint' : 'text-success'}>
                            {ps?.IsPaused ? <Pause className="h-3 w-3" /> : <Play className="h-3 w-3" />}
                          </span>
                        </div>
                        <div className="mt-0.5 text-[13px] font-medium text-ink truncate">
                          {item.SeriesName ? `${item.SeriesName} · ` : ''}
                          {item.Name}
                        </div>
                        {progress !== null && (
                          <div className="mt-1.5 flex items-center gap-2">
                            <div className="h-1 flex-1 max-w-[220px] overflow-hidden rounded-full bg-subtle">
                              <div className="h-full rounded-full bg-accent" style={{ width: `${progress}%` }} />
                            </div>
                            <span className="text-[11px] text-ink-faint tabular-nums">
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
          </SectionCard>
        </div>

        <SectionCard
          title="最近活动"
          icon={<Activity className="h-4 w-4" />}
          action={
            <Link to="/activity" className="text-xs font-medium text-accent hover:text-accent-hover">
              全部
            </Link>
          }
          bodyClassName="p-0"
        >
          {activity.length === 0 ? (
            <div className="py-10 text-center text-xs text-ink-faint">暂无记录</div>
          ) : (
            <div className="divide-y divide-line">
              {activity.slice(0, 10).map(entry => {
                const dot =
                  entry.Severity === 'Error' || entry.Severity === 'Fatal'
                    ? 'bg-danger'
                    : entry.Severity === 'Warn'
                      ? 'bg-warning'
                      : 'bg-accent'
                return (
                  <div key={entry.Id} className="flex items-start gap-2.5 px-5 py-3">
                    <span className={cn('mt-1.5 h-1.5 w-1.5 shrink-0 rounded-full', dot)} />
                    <div className="min-w-0 flex-1">
                      <div className="text-[13px] text-ink truncate">{entry.Name}</div>
                      {entry.ShortOverview && (
                        <div className="text-xs text-ink-faint truncate">{entry.ShortOverview}</div>
                      )}
                    </div>
                    <span className="shrink-0 text-[11px] text-ink-faint tabular-nums">
                      {formatRelativeTime(entry.Date)}
                    </span>
                  </div>
                )
              })}
            </div>
          )}
        </SectionCard>
      </div>
    </div>
  )
}
