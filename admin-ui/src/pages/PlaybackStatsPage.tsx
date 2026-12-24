import { useCallback, useEffect, useMemo, useRef, useState } from 'react'
import {
  BarChart3,
  Clock3,
  Film,
  HardDrive,
  History,
  MonitorSmartphone,
  Play,
  RefreshCw,
  Save,
  Search,
  Settings2,
  Trash2,
  Tv,
  Users,
  Zap,
} from 'lucide-react'
import {
  api,
  type PlaybackHistoryEntry,
  type PlaybackMediaRank,
  type PlaybackStatsSettings,
  type PlaybackStatsSummary,
} from '../api'
import { useFeedback } from '../components/Feedback'
import { Button } from '../components/ui/button'
import { NumericInput } from '../components/ui/input'
import {
  AlertBanner,
  Badge,
  Card,
  EmptyState,
  LoadingState,
  PageHeader,
  SectionCard,
} from '../components/ui/primitives'
import { SwitchRow } from '../components/ui/switch'
import { formatBytes, formatDateTime } from '../lib/format'
import { cn } from '../lib/utils'
import {
  expiredCleanupCutoff,
  playbackSettingsDraft,
  playbackSettingsState,
  settingsDiffer,
  type CleanupMode,
  type SettingsDraft,
  type SettingsOperation,
} from './playbackStatsLogic'

type TabId = 'overview' | 'history' | 'settings'
type TrendMetric = 'duration' | 'count'

const RANGE_OPTIONS: { label: string; days: number }[] = [
  { label: '近 7 天', days: 7 },
  { label: '近 30 天', days: 30 },
  { label: '近 90 天', days: 90 },
  { label: '全部', days: 0 },
]

const WEEKDAY_LABELS = ['周日', '周一', '周二', '周三', '周四', '周五', '周六']
const PAGE_SIZE = 25

function formatWatchDuration(secs: number): string {
  const s = Math.max(0, Math.round(secs))
  if (s < 60) return `${s} 秒`
  const mins = Math.floor(s / 60)
  const hours = Math.floor(mins / 60)
  const days = Math.floor(hours / 24)
  if (days > 0) return `${days} 天 ${hours % 24} 小时`
  if (hours > 0) return `${hours} 小时 ${mins % 60} 分钟`
  return `${mins} 分钟`
}

function formatTotalLibraryHours(ticks: number): string {
  if (!ticks || ticks <= 0) return '0 小时'
  const hours = Math.round(ticks / 36_000_000_000)
  if (hours >= 24) {
    const days = Math.floor(hours / 24)
    return `${hours.toLocaleString()} 小时（约 ${days.toLocaleString()} 天）`
  }
  return `${hours.toLocaleString()} 小时`
}

function methodBadgeTone(method: string): 'success' | 'warning' | 'accent' | 'neutral' {
  if (method === 'DirectPlay') return 'success'
  if (method === 'DirectStream') return 'accent'
  if (method.startsWith('Transcode')) return 'warning'
  return 'neutral'
}

function methodLabel(method: string): string {
  if (method === 'DirectPlay') return '直接播放'
  if (method === 'DirectStream') return '直接串流'
  if (method.startsWith('Transcode')) return '转码播放'
  return method || '未知'
}

export default function PlaybackStatsPage() {
  const feedback = useFeedback()
  const tzOffsetMinutes = useMemo(() => -new Date().getTimezoneOffset(), [])

  const [tab, setTab] = useState<TabId>('overview')
  const [days, setDays] = useState<number>(30)
  const [userId, setUserId] = useState<string>('')
  const [itemType, setItemType] = useState<string>('')
  const [trendMetric, setTrendMetric] = useState<TrendMetric>('duration')

  // Overview state
  const [summary, setSummary] = useState<PlaybackStatsSummary | null>(null)
  const [summaryLoading, setSummaryLoading] = useState(true)
  const [summaryError, setSummaryError] = useState('')
  const summarySeqRef = useRef(0)

  // History state
  const [historyItems, setHistoryItems] = useState<PlaybackHistoryEntry[]>([])
  const [historyTotal, setHistoryTotal] = useState(0)
  const [historyPage, setHistoryPage] = useState(0)
  const [historySearch, setHistorySearch] = useState('')
  const [historyClient, setHistoryClient] = useState('')
  const [historyDevice, setHistoryDevice] = useState('')
  const [historyIp, setHistoryIp] = useState('')
  const [debouncedHistoryFilters, setDebouncedHistoryFilters] = useState({
    search: '',
    client: '',
    device: '',
    ip: '',
  })
  const [historyLoading, setHistoryLoading] = useState(false)
  const [historyError, setHistoryError] = useState('')
  const historySeqRef = useRef(0)
  const lastSummaryRefreshTickRef = useRef(0)

  useEffect(() => {
    const next = {
      search: historySearch.trim(),
      client: historyClient.trim(),
      device: historyDevice.trim(),
      ip: historyIp.trim(),
    }
    if (
      next.search === debouncedHistoryFilters.search &&
      next.client === debouncedHistoryFilters.client &&
      next.device === debouncedHistoryFilters.device &&
      next.ip === debouncedHistoryFilters.ip
    ) {
      return
    }
    const timer = window.setTimeout(() => {
      setDebouncedHistoryFilters(next)
      setHistoryPage(0)
    }, 250)
    return () => window.clearTimeout(timer)
  }, [historySearch, historyClient, historyDevice, historyIp, debouncedHistoryFilters])

  // Settings state
  const [persistedSettings, setPersistedSettings] = useState<PlaybackStatsSettings | null>(null)
  const [draftSettings, setDraftSettings] = useState<SettingsDraft | null>(null)
  const [settingsOperation, setSettingsOperation] = useState<SettingsOperation>(null)
  const { hasUnsavedSettings, settingsBusy, settingsLoading, savingSettings, canCleanExpired } =
    playbackSettingsState(persistedSettings, draftSettings, settingsOperation)
  const [settingsError, setSettingsError] = useState('')
  const settingsLoadSeqRef = useRef(0)
  const [refreshTick, setRefreshTick] = useState(0)

  const acceptSettings = useCallback((settings: PlaybackStatsSettings) => {
    setPersistedSettings(settings)
    setDraftSettings(playbackSettingsDraft(settings))
    setSettingsError('')
  }, [])

  const loadSummary = useCallback(async () => {
    const seq = ++summarySeqRef.current
    setSummaryLoading(true)
    setSummaryError('')
    try {
      const data = await api.getPlaybackStatsSummary({
        days,
        userId: userId || undefined,
        itemType: itemType || undefined,
        tzOffsetMinutes,
      })
      if (seq === summarySeqRef.current) {
        setSummary(data)
      }
    } catch (err) {
      if (seq === summarySeqRef.current) {
        setSummaryError(err instanceof Error ? err.message : '加载播放统计失败')
      }
    } finally {
      if (seq === summarySeqRef.current) {
        setSummaryLoading(false)
      }
    }
  }, [days, userId, itemType, tzOffsetMinutes])

  const loadHistory = useCallback(async () => {
    const seq = ++historySeqRef.current
    setHistoryLoading(true)
    setHistoryError('')
    try {
      const data = await api.getPlaybackStatsHistory({
        days,
        userId: userId || undefined,
        itemType: itemType || undefined,
        search: debouncedHistoryFilters.search || undefined,
        client: debouncedHistoryFilters.client || undefined,
        device: debouncedHistoryFilters.device || undefined,
        remoteAddress: debouncedHistoryFilters.ip || undefined,
        tzOffsetMinutes,
        startIndex: historyPage * PAGE_SIZE,
        limit: PAGE_SIZE,
      })
      if (seq === historySeqRef.current) {
        const maxPage = Math.max(0, Math.ceil(data.TotalRecordCount / PAGE_SIZE) - 1)
        if (historyPage > maxPage && data.TotalRecordCount > 0) {
          setHistoryPage(maxPage)
          return
        }
        setHistoryItems(data.Items)
        setHistoryTotal(data.TotalRecordCount)
      }
    } catch (err) {
      if (seq === historySeqRef.current) {
        setHistoryError(err instanceof Error ? err.message : '加载播放明细失败')
      }
    } finally {
      if (seq === historySeqRef.current) {
        setHistoryLoading(false)
      }
    }
  }, [
    days,
    userId,
    itemType,
    debouncedHistoryFilters,
    tzOffsetMinutes,
    historyPage,
  ])

  const loadSettings = useCallback(async () => {
    const seq = ++settingsLoadSeqRef.current
    setSettingsOperation('loading')
    setSettingsError('')
    try {
      const data = await api.getPlaybackStatsSettings()
      if (seq === settingsLoadSeqRef.current) acceptSettings(data)
    } catch (err) {
      if (seq === settingsLoadSeqRef.current) {
        setSettingsError(err instanceof Error ? err.message : '加载统计设置失败')
      }
    } finally {
      if (seq === settingsLoadSeqRef.current) setSettingsOperation(null)
    }
  }, [acceptSettings])

  useEffect(() => {
    const tickChanged = refreshTick !== lastSummaryRefreshTickRef.current
    if (tab === 'overview' || !summary || tickChanged) {
      lastSummaryRefreshTickRef.current = refreshTick
      void loadSummary()
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [tab, loadSummary, refreshTick])

  useEffect(() => {
    if (tab === 'history') {
      void loadHistory()
    }
  }, [tab, loadHistory, refreshTick])

  useEffect(() => {
    if (tab === 'settings' && !persistedSettings) {
      void loadSettings()
    }
  }, [tab, persistedSettings, loadSettings])

  async function handleDeleteHistory(entry: PlaybackHistoryEntry) {
    const ok = await feedback.confirm({
      title: '删除播放记录',
      description: `确定删除「${entry.UserName}」播放「${entry.ItemName}」的这条记录吗？`,
      confirmLabel: '删除',
      danger: true,
    })
    if (!ok) return
    try {
      await api.deletePlaybackStatsHistoryItem(entry.Id)
      feedback.toast.success('记录已删除')
      setRefreshTick(t => t + 1)
    } catch (err) {
      feedback.toast.error(err instanceof Error ? err.message : '删除失败')
    }
  }

  async function handleSaveSettings() {
    if (!persistedSettings || !draftSettings || settingsBusy || !hasUnsavedSettings) return
    setSettingsOperation('saving')
    try {
      const saved = await api.updatePlaybackStatsSettings(draftSettings)
      // The save response omits AvailableUsers.
      acceptSettings({ ...persistedSettings, ...saved })
      feedback.toast.success('统计设置已保存')
      setRefreshTick(t => t + 1)
    } catch (err) {
      feedback.toast.error(err instanceof Error ? err.message : '保存设置失败')
    } finally {
      setSettingsOperation(null)
    }
  }

  async function handleCleanup(mode: CleanupMode) {
    if (!persistedSettings || settingsBusy || (mode === 'expired' && !canCleanExpired)) return
    const label = mode === 'expired' ? '过期播放记录' : '已删除用户的孤立记录'
    const cutoff = expiredCleanupCutoff(persistedSettings, Date.now())
    setSettingsOperation(mode)
    try {
      const ok = await feedback.confirm({
        title: `清理${label}`,
        description: mode === 'expired'
          ? `已保存的保留期限为 ${persistedSettings.RetentionDays} 天。按当前时间，将删除开始时间早于 ${cutoff}（UTC）的播放记录。实际截止时间按服务器执行时刻计算。清理后不可恢复。`
          : `确定立即清理${label}吗？清理后不可恢复。`,
        confirmLabel: '确认清理',
        danger: true,
      })
      if (!ok) return
      if (mode === 'expired') {
        // The cleanup API accepts only a mode. Recheck the policy before deleting.
        const current = await api.getPlaybackStatsSettings()
        const currentCutoff = expiredCleanupCutoff(current, Date.now())
        if (settingsDiffer(persistedSettings, current) || currentCutoff?.slice(0, 10) !== cutoff?.slice(0, 10)) {
          acceptSettings(current)
          feedback.toast.error('统计设置或截止日期已更改，本次未清理。请核对后重试。')
          return
        }
      }
      const res = await api.cleanupPlaybackStats(mode)
      feedback.toast.success(`已清理 ${res.DeletedCount} 条记录`)
      setRefreshTick(t => t + 1)
    } catch (err) {
      feedback.toast.error(err instanceof Error ? err.message : '清理失败')
    } finally {
      setSettingsOperation(null)
    }
  }

  function toggleIgnoredUser(uid: string) {
    setDraftSettings(prev => {
      if (!prev) return prev
      const exists = prev.IgnoredUserIds.includes(uid)
      return {
        ...prev,
        IgnoredUserIds: exists
          ? prev.IgnoredUserIds.filter(id => id !== uid)
          : [...prev.IgnoredUserIds, uid],
      }
    })
  }

  const refreshing = tab === 'overview' ? summaryLoading : tab === 'history' ? historyLoading : settingsLoading

  async function handleRefreshCurrent() {
    if (tab === 'overview') void loadSummary()
    else if (tab === 'history') void loadHistory()
    else if (!settingsBusy) {
      if (hasUnsavedSettings) {
        const discard = await feedback.confirm({
          title: '刷新统计设置',
          description: '刷新将丢弃尚未保存的修改。确定继续吗？',
          confirmLabel: '丢弃并刷新',
          danger: true,
        })
        if (!discard) return
      }
      void loadSettings()
    }
  }

  const directSharePct = useMemo(() => {
    if (!summary || summary.Totals.TotalPlays <= 0) return 0
    const direct = summary.Totals.DirectPlayCount + summary.Totals.DirectStreamCount
    return Math.round((direct / summary.Totals.TotalPlays) * 100)
  }, [summary])

  const maxHeatmapSecs = useMemo(() => {
    if (!summary) return 0
    return Object.values(summary.HourlyHeatmap).reduce((acc, v) => Math.max(acc, v), 0)
  }, [summary])

  const totalHistoryPages = Math.max(1, Math.ceil(historyTotal / PAGE_SIZE))

  return (
    <div className="space-y-5">
      <PageHeader
        title="播放统计"
        actions={
          <div className="flex flex-wrap items-center gap-2">
            <div className="inline-flex rounded-lg border border-line bg-subtle/60 p-0.5">
              {(
                [
                  { id: 'overview', label: '概览看板', icon: BarChart3 },
                  { id: 'history', label: '播放明细', icon: History },
                  { id: 'settings', label: '统计设置', icon: Settings2 },
                ] as const
              ).map(item => {
                const Icon = item.icon
                return (
                  <button
                    key={item.id}
                    type="button"
                    onClick={() => setTab(item.id)}
                    className={cn(
                      'flex items-center gap-1.5 rounded-md px-3 py-1.5 text-xs font-medium transition-colors',
                      tab === item.id
                        ? 'bg-surface text-ink shadow-xs'
                        : 'text-ink-muted hover:text-ink',
                    )}
                  >
                    <Icon className="h-3.5 w-3.5" />
                    {item.label}
                  </button>
                )
              })}
            </div>
            <Button
              variant="secondary"
              size="sm"
              onClick={handleRefreshCurrent}
              disabled={refreshing || (tab === 'settings' && settingsBusy)}
            >
              <RefreshCw
                className={cn(
                  'h-3.5 w-3.5',
                  refreshing && 'animate-spin',
                )}
              />
              刷新
            </Button>
          </div>
        }
      />

      {summary && !summary.Enabled && (
        <AlertBanner tone="info">
          播放统计采集当前已暂停，历史数据仍可正常查看；可在「统计设置」中重新开启采集。
        </AlertBanner>
      )}

      {/* 公共筛选栏（概览与明细共用） */}
      {tab !== 'settings' && (
        <Card className="flex flex-wrap items-center gap-3 p-3.5">
          <div className="inline-flex rounded-lg border border-line bg-subtle/60 p-0.5">
            {RANGE_OPTIONS.map(opt => (
              <button
                key={opt.days}
                type="button"
                onClick={() => {
                  setDays(opt.days)
                  setHistoryPage(0)
                }}
                className={cn(
                  'rounded-md px-2.5 py-1 text-xs font-medium transition-colors',
                  days === opt.days
                    ? 'bg-accent text-white'
                    : 'text-ink-muted hover:text-ink',
                )}
              >
                {opt.label}
              </button>
            ))}
          </div>

          <select
            value={userId}
            onChange={e => {
              setUserId(e.target.value)
              setHistoryPage(0)
            }}
            aria-label="按用户筛选"
            className="h-8 rounded-lg border border-line bg-surface px-2.5 text-xs text-ink focus:border-accent focus:outline-none"
          >
            <option value="">全部用户</option>
            {(summary?.Users ?? []).map(u => (
              <option key={u.Id} value={u.Id}>
                {u.Name}
              </option>
            ))}
          </select>

          <select
            value={itemType}
            onChange={e => {
              setItemType(e.target.value)
              setHistoryPage(0)
            }}
            aria-label="按媒体类型筛选"
            className="h-8 rounded-lg border border-line bg-surface px-2.5 text-xs text-ink focus:border-accent focus:outline-none"
          >
            <option value="">全部类型</option>
            {Array.from(new Set(['Movie', 'Episode', ...(summary?.ItemTypes ?? [])])).map(t => (
              <option key={t} value={t}>
                {t === 'Movie' ? '电影 (Movie)' : t === 'Episode' ? '剧集 (Episode)' : t}
              </option>
            ))}
          </select>

          {tab === 'history' && (
            <>
              <div className="relative min-w-[180px] flex-1">
                <Search className="pointer-events-none absolute left-2.5 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-ink-faint" />
                <input
                  type="text"
                  value={historySearch}
                  onChange={e => setHistorySearch(e.target.value)}
                  placeholder="搜索片名 / 剧名 / 用户名..."
                  className="h-8 w-full rounded-lg border border-line bg-surface pl-8 pr-2.5 text-xs text-ink placeholder:text-ink-faint focus:border-accent focus:outline-none"
                />
              </div>
              <input
                type="text"
                value={historyClient}
                onChange={e => setHistoryClient(e.target.value)}
                placeholder="客户端"
                className="h-8 w-28 rounded-lg border border-line bg-surface px-2.5 text-xs text-ink placeholder:text-ink-faint focus:border-accent focus:outline-none"
              />
              <input
                type="text"
                value={historyDevice}
                onChange={e => setHistoryDevice(e.target.value)}
                placeholder="设备名"
                className="h-8 w-28 rounded-lg border border-line bg-surface px-2.5 text-xs text-ink placeholder:text-ink-faint focus:border-accent focus:outline-none"
              />
              <input
                type="text"
                value={historyIp}
                onChange={e => setHistoryIp(e.target.value)}
                placeholder="IP 地址"
                className="h-8 w-32 rounded-lg border border-line bg-surface px-2.5 text-xs text-ink placeholder:text-ink-faint focus:border-accent focus:outline-none"
              />
            </>
          )}
        </Card>
      )}

      {/* ── Tab 1: 概览看板 ───────────────────────────────────── */}
      {tab === 'overview' && (
        <>
          {summaryError && <AlertBanner tone="error">{summaryError}</AlertBanner>}
          {summaryLoading && !summary ? (
            <LoadingState label="正在加载播放统计..." />
          ) : summary ? (
            <div className="space-y-5">
              {/* KPI 指标卡 */}
              <div className="grid grid-cols-2 gap-3 lg:grid-cols-4">
                <Card className="flex items-center justify-between p-4">
                  <div>
                    <div className="text-xs text-ink-muted">总播放次数</div>
                    <div className="mt-1 text-2xl font-bold tracking-tight text-ink tabular-nums">
                      {summary.Totals.TotalPlays.toLocaleString()}
                    </div>
                  </div>
                  <div className="flex h-9 w-9 items-center justify-center rounded-lg bg-accent-soft text-accent">
                    <Play className="h-4 w-4" />
                  </div>
                </Card>

                <Card className="flex items-center justify-between p-4">
                  <div>
                    <div className="text-xs text-ink-muted">有效观看时长</div>
                    <div className="mt-1 text-2xl font-bold tracking-tight text-ink tabular-nums">
                      {formatWatchDuration(summary.Totals.TotalDurationSecs)}
                    </div>
                  </div>
                  <div className="flex h-9 w-9 items-center justify-center rounded-lg bg-accent-soft text-accent">
                    <Clock3 className="h-4 w-4" />
                  </div>
                </Card>

                <Card className="flex items-center justify-between p-4">
                  <div>
                    <div className="text-xs text-ink-muted">活跃用户数</div>
                    <div className="mt-1 text-2xl font-bold tracking-tight text-ink tabular-nums">
                      {summary.Totals.ActiveUsers.toLocaleString()}
                    </div>
                  </div>
                  <div className="flex h-9 w-9 items-center justify-center rounded-lg bg-accent-soft text-accent">
                    <Users className="h-4 w-4" />
                  </div>
                </Card>

                <Card className="flex items-center justify-between p-4">
                  <div>
                    <div className="text-xs text-ink-muted">直链 / 串流占比</div>
                    <div className="mt-1 flex items-baseline gap-2">
                      <span className="text-2xl font-bold tracking-tight text-ink tabular-nums">
                        {directSharePct}%
                      </span>
                      <span className="text-xs text-ink-faint">
                        转码 {summary.Totals.TranscodeCount} 次
                      </span>
                    </div>
                  </div>
                  <div className="flex h-9 w-9 items-center justify-center rounded-lg bg-accent-soft text-accent">
                    <Zap className="h-4 w-4" />
                  </div>
                </Card>
              </div>

              {/* 每日播放趋势图 */}
              <SectionCard
                title="每日播放趋势"
                icon={<BarChart3 className="h-4 w-4" />}
                action={
                  <div className="inline-flex rounded-lg border border-line bg-subtle/60 p-0.5 text-xs">
                    <button
                      type="button"
                      onClick={() => setTrendMetric('duration')}
                      className={cn(
                        'rounded-md px-2.5 py-1 font-medium transition-colors',
                        trendMetric === 'duration'
                          ? 'bg-surface text-ink'
                          : 'text-ink-muted hover:text-ink',
                      )}
                    >
                      观看时长
                    </button>
                    <button
                      type="button"
                      onClick={() => setTrendMetric('count')}
                      className={cn(
                        'rounded-md px-2.5 py-1 font-medium transition-colors',
                        trendMetric === 'count'
                          ? 'bg-surface text-ink'
                          : 'text-ink-muted hover:text-ink',
                      )}
                    >
                      播放次数
                    </button>
                  </div>
                }
              >
                <DailyTrendChart points={summary.DailyTrend} metric={trendMetric} />
              </SectionCard>

              {/* 7x24 活跃热力图 */}
              <SectionCard
                title="活跃时段热力图（星期 × 24 小时）"
                icon={<Clock3 className="h-4 w-4" />}
              >
                <HourlyHeatmapGrid
                  heatmap={summary.HourlyHeatmap}
                  maxSecs={maxHeatmapSecs}
                />
              </SectionCard>

              {/* 热门电影 & 热门剧集 */}
              <div className="grid grid-cols-1 gap-5 lg:grid-cols-2">
                <SectionCard title="热门电影 Top 10" icon={<Film className="h-4 w-4" />}>
                  <MediaRankingList items={summary.TopMovies} emptyText="该时间范围内暂无电影播放记录" />
                </SectionCard>
                <SectionCard title="热门剧集 Top 10" icon={<Tv className="h-4 w-4" />}>
                  <MediaRankingList items={summary.TopShows} emptyText="该时间范围内暂无剧集播放记录" />
                </SectionCard>
              </div>

              {/* 用户排行 & 多维分布 */}
              <div className="grid grid-cols-1 gap-5 lg:grid-cols-2">
                <SectionCard title="用户观影排行" icon={<Users className="h-4 w-4" />}>
                  {summary.TopUsers.length === 0 ? (
                    <EmptyState icon={<Users className="h-7 w-7" />} title="暂无用户观影数据" />
                  ) : (
                    <div className="space-y-3">
                      {summary.TopUsers.map((u, idx) => {
                        const maxVal = summary.TopUsers[0]?.DurationSecs || 1
                        const pct = Math.max(4, Math.round((u.DurationSecs / maxVal) * 100))
                        return (
                          <div key={u.UserId} className="space-y-1">
                            <div className="flex items-center justify-between gap-2 text-xs">
                              <div className="flex min-w-0 items-center gap-2">
                                <span className="w-5 shrink-0 font-mono text-ink-faint">
                                  #{idx + 1}
                                </span>
                                <span className="truncate font-medium text-ink">{u.UserName}</span>
                              </div>
                              <div className="shrink-0 text-ink-muted tabular-nums">
                                {u.PlayCount} 次 · {formatWatchDuration(u.DurationSecs)}
                              </div>
                            </div>
                            <div className="h-1.5 overflow-hidden rounded-full bg-subtle">
                              <div
                                className="h-full rounded-full bg-accent/80"
                                style={{ width: `${pct}%` }}
                              />
                            </div>
                          </div>
                        )
                      })}
                    </div>
                  )}
                </SectionCard>

                <SectionCard title="客户端与播放方式分布" icon={<MonitorSmartphone className="h-4 w-4" />}>
                  <div className="grid grid-cols-1 gap-5 sm:grid-cols-2">
                    <div>
                      <div className="mb-2 text-xs font-semibold text-ink-muted">播放方式</div>
                      <BreakdownList
                        items={summary.ByMethod.map(i => ({ ...i, Label: methodLabel(i.Label) }))}
                        totalOverride={summary.Totals.TotalPlays}
                        emptyText="暂无数据"
                      />
                    </div>
                    <div>
                      <div className="mb-2 text-xs font-semibold text-ink-muted">常用客户端</div>
                      <BreakdownList
                        items={summary.ByClient.slice(0, 6)}
                        totalOverride={summary.Totals.TotalPlays}
                        emptyText="暂无数据"
                      />
                    </div>
                  </div>
                  {summary.ByDevice.length > 0 && (
                    <div className="mt-5 border-t border-line pt-4">
                      <div className="mb-2 text-xs font-semibold text-ink-muted">常用设备</div>
                      <BreakdownList
                        items={summary.ByDevice.slice(0, 6)}
                        totalOverride={summary.Totals.TotalPlays}
                        emptyText="暂无数据"
                      />
                    </div>
                  )}
                </SectionCard>
              </div>

              {/* 媒体库资产分布（全服全局统计） */}
              <SectionCard
                title="媒体库资产概览"
                icon={<HardDrive className="h-4 w-4" />}
                action={<Badge tone="neutral">全服资产统计（不随上方时间/用户筛选变化）</Badge>}
              >
                <div className="grid grid-cols-2 gap-3 sm:grid-cols-5">
                  <div className="rounded-xl border border-line bg-subtle/40 px-3.5 py-2.5">
                    <div className="text-[11px] text-ink-faint">电影</div>
                    <div className="mt-0.5 text-lg font-bold text-ink tabular-nums">
                      {summary.LibraryAssets.MovieCount.toLocaleString()}
                    </div>
                  </div>
                  <div className="rounded-xl border border-line bg-subtle/40 px-3.5 py-2.5">
                    <div className="text-[11px] text-ink-faint">剧集</div>
                    <div className="mt-0.5 text-lg font-bold text-ink tabular-nums">
                      {summary.LibraryAssets.SeriesCount.toLocaleString()}
                    </div>
                  </div>
                  <div className="rounded-xl border border-line bg-subtle/40 px-3.5 py-2.5">
                    <div className="text-[11px] text-ink-faint">单集</div>
                    <div className="mt-0.5 text-lg font-bold text-ink tabular-nums">
                      {summary.LibraryAssets.EpisodeCount.toLocaleString()}
                    </div>
                  </div>
                  <div className="rounded-xl border border-line bg-subtle/40 px-3.5 py-2.5">
                    <div className="text-[11px] text-ink-faint">片库总时长</div>
                    <div className="mt-0.5 text-sm font-semibold text-ink">
                      {formatTotalLibraryHours(summary.LibraryAssets.TotalRuntimeTicks)}
                    </div>
                  </div>
                  <div className="rounded-xl border border-line bg-subtle/40 px-3.5 py-2.5">
                    <div className="text-[11px] text-ink-faint">本地文件占用</div>
                    <div className="mt-0.5 text-sm font-semibold text-ink tabular-nums">
                      {formatBytes(summary.LibraryAssets.LocalStorageBytes)}
                    </div>
                  </div>
                </div>

                <div className="mt-4 grid grid-cols-1 gap-5 md:grid-cols-2">
                  <div>
                    <div className="mb-2 text-xs font-semibold text-ink-muted">分辨率分布（按主版本）</div>
                    <BreakdownList
                      items={summary.LibraryAssets.ByResolution}
                      emptyText="暂无媒体资产数据"
                      formatCount={count => count.toLocaleString()}
                    />
                  </div>
                  <div>
                    <div className="mb-2 text-xs font-semibold text-ink-muted">视频编码分布（按主版本）</div>
                    <BreakdownList
                      items={summary.LibraryAssets.ByVideoCodec}
                      emptyText="暂无媒体资产数据"
                      formatCount={count => count.toLocaleString()}
                    />
                  </div>
                </div>
              </SectionCard>
            </div>
          ) : null}
        </>
      )}

      {/* ── Tab 2: 播放明细 ───────────────────────────────────── */}
      {tab === 'history' && (
        <SectionCard
          title="播放记录明细"
          icon={<History className="h-4 w-4" />}
          action={
            <span className="text-xs text-ink-faint tabular-nums">
              共 {historyTotal.toLocaleString()} 条记录
            </span>
          }
        >
          {historyError && <AlertBanner tone="error">{historyError}</AlertBanner>}
          {historyLoading && historyItems.length === 0 ? (
            <LoadingState label="正在加载播放明细..." />
          ) : historyItems.length === 0 ? (
            <EmptyState
              icon={<History className="h-7 w-7" />}
              title="没有符合条件的播放记录"
            />
          ) : (
            <div className="space-y-4">
              <div className="overflow-x-auto">
                <table className="w-full min-w-[780px] text-left text-xs">
                  <thead>
                    <tr className="border-b border-line text-[11px] uppercase tracking-wider text-ink-faint">
                      <th className="py-2 pr-3 font-semibold">时间</th>
                      <th className="py-2 pr-3 font-semibold">用户</th>
                      <th className="py-2 pr-3 font-semibold">媒体内容</th>
                      <th className="py-2 pr-3 font-semibold">播放方式</th>
                      <th className="py-2 pr-3 font-semibold">客户端 / 设备</th>
                      <th className="py-2 pr-3 font-semibold">IP</th>
                      <th className="py-2 pr-3 text-right font-semibold">有效时长</th>
                      <th className="py-2 text-right font-semibold">操作</th>
                    </tr>
                  </thead>
                  <tbody className="divide-y divide-line/60">
                    {historyItems.map(item => (
                      <tr key={item.Id} className="hover:bg-subtle/40">
                        <td className="whitespace-nowrap py-2.5 pr-3 text-ink-muted tabular-nums">
                          {formatDateTime(item.StartedAt)}
                        </td>
                        <td className="whitespace-nowrap py-2.5 pr-3 font-medium text-ink">
                          {item.UserName}
                        </td>
                        <td className="max-w-[260px] py-2.5 pr-3">
                          <div className="truncate font-medium text-ink" title={item.ItemName}>
                            {item.ItemName}
                          </div>
                          <div className="text-[11px] text-ink-faint">{item.ItemType}</div>
                        </td>
                        <td className="whitespace-nowrap py-2.5 pr-3">
                          <Badge tone={methodBadgeTone(item.PlaybackMethod)}>
                            {methodLabel(item.PlaybackMethod)}
                          </Badge>
                        </td>
                        <td className="max-w-[180px] py-2.5 pr-3">
                          <div className="truncate text-ink">{item.ClientName || '-'}</div>
                          <div className="truncate text-[11px] text-ink-faint">
                            {item.DeviceName || '-'}
                          </div>
                        </td>
                        <td className="whitespace-nowrap py-2.5 pr-3 font-mono text-[11px] text-ink-muted">
                          {item.RemoteAddress || '-'}
                        </td>
                        <td className="whitespace-nowrap py-2.5 pr-3 text-right font-medium text-ink tabular-nums">
                          {formatWatchDuration(item.NetDurationSecs)}
                        </td>
                        <td className="whitespace-nowrap py-2.5 text-right">
                          <Button
                            variant="ghost"
                            size="icon-sm"
                            title="删除该条记录"
                            onClick={() => void handleDeleteHistory(item)}
                          >
                            <Trash2 className="h-3.5 w-3.5 text-ink-faint hover:text-rose-500" />
                          </Button>
                        </td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>

              <div className="flex items-center justify-between border-t border-line pt-3 text-xs text-ink-muted">
                <span>
                  第 {historyPage + 1} / {totalHistoryPages} 页
                </span>
                <div className="flex items-center gap-2">
                  <Button
                    variant="secondary"
                    size="sm"
                    disabled={historyPage <= 0 || historyLoading}
                    onClick={() => setHistoryPage(p => Math.max(0, p - 1))}
                  >
                    上一页
                  </Button>
                  <Button
                    variant="secondary"
                    size="sm"
                    disabled={historyPage + 1 >= totalHistoryPages || historyLoading}
                    onClick={() => setHistoryPage(p => p + 1)}
                  >
                    下一页
                  </Button>
                </div>
              </div>
            </div>
          )}
        </SectionCard>
      )}

      {/* ── Tab 3: 统计设置 ───────────────────────────────────── */}
      {tab === 'settings' && (
        <>
          {settingsError && <AlertBanner tone="error">{settingsError}</AlertBanner>}
          {settingsLoading && !persistedSettings ? (
            <LoadingState label="正在加载统计设置..." />
          ) : persistedSettings && draftSettings ? (
            <div className="space-y-5">
              <SectionCard
                title="采集与过滤规则"
                icon={<Settings2 className="h-4 w-4" />}
                action={
                  <Button
                    variant="primary"
                    size="sm"
                    onClick={() => void handleSaveSettings()}
                    disabled={settingsBusy || !hasUnsavedSettings}
                  >
                    <Save className="h-3.5 w-3.5" />
                    {savingSettings ? '保存中...' : '保存设置'}
                  </Button>
                }
              >
                <div className="space-y-4">
                  <SwitchRow
                    label="启用播放统计采集"
                    hint="关闭后将立即结算当前活跃播放并停止记录新的播放流水（历史记录保留）"
                    checked={draftSettings.Enabled}
                    disabled={settingsBusy}
                    onCheckedChange={checked =>
                      setDraftSettings(prev => (prev ? { ...prev, Enabled: checked } : prev))
                    }
                  />

                  <div className="grid gap-4 border-t border-line pt-4 sm:grid-cols-2">
                    <div>
                      <label className="block text-xs font-medium text-ink">
                        历史记录保留天数（0 表示永久保留）
                      </label>
                      <NumericInput
                        min={0}
                        max={3650}
                        fallback={0}
                        disabled={settingsBusy}
                        value={draftSettings.RetentionDays}
                        onValueChange={value =>
                          setDraftSettings(prev => (prev ? { ...prev, RetentionDays: value } : prev))
                        }
                        className="mt-1.5"
                      />
                      <p className="mt-1 text-[11px] text-ink-faint">
                        配合计划任务「清理过期播放统计记录」每日自动清理超出天数的旧记录。
                      </p>
                    </div>

                    <div>
                      <label className="block text-xs font-medium text-ink">
                        最短有效观看时长（秒）
                      </label>
                      <NumericInput
                        min={0}
                        max={3600}
                        fallback={0}
                        disabled={settingsBusy || !draftSettings.IgnoreShortPlays}
                        value={draftSettings.MinDurationSecs}
                        onValueChange={value =>
                          setDraftSettings(prev => (prev ? { ...prev, MinDurationSecs: value } : prev))
                        }
                        className="mt-1.5"
                      />
                      <p className="mt-1 text-[11px] text-ink-faint">
                        开启短播放过滤后，停止结算时有效观看不足该秒数的误点记录会自动丢弃。
                      </p>
                    </div>
                  </div>

                  <div className="border-t border-line pt-4">
                    <SwitchRow
                      label="忽略短时间误点播放"
                      hint="过滤掉低于最短有效观看时长的播放记录，避免误点击影响排行榜与趋势"
                      checked={draftSettings.IgnoreShortPlays}
                      disabled={settingsBusy}
                      onCheckedChange={checked =>
                        setDraftSettings(prev => (prev ? { ...prev, IgnoreShortPlays: checked } : prev))
                      }
                    />
                  </div>
                </div>
              </SectionCard>

              <SectionCard
                title="排除统计的用户"
                icon={<Users className="h-4 w-4" />}
              >
                <p className="mb-3 text-xs text-ink-muted">
                  勾选的用户将不计入排行榜、每日趋势与活跃热力图（对应 Emby PlaybackReporting 的排除列表，保存设置后生效）。
                </p>
                {(persistedSettings.AvailableUsers ?? []).length === 0 ? (
                  <EmptyState icon={<Users className="h-6 w-6" />} title="暂无可选用户" />
                ) : (
                  <div className="flex flex-wrap gap-2">
                    {(persistedSettings.AvailableUsers ?? []).map(u => {
                      const excluded = draftSettings.IgnoredUserIds.includes(u.Id)
                      return (
                        <button
                          key={u.Id}
                          type="button"
                          disabled={settingsBusy}
                          onClick={() => toggleIgnoredUser(u.Id)}
                          className={cn(
                            'rounded-lg border px-3 py-1.5 text-xs font-medium transition-colors disabled:cursor-not-allowed disabled:opacity-50',
                            excluded
                              ? 'border-accent bg-accent-soft text-accent'
                              : 'border-line bg-surface text-ink-muted hover:text-ink',
                          )}
                        >
                          {excluded ? '已排除 · ' : ''}
                          {u.Name}
                        </button>
                      )
                    })}
                  </div>
                )}
              </SectionCard>

              <SectionCard title="数据维护" icon={<Trash2 className="h-4 w-4" />}>
                <div className="flex flex-wrap items-center gap-3">
                  <Button
                    variant="secondary"
                    size="sm"
                    disabled={!canCleanExpired}
                    onClick={() => void handleCleanup('expired')}
                  >
                    <Trash2 className="h-3.5 w-3.5" />
                    {settingsOperation === 'expired' ? '清理中...' : '立即清理过期记录'}
                  </Button>
                  <Button
                    variant="secondary"
                    size="sm"
                    disabled={settingsBusy}
                    onClick={() => void handleCleanup('unknown_users')}
                  >
                    <Trash2 className="h-3.5 w-3.5" />
                    {settingsOperation === 'unknown_users' ? '清理中...' : '清理已删除用户记录'}
                  </Button>
                </div>
                {hasUnsavedSettings ? (
                  <p className="mt-2 text-xs text-ink-muted" role="status">
                    统计设置有未保存的修改。请先保存保留天数及其他设置，再清理过期记录。
                  </p>
                ) : persistedSettings.RetentionDays === 0 ? (
                  <p className="mt-2 text-xs text-ink-muted">当前设置为永久保留，没有过期记录可清理。</p>
                ) : null}
              </SectionCard>
            </div>
          ) : null}
        </>
      )}
    </div>
  )
}

function DailyTrendChart({
  points,
  metric,
}: {
  points: { Date: string; PlayCount: number; DurationSecs: number }[]
  metric: TrendMetric
}) {
  if (points.length === 0) {
    return <EmptyState icon={<BarChart3 className="h-7 w-7" />} title="该时间范围内暂无播放记录" />
  }
  const values = points.map(p => (metric === 'duration' ? p.DurationSecs : p.PlayCount))
  const maxVal = Math.max(1, ...values)
  const labelStep = Math.max(1, Math.ceil(points.length / 8))

  return (
    <div className="space-y-2">
      <div className="flex h-44 items-end gap-[3px] pt-2">
        {points.map((p, idx) => {
          const val = values[idx]
          const heightPct = val > 0 ? Math.max(4, Math.round((val / maxVal) * 100)) : 2
          const tooltip = `${p.Date}\n观看时长：${formatWatchDuration(p.DurationSecs)}\n播放次数：${p.PlayCount} 次`
          return (
            <div
              key={p.Date}
              title={tooltip}
              className="group relative flex h-full flex-1 flex-col justify-end"
            >
              <div
                className={cn(
                  'w-full rounded-t-sm transition-colors',
                  val > 0
                    ? 'bg-accent/75 group-hover:bg-accent'
                    : 'bg-subtle group-hover:bg-line',
                )}
                style={{ height: `${heightPct}%` }}
              />
            </div>
          )
        })}
      </div>
      <div className="flex items-center justify-between text-[10px] font-mono text-ink-faint">
        {points.map((p, idx) =>
          idx % labelStep === 0 || idx === points.length - 1 ? (
            <span key={p.Date}>{p.Date.slice(5)}</span>
          ) : null,
        )}
      </div>
    </div>
  )
}

function HourlyHeatmapGrid({
  heatmap,
  maxSecs,
}: {
  heatmap: Record<string, number>
  maxSecs: number
}) {
  const hours = Array.from({ length: 24 }, (_, i) => i)

  function cellStyle(secs: number): string {
    if (secs <= 0 || maxSecs <= 0) return 'bg-subtle/70'
    const ratio = secs / maxSecs
    if (ratio >= 0.75) return 'bg-accent'
    if (ratio >= 0.5) return 'bg-accent/75'
    if (ratio >= 0.25) return 'bg-accent/45'
    return 'bg-accent/20'
  }

  return (
    <div className="overflow-x-auto">
      <div className="min-w-[600px] space-y-1.5">
        <div className="grid grid-cols-[44px_repeat(24,minmax(0,1fr))] gap-1 text-[10px] font-mono text-ink-faint">
          <div />
          {hours.map(h => (
            <div key={h} className="text-center">
              {h % 3 === 0 ? String(h).padStart(2, '0') : ''}
            </div>
          ))}
        </div>
        {WEEKDAY_LABELS.map((dayLabel, dayIdx) => (
          <div
            key={dayLabel}
            className="grid grid-cols-[44px_repeat(24,minmax(0,1fr))] items-center gap-1"
          >
            <div className="text-[11px] text-ink-muted">{dayLabel}</div>
            {hours.map(hour => {
              const key = `${dayIdx}-${String(hour).padStart(2, '0')}`
              const secs = heatmap[key] ?? 0
              return (
                <div
                  key={key}
                  title={`${dayLabel} ${String(hour).padStart(2, '0')}:00 — ${formatWatchDuration(secs)}`}
                  className={cn(
                    'h-5 rounded-[4px] transition-opacity hover:opacity-80',
                    cellStyle(secs),
                  )}
                />
              )
            })}
          </div>
        ))}
      </div>
    </div>
  )
}

function MediaRankingList({
  items,
  emptyText,
}: {
  items: PlaybackMediaRank[]
  emptyText: string
}) {
  if (items.length === 0) {
    return <EmptyState icon={<Film className="h-7 w-7" />} title={emptyText} />
  }
  const maxSecs = Math.max(1, ...items.map(i => i.DurationSecs))
  return (
    <div className="space-y-3">
      {items.map((item, idx) => {
        const pct = Math.max(4, Math.round((item.DurationSecs / maxSecs) * 100))
        return (
          <div key={`${item.Label}-${idx}`} className="space-y-1">
            <div className="flex items-center justify-between gap-2 text-xs">
              <div className="flex min-w-0 items-center gap-2">
                <span className="w-5 shrink-0 font-mono text-ink-faint">#{idx + 1}</span>
                <span className="truncate font-medium text-ink" title={item.Label}>
                  {item.Label}
                </span>
              </div>
              <div className="shrink-0 text-ink-muted tabular-nums">
                {item.Count} 次 · {formatWatchDuration(item.DurationSecs)}
              </div>
            </div>
            <div className="h-1.5 overflow-hidden rounded-full bg-subtle">
              <div className="h-full rounded-full bg-accent/80" style={{ width: `${pct}%` }} />
            </div>
          </div>
        )
      })}
    </div>
  )
}

function formatSharePct(count: number, total: number): string {
  if (count <= 0 || total <= 0) return '0%'
  const raw = (count / total) * 100
  if (raw < 1) return '<1%'
  return `${Math.round(raw)}%`
}

function BreakdownList({
  items,
  totalOverride,
  emptyText,
  formatCount = count => `${count} 次`,
}: {
  items: ReadonlyArray<{ Label: string; Count: number }>
  totalOverride?: number
  emptyText: string
  formatCount?: (count: number) => string
}) {
  if (items.length === 0) {
    return <div className="py-3 text-xs text-ink-faint">{emptyText}</div>
  }
  const sumCount = items.reduce((sum, item) => sum + item.Count, 0)
  const totalCount = Math.max(1, totalOverride && totalOverride > 0 ? totalOverride : sumCount)
  return (
    <div className="space-y-2.5">
      {items.map(item => {
        const rawPct = Math.min(100, (item.Count / totalCount) * 100)
        const barWidth = item.Count > 0 ? Math.max(3, rawPct) : 0
        return (
          <div key={item.Label} className="space-y-1">
            <div className="flex items-center justify-between gap-2 text-xs">
              <span className="truncate font-medium text-ink" title={item.Label}>
                {item.Label}
              </span>
              <span className="shrink-0 text-ink-muted tabular-nums">
                {formatCount(item.Count)} ({formatSharePct(item.Count, totalCount)})
              </span>
            </div>
            <div className="h-1.5 overflow-hidden rounded-full bg-subtle">
              <div className="h-full rounded-full bg-accent/70" style={{ width: `${barWidth}%` }} />
            </div>
          </div>
        )
      })}
    </div>
  )
}
