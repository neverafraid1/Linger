import { useEffect, useState, useCallback } from 'react'
import { MonitorSmartphone, Pause, Play, RefreshCw, Send, SlidersHorizontal, Square, Volume2, VolumeX } from 'lucide-react'
import { api, type Session } from '../api'
import { useFeedback } from '../components/Feedback'
import { Button } from '../components/ui/button'
import { Dialog, DialogContent, DialogFooter, DialogHeader, DialogTitle } from '../components/ui/dialog'
import { Field, Input, Textarea } from '../components/ui/input'
import { AlertBanner, Badge, Card, EmptyState, LoadingState, PageHeader } from '../components/ui/primitives'
import { formatDuration, formatRelativeTime } from '../lib/format'
import { getCachedView, setCachedView } from '../lib/viewCache'
import { cn } from '../lib/utils'

const SESSIONS_CACHE_KEY = 'page:sessions'

function SessionControlModal({
  session,
  onClose,
  onDone,
}: {
  session: Session
  onClose: () => void
  onDone: () => void
}) {
  const { toast } = useFeedback()
  const [header, setHeader] = useState('来自 Linlang')
  const [text, setText] = useState('')
  const [sending, setSending] = useState('')

  async function run(label: string, operation: () => Promise<unknown>) {
    setSending(label)
    try {
      await operation()
      toast.success('指令已发送')
      onDone()
    } catch (error) {
      toast.error(error instanceof Error ? error.message : '发送失败')
    } finally {
      setSending('')
    }
  }

  return (
    <Dialog open onOpenChange={open => { if (!open) onClose() }}>
      <DialogContent className="w-[min(520px,calc(100vw-32px))]">
        <DialogHeader>
          <DialogTitle>{session.DeviceName || session.Client || '会话控制'}</DialogTitle>
        </DialogHeader>

        <div className="space-y-4">
          <div className="rounded-xl border border-line bg-canvas/40 px-3.5 py-2.5 text-xs text-ink-muted space-y-1">
            <div className="font-mono break-all text-ink">{session.Id}</div>
            <div>
              {session.Client || '-'} · {session.DeviceName || '-'} · {session.RemoteEndPoint || '-'}
            </div>
          </div>

          <div className="space-y-2">
            <div className="text-xs font-medium text-ink-muted">播放</div>
            <div className="flex flex-wrap gap-2">
              <Button variant="secondary" size="sm" disabled={!!sending} onClick={() => void run('pause', () => api.sendSessionPlayState(session.Id, 'Pause'))}>
                <Pause className="h-3.5 w-3.5" />
                暂停
              </Button>
              <Button variant="secondary" size="sm" disabled={!!sending} onClick={() => void run('unpause', () => api.sendSessionPlayState(session.Id, 'Unpause'))}>
                <Play className="h-3.5 w-3.5" />
                继续
              </Button>
              <Button variant="danger-subtle" size="sm" disabled={!!sending} onClick={() => void run('stop', () => api.sendSessionPlayState(session.Id, 'Stop'))}>
                <Square className="h-3.5 w-3.5" />
                停止
              </Button>
            </div>
          </div>

          <div className="space-y-2">
            <div className="text-xs font-medium text-ink-muted">音量</div>
            <div className="flex flex-wrap gap-2">
              <Button variant="secondary" size="sm" disabled={!!sending} onClick={() => void run('down', () => api.sendSessionCommand(session.Id, 'VolumeDown'))}>
                音量 -
              </Button>
              <Button variant="secondary" size="sm" disabled={!!sending} onClick={() => void run('up', () => api.sendSessionCommand(session.Id, 'VolumeUp'))}>
                音量 +
              </Button>
              <Button variant="secondary" size="sm" disabled={!!sending} onClick={() => void run('mute', () => api.sendSessionCommand(session.Id, 'Mute'))}>
                <VolumeX className="h-3.5 w-3.5" />
                静音
              </Button>
              <Button variant="secondary" size="sm" disabled={!!sending} onClick={() => void run('unmute', () => api.sendSessionCommand(session.Id, 'Unmute'))}>
                <Volume2 className="h-3.5 w-3.5" />
                取消静音
              </Button>
            </div>
          </div>

          <div className="space-y-3 pt-1 border-t border-line">
            <div className="text-xs font-medium text-ink-muted">发送通知</div>
            <Field label="标题">
              <Input value={header} onChange={e => setHeader(e.target.value)} />
            </Field>
            <Field label="内容">
              <Textarea value={text} onChange={e => setText(e.target.value)} />
            </Field>
            <Button
              variant="primary"
              size="sm"
              disabled={!!sending || !text.trim()}
              onClick={() => void run('message', () => api.sendSessionMessage(session.Id, header, text))}
            >
              <Send className="h-3.5 w-3.5" />
              发送
            </Button>
          </div>
        </div>

        <DialogFooter>
          <Button variant="ghost" onClick={onClose}>关闭</Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}

export default function SessionsPage() {
  const cached = getCachedView<Session[]>(SESSIONS_CACHE_KEY)
  const [sessions, setSessions] = useState<Session[]>(() => cached || [])
  const [loading, setLoading] = useState(!cached)
  const [hasLoaded, setHasLoaded] = useState(Boolean(cached))
  const [error, setError] = useState('')
  const [controlledSession, setControlledSession] = useState<Session | null>(null)

  const loadSessions = useCallback(() => {
    setLoading(true)
    setError('')
    api.getSessions()
      .then(list => {
        setSessions(list)
        setCachedView(SESSIONS_CACHE_KEY, list)
        setHasLoaded(true)
      })
      .catch(e => setError(e instanceof Error ? e.message : '加载失败'))
      .finally(() => setLoading(false))
  }, [])

  useEffect(() => { loadSessions() }, [loadSessions])

  return (
    <div>
      <PageHeader
        title="活跃会话"
        count={sessions.length}
        actions={
          <Button variant="secondary" size="sm" onClick={loadSessions} disabled={loading}>
            <RefreshCw className={cn('h-3.5 w-3.5', loading && 'animate-spin')} />
            刷新
          </Button>
        }
      />

      {error && <AlertBanner tone="error">{error}</AlertBanner>}

      {loading && !hasLoaded ? (
        <LoadingState />
      ) : sessions.length === 0 ? (
        <Card>
          <EmptyState icon={<MonitorSmartphone className="h-5 w-5" />} title="暂无活跃会话" />
        </Card>
      ) : (
        <div className={cn('space-y-2.5 transition-opacity duration-150', loading && 'opacity-60')}>
          {sessions.map(session => {
            const userName = session.UserName || '未知用户'
            const item = session.NowPlayingItem
            const ps = session.PlayState
            const progress =
              item?.RunTimeTicks && ps?.PositionTicks
                ? Math.min(100, (ps.PositionTicks / item.RunTimeTicks) * 100)
                : null
            return (
              <Card key={session.Id} className="p-4">
                <div className="flex items-start gap-3.5">
                  <div className="flex h-9 w-9 shrink-0 items-center justify-center rounded-full bg-accent-soft text-xs font-bold text-accent">
                    {userName.charAt(0).toUpperCase()}
                  </div>
                  <div className="min-w-0 flex-1">
                    <div className="flex flex-wrap items-center gap-x-2 gap-y-0.5 text-xs text-ink-muted">
                      <span className="text-sm font-semibold text-ink">{userName}</span>
                      <span>{session.Client || '未知客户端'}</span>
                      {session.DeviceName && <span>· {session.DeviceName}</span>}
                      {session.ApplicationVersion && <span className="font-mono">v{session.ApplicationVersion}</span>}
                      {session.RemoteEndPoint && <span className="font-mono text-ink-faint">{session.RemoteEndPoint}</span>}
                    </div>

                    {item ? (
                      <div className="mt-2 space-y-1.5">
                        <div className="flex items-center gap-2 text-[13px]">
                          <Badge tone={ps?.IsPaused ? 'neutral' : 'success'}>
                            {ps?.IsPaused ? '已暂停' : '播放中'}
                          </Badge>
                          <span className="font-medium text-ink truncate">
                            {item.SeriesName ? `${item.SeriesName} · ` : ''}
                            {item.Name}
                            {item.ProductionYear ? ` (${item.ProductionYear})` : ''}
                          </span>
                        </div>
                        {progress !== null && (
                          <div className="flex items-center gap-2.5">
                            <div className="h-1 flex-1 max-w-[260px] overflow-hidden rounded-full bg-subtle">
                              <div className="h-full rounded-full bg-accent" style={{ width: `${progress}%` }} />
                            </div>
                            <span className="text-[11px] text-ink-faint tabular-nums">
                              {formatDuration(ps?.PositionTicks)} / {formatDuration(item.RunTimeTicks)}
                            </span>
                          </div>
                        )}
                      </div>
                    ) : (
                      <div className="mt-1 text-xs text-ink-faint">空闲</div>
                    )}
                  </div>

                  <div className="flex items-center gap-2 shrink-0">
                    <span className="text-xs text-ink-faint tabular-nums">
                      {formatRelativeTime(session.LastActivityDate, { includeTimeOnFallback: true })}
                    </span>
                    {session.SupportsRemoteControl !== false && (
                      <Button variant="secondary" size="sm" onClick={() => setControlledSession(session)}>
                        <SlidersHorizontal className="h-3.5 w-3.5" />
                        控制
                      </Button>
                    )}
                  </div>
                </div>
              </Card>
            )
          })}
        </div>
      )}

      {controlledSession && (
        <SessionControlModal
          session={controlledSession}
          onClose={() => setControlledSession(null)}
          onDone={loadSessions}
        />
      )}
    </div>
  )
}
