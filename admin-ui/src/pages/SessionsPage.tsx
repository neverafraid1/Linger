import { useEffect, useState, useCallback } from 'react'
import { api, Session } from '../api'

function avatarColor(name: string): string {
  const colors = [
    '#e53935', '#d81b60', '#8e24aa', '#5e35b1',
    '#1e88e5', '#00897b', '#43a047', '#fb8c00',
    '#f4511e', '#6d4c41', '#546e7a', '#00acc1',
  ]
  let hash = 0
  for (let i = 0; i < name.length; i++) hash = name.charCodeAt(i) + ((hash << 5) - hash)
  return colors[Math.abs(hash) % colors.length]
}

function UserAvatar({ name, size = 36 }: { name: string; size?: number }) {
  const bg = avatarColor(name)
  return (
    <div style={{
      width: size, height: size, borderRadius: '50%',
      background: bg, color: '#fff',
      display: 'flex', alignItems: 'center', justifyContent: 'center',
      fontWeight: 700, fontSize: size * 0.42, flexShrink: 0,
      userSelect: 'none',
    }}>
      {name.charAt(0).toUpperCase()}
    </div>
  )
}

function formatRelativeTime(dateStr: string): string {
  const diff = Date.now() - new Date(dateStr).getTime()
  const secs = Math.floor(diff / 1000)
  if (secs < 60) return `${secs} 秒前`
  const mins = Math.floor(secs / 60)
  if (mins < 60) return `${mins} 分钟前`
  const hours = Math.floor(mins / 60)
  if (hours < 24) return `${hours} 小时前`
  return new Date(dateStr).toLocaleString('zh-CN', { month: '2-digit', day: '2-digit', hour: '2-digit', minute: '2-digit' })
}

function formatDuration(ticks?: number): string {
  if (!ticks) return ''
  const totalSecs = Math.floor(ticks / 10000000)
  const h = Math.floor(totalSecs / 3600)
  const m = Math.floor((totalSecs % 3600) / 60)
  const s = totalSecs % 60
  if (h > 0) return `${h}:${String(m).padStart(2, '0')}:${String(s).padStart(2, '0')}`
  return `${m}:${String(s).padStart(2, '0')}`
}

function SessionCard({ session, onControl }: { session: Session; onControl: (session: Session) => void }) {
  const userName = session.UserName || '未知用户'
  const isPlaying = !!session.NowPlayingItem
  const playState = session.PlayState
  const item = session.NowPlayingItem
  const progress = item?.RunTimeTicks && playState?.PositionTicks
    ? (playState.PositionTicks / item.RunTimeTicks) * 100
    : null

  return (
    <div className="card" style={{ padding: '14px 18px' }}>
      <div style={{ display: 'flex', alignItems: 'flex-start', gap: 12 }}>
        <UserAvatar name={userName} size={36} />
        <div style={{ flex: 1, minWidth: 0 }}>
          <div style={{ display: 'flex', alignItems: 'center', gap: 8, flexWrap: 'wrap', marginBottom: 3 }}>
            <span style={{ fontWeight: 600, fontSize: 14 }}>{userName}</span>
            <span className="text-muted" style={{ fontSize: 12 }}>·</span>
            <span className="text-muted" style={{ fontSize: 12 }}>{session.Client || '未知客户端'}</span>
            {session.DeviceName && <>
              <span className="text-muted" style={{ fontSize: 12 }}>·</span>
              <span className="text-muted" style={{ fontSize: 12 }}>{session.DeviceName}</span>
            </>}
            {session.ApplicationVersion && <>
              <span className="text-muted" style={{ fontSize: 12 }}>·</span>
              <span className="text-muted" style={{ fontSize: 11 }}>v{session.ApplicationVersion}</span>
            </>}
            {session.RemoteEndPoint && <>
              <span className="text-muted" style={{ fontSize: 12 }}>·</span>
              <span className="text-muted" style={{ fontFamily: 'monospace', fontSize: 11 }}>{session.RemoteEndPoint}</span>
            </>}
          </div>

          {isPlaying && item ? (
            <div style={{ marginTop: 6 }}>
              <div style={{ display: 'flex', alignItems: 'center', gap: 8, marginBottom: 5 }}>
                <span style={{
                  color: playState?.IsPaused ? 'var(--text2)' : 'var(--accent)',
                  fontSize: 12, fontWeight: 500,
                }}>
                  {playState?.IsPaused ? '⏸ 已暂停' : '▶ 正在播放'}
                </span>
                <span style={{ fontSize: 13 }}>
                  {item.SeriesName ? `${item.SeriesName} · ` : ''}
                  <strong>{item.Name}</strong>
                  {item.ProductionYear ? ` (${item.ProductionYear})` : ''}
                </span>
              </div>
              {progress !== null && (
                <div style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
                  <div style={{ flex: 1, height: 3, background: 'var(--bg3)', borderRadius: 2, overflow: 'hidden', maxWidth: 280 }}>
                    <div style={{
                      height: '100%',
                      background: playState?.IsPaused ? 'var(--text2)' : 'var(--accent)',
                      width: `${Math.min(progress, 100)}%`,
                      transition: 'width 1s linear',
                    }} />
                  </div>
                  <span className="text-muted" style={{ fontSize: 11, whiteSpace: 'nowrap' }}>
                    {formatDuration(playState?.PositionTicks)} / {formatDuration(item.RunTimeTicks)}
                  </span>
                </div>
              )}
            </div>
          ) : (
            <div className="text-muted" style={{ fontSize: 12, marginTop: 3 }}>空闲</div>
          )}
        </div>
        <div style={{ display: 'flex', alignItems: 'center', gap: 8, flexShrink: 0 }}>
          <div className="text-muted" style={{ fontSize: 12, whiteSpace: 'nowrap' }}>{formatRelativeTime(session.LastActivityDate)}</div>
          {session.SupportsRemoteControl !== false && <button className="btn-ghost" style={{ padding: '4px 8px', fontSize: 12 }} onClick={() => onControl(session)}>控制</button>}
        </div>
      </div>
    </div>
  )
}

function SessionControlModal({ session, onClose, onDone }: { session: Session; onClose: () => void; onDone: () => void }) {
  const [header, setHeader] = useState('来自 Linger 的消息')
  const [text, setText] = useState('')
  const [sending, setSending] = useState('')
  const [message, setMessage] = useState('')

  async function run(label: string, operation: () => Promise<unknown>) {
    setSending(label); setMessage('')
    try { await operation(); setMessage('命令已发送'); onDone() }
    catch (error) { setMessage(error instanceof Error ? error.message : '命令发送失败') }
    finally { setSending('') }
  }

  return (
    <div className="modal-overlay" onClick={onClose}>
      <div className="modal" style={{ width: 580, maxWidth: '94vw' }} onClick={event => event.stopPropagation()}>
        <h3>控制 {session.DeviceName || session.Client || '会话'}</h3>
        <div className="card" style={{ padding: 12, marginBottom: 16 }}>
          <div className="text-muted text-sm">会话 ID</div><div className="font-mono text-sm" style={{ overflowWrap: 'anywhere' }}>{session.Id}</div>
          <div className="text-muted text-sm" style={{ marginTop: 8 }}>客户端: {session.Client || '-'} · 设备: {session.DeviceName || '-'} · IP: {session.RemoteEndPoint || '-'}</div>
        </div>
        {message && <div className="alert alert-info">{message}</div>}
        <fieldset><legend>播放状态</legend><div className="flex gap-2" style={{ flexWrap: 'wrap' }}>
          <button className="btn-ghost" disabled={!!sending} onClick={() => void run('pause', () => api.sendSessionPlayState(session.Id, 'Pause'))}>暂停</button>
          <button className="btn-ghost" disabled={!!sending} onClick={() => void run('unpause', () => api.sendSessionPlayState(session.Id, 'Unpause'))}>继续</button>
          <button className="btn-danger" disabled={!!sending} onClick={() => void run('stop', () => api.sendSessionPlayState(session.Id, 'Stop'))}>停止</button>
        </div></fieldset>
        <fieldset><legend>音量</legend><div className="flex gap-2" style={{ flexWrap: 'wrap' }}>
          <button className="btn-ghost" disabled={!!sending} onClick={() => void run('down', () => api.sendSessionCommand(session.Id, 'VolumeDown'))}>音量 -</button>
          <button className="btn-ghost" disabled={!!sending} onClick={() => void run('up', () => api.sendSessionCommand(session.Id, 'VolumeUp'))}>音量 +</button>
          <button className="btn-ghost" disabled={!!sending} onClick={() => void run('mute', () => api.sendSessionCommand(session.Id, 'Mute'))}>静音</button>
          <button className="btn-ghost" disabled={!!sending} onClick={() => void run('unmute', () => api.sendSessionCommand(session.Id, 'Unmute'))}>取消静音</button>
        </div></fieldset>
        <fieldset><legend>发送消息</legend><div className="form-group"><label>标题</label><input value={header} onChange={event => setHeader(event.target.value)} /></div><div className="form-group" style={{ marginBottom: 0 }}><label>内容</label><textarea value={text} onChange={event => setText(event.target.value)} /></div><div style={{ marginTop: 12 }}><button className="btn-primary" disabled={!!sending || !text.trim()} onClick={() => void run('message', () => api.sendSessionMessage(session.Id, header, text))}>{sending === 'message' ? '发送中...' : '发送'}</button></div></fieldset>
        <div className="modal-actions"><button className="btn-ghost" onClick={onClose}>关闭</button></div>
      </div>
    </div>
  )
}

export default function SessionsPage() {
  const [sessions, setSessions] = useState<Session[]>([])
  const [loading, setLoading] = useState(true)
  const [error, setError] = useState('')
  const [controlledSession, setControlledSession] = useState<Session | null>(null)

  const loadSessions = useCallback(() => {
    setLoading(true)
    setError('')
    api.getSessions()
      .then(setSessions)
      .catch(e => setError(e instanceof Error ? e.message : '加载失败'))
      .finally(() => setLoading(false))
  }, [])

  useEffect(() => {
    loadSessions()
  }, [loadSessions])

  return (
    <div>
      <div className="flex justify-between items-center mb-6">
        <div style={{ display: 'flex', alignItems: 'center', gap: 12 }}>
          <h1 className="page-title" style={{ marginBottom: 0 }}>活跃会话</h1>
          <span className="badge badge-green">{sessions.length}</span>
        </div>
        <button className="btn-ghost" onClick={loadSessions}>↻ 刷新</button>
      </div>

      {error && <p className="error-msg mb-4">{error}</p>}

      {loading ? (
        <div className="text-muted">加载中...</div>
      ) : sessions.length === 0 ? (
        <div className="card" style={{ textAlign: 'center', padding: 48 }}>
          <div style={{ fontSize: 32, marginBottom: 12 }}>📡</div>
          <p className="text-muted">暂无活跃会话</p>
        </div>
      ) : (
        <div style={{ display: 'grid', gap: 10 }}>
          {sessions.map(s => <SessionCard key={s.Id} session={s} onControl={setControlledSession} />)}
        </div>
      )}

      {controlledSession && <SessionControlModal session={controlledSession} onClose={() => setControlledSession(null)} onDone={loadSessions} />}
    </div>
  )
}
