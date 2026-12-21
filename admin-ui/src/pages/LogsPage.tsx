import { useEffect, useRef, useState, useCallback } from 'react'
import { api, type LogFile } from '../api'

async function fetchLogList(): Promise<LogFile[]> {
  const data = await api.getLogs()
  return data.Items || []
}

async function fetchLogTail(name: string, limit: number): Promise<{ lines: string[]; total: number }> {
  const summary = await api.getLogLines(name, 0, 0)
  const startIndex = Math.max(0, summary.TotalRecordCount - limit)
  const page = await api.getLogLines(name, startIndex, limit)
  return { lines: page.Items || [], total: page.TotalRecordCount }
}

function colorLine(line: string): string {
  if (/\bERROR\b|\bFATAL\b/i.test(line)) return 'var(--danger)'
  if (/\bWARN\b|\bWARNING\b/i.test(line)) return '#fb8c00'
  if (/\bDEBUG\b/i.test(line)) return 'var(--text2)'
  if (/\bTRACE\b/i.test(line)) return 'var(--text3)'
  return 'var(--text)'
}

type LogLevel = 'ERROR' | 'WARN' | 'INFO' | 'DEBUG' | 'TRACE'

const LOG_LEVEL_OPTIONS: Array<{ value: '' | LogLevel; label: string }> = [
  { value: '', label: '全部级别' },
  { value: 'ERROR', label: 'ERROR' },
  { value: 'WARN', label: 'WARN' },
  { value: 'INFO', label: 'INFO' },
  { value: 'DEBUG', label: 'DEBUG' },
  { value: 'TRACE', label: 'TRACE' },
]

function logLevel(line: string): LogLevel | undefined {
  if (/\bERROR\b|\bFATAL\b/i.test(line)) return 'ERROR'
  if (/\bWARN\b|\bWARNING\b/i.test(line)) return 'WARN'
  if (/\bDEBUG\b/i.test(line)) return 'DEBUG'
  if (/\bTRACE\b/i.test(line)) return 'TRACE'
  if (/\bINFO\b/i.test(line)) return 'INFO'
  return undefined
}

function formatSize(bytes: number): string {
  if (bytes > 1024 * 1024) return `${(bytes / 1024 / 1024).toFixed(1)} MB`
  if (bytes > 1024) return `${(bytes / 1024).toFixed(0)} KB`
  return `${bytes} B`
}

export default function LogsPage() {
  const [logFiles, setLogFiles] = useState<LogFile[]>([])
  const [selectedLog, setSelectedLog] = useState<string>('')
  const [lines, setLines] = useState<string[]>([])
  const [totalLines, setTotalLines] = useState(0)
  const [loading, setLoading] = useState(true)
  const [error, setError] = useState('')
  const [autoScroll, setAutoScroll] = useState(true)
  const [streamState, setStreamState] = useState<'paused' | 'connecting' | 'live' | 'reconnecting'>('paused')
  const [levelFilter, setLevelFilter] = useState<'' | LogLevel>('')
  const [lineCount, setLineCount] = useState(500)
  const containerRef = useRef<HTMLDivElement>(null)
  const contentRequest = useRef(0)
  const autoScrollRef = useRef(autoScroll)
  autoScrollRef.current = autoScroll

  // 加载日志文件列表
  useEffect(() => {
    fetchLogList()
      .then(files => {
        setLogFiles(files)
        if (files.length > 0 && !selectedLog) {
          setSelectedLog(files[0].Name)
        } else if (files.length === 0) {
          setLoading(false)
        }
      })
      .catch(e => {
        setError(e instanceof Error ? e.message : '加载日志列表失败')
        setLoading(false)
      })
  }, [])

  const loadContent = useCallback(async () => {
    if (!selectedLog) return
    const request = ++contentRequest.current
    try {
      const result = await fetchLogTail(selectedLog, lineCount)
      if (request === contentRequest.current) {
        setLines(result.lines)
        setTotalLines(result.total)
        setError('')
      }
    } catch (e) {
      if (request === contentRequest.current) {
        setError(e instanceof Error ? e.message : '加载日志内容失败')
      }
    } finally {
      if (request === contentRequest.current) setLoading(false)
    }
  }, [lineCount, selectedLog])

  // 切换日志文件时重新加载
  useEffect(() => {
    if (!selectedLog) return
    setLoading(true)
    setLines([])
    setTotalLines(0)
    loadContent()
  }, [lineCount, selectedLog, loadContent])

  // 仅在实时模式下保持一个 WebSocket。历史内容仍通过 HTTP 读取一次，
  // 之后服务端只推送追加的日志行，避免周期性传输整段日志尾部。
  useEffect(() => {
    if (!autoScroll || !selectedLog) {
      setStreamState('paused')
      return
    }

    let socket: WebSocket | undefined
    let reconnectTimer: number | undefined
    let closed = false
    let attempts = 0

    const connect = () => {
      const token = localStorage.getItem('token')
      if (!token || closed) return
      setStreamState(attempts === 0 ? 'connecting' : 'reconnecting')
      const protocol = window.location.protocol === 'https:' ? 'wss:' : 'ws:'
      const path = `/System/Logs/${encodeURIComponent(selectedLog)}/Stream?api_key=${encodeURIComponent(token)}`
      socket = new WebSocket(`${protocol}//${window.location.host}${path}`)
      socket.onopen = () => {
        attempts = 0
        setStreamState('live')
      }
      socket.onmessage = event => {
        try {
          const message = JSON.parse(event.data) as { MessageType?: string; Data?: { Lines?: unknown } }
          const nextLines = message.MessageType === 'LogLines' && Array.isArray(message.Data?.Lines)
            ? message.Data.Lines.filter((line): line is string => typeof line === 'string')
            : []
          if (nextLines.length === 0) return
          setLines(current => [...current, ...nextLines].slice(-lineCount))
          setTotalLines(current => current + nextLines.length)
          setError('')
        } catch {
          // Ignore malformed messages without interrupting the live stream.
        }
      }
      socket.onerror = () => socket?.close()
      socket.onclose = () => {
        if (closed) return
        attempts += 1
        setStreamState('reconnecting')
        reconnectTimer = window.setTimeout(connect, Math.min(1000 * 2 ** attempts, 10000))
      }
    }

    connect()
    return () => {
      closed = true
      if (reconnectTimer !== undefined) window.clearTimeout(reconnectTimer)
      socket?.close()
    }
  }, [autoScroll, lineCount, selectedLog])

  // 自动滚动到底部
  useEffect(() => {
    if (autoScrollRef.current && containerRef.current) {
      containerRef.current.scrollTop = containerRef.current.scrollHeight
    }
  }, [lines])

  const filtered = levelFilter
    ? lines.filter(line => logLevel(line) === levelFilter)
    : lines
  const displayed = filtered

  return (
    <div style={{ display: 'flex', flexDirection: 'column', height: 'calc(100vh - 48px)' }}>
      {/* 工具栏 */}
      <div style={{ display: 'flex', alignItems: 'center', gap: 10, marginBottom: 10, flexWrap: 'wrap' }}>
        <h1 className="page-title" style={{ marginBottom: 0, flex: 'none' }}>日志</h1>

        {/* 日志文件选择 */}
        <select
          value={selectedLog}
          onChange={e => { setSelectedLog(e.target.value); setLevelFilter('') }}
          style={{ width: 220 }}
        >
          {logFiles.map(f => (
            <option key={f.Name} value={f.Name}>
              {f.Name} ({formatSize(f.Size)})
            </option>
          ))}
        </select>

        <select
          value={levelFilter}
          onChange={e => setLevelFilter(e.target.value as '' | LogLevel)}
          style={{ width: 110 }}
        >
          {LOG_LEVEL_OPTIONS.map(option => (
            <option key={option.value || 'all'} value={option.value}>{option.label}</option>
          ))}
        </select>

        {/* 显示行数 */}
        <select value={lineCount} onChange={e => setLineCount(Number(e.target.value))} style={{ width: 120 }}>
          <option value={100}>最后 100 行</option>
          <option value={200}>最后 200 行</option>
          <option value={500}>最后 500 行</option>
          <option value={1000}>最后 1000 行</option>
          <option value={2000}>最后 2000 行</option>
        </select>

        {/* 实时滚动开关 */}
        <label style={{ display: 'flex', alignItems: 'center', gap: 8, cursor: 'pointer', userSelect: 'none' }}>
          <button
            type="button"
            onClick={() => setAutoScroll(v => !v)}
            style={{
              width: 40, height: 22, borderRadius: 11, border: 'none', cursor: 'pointer',
              background: autoScroll ? 'var(--accent)' : 'var(--bg3)',
              position: 'relative', transition: 'background 0.2s', flexShrink: 0,
            }}
          >
            <span style={{
              position: 'absolute', top: 2, left: autoScroll ? 20 : 2,
              width: 18, height: 18, borderRadius: '50%', background: '#fff',
              transition: 'left 0.2s', boxShadow: '0 1px 3px rgba(0,0,0,0.3)',
            }} />
          </button>
          <span style={{ fontSize: 13, color: autoScroll ? 'var(--accent)' : 'var(--text2)' }}>
            实时
          </span>
        </label>

        <button className="btn-ghost" style={{ padding: '5px 12px' }} onClick={loadContent}>↻</button>

        {!autoScroll && (
          <button
            className="btn-ghost"
            style={{ padding: '5px 12px' }}
            onClick={() => containerRef.current && (containerRef.current.scrollTop = containerRef.current.scrollHeight)}
          >
            ↓ 底部
          </button>
        )}

        <span className="text-muted" style={{ marginLeft: 'auto', fontSize: 12 }}>
          {levelFilter
            ? `${displayed.length} / ${lines.length} 行（共 ${totalLines} 行）`
            : `${displayed.length} / ${totalLines} 行`}
          {autoScroll && <span style={{ marginLeft: 8, color: 'var(--accent)' }}>● 实时</span>}
          {autoScroll && streamState !== 'live' && <span style={{ marginLeft: 8 }}>连接中</span>}
        </span>
      </div>

      {/* 日志内容 */}
      <div
        ref={containerRef}
        style={{
          flex: 1, overflow: 'auto',
          background: 'var(--bg2)', border: '1px solid var(--border)',
          borderRadius: 'var(--radius)', padding: '10px 14px',
          fontFamily: 'monospace', fontSize: 12, lineHeight: 1.7,
        }}
        onScroll={() => {
          if (!containerRef.current) return
          const { scrollTop, scrollHeight, clientHeight } = containerRef.current
          const atBottom = scrollHeight - scrollTop - clientHeight < 40
          if (!atBottom && autoScrollRef.current) setAutoScroll(false)
        }}
      >
        {loading ? (
          <div className="text-muted">加载中...</div>
        ) : error ? (
          <div style={{ color: 'var(--danger)' }}>{error}</div>
        ) : displayed.length === 0 ? (
          <div className="text-muted">{levelFilter ? '没有匹配的日志行' : '日志为空'}</div>
        ) : (
          displayed.map((line, i) => (
            <div key={i} style={{ color: colorLine(line), whiteSpace: 'pre-wrap', wordBreak: 'break-all', padding: '1px 0' }}>
              {line}
            </div>
          ))
        )}
      </div>
    </div>
  )
}
