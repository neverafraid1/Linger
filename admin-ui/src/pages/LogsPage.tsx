import { useEffect, useRef, useState, useCallback } from 'react'
import { ArrowDownToLine, RefreshCw } from 'lucide-react'
import { api, type LogFile } from '../api'
import { Button } from '../components/ui/button'
import { Badge, PageHeader } from '../components/ui/primitives'
import { Select } from '../components/ui/select'
import { Switch } from '../components/ui/switch'
import { formatBytes } from '../lib/format'
import { getCachedView, setCachedView } from '../lib/viewCache'
import { cn } from '../lib/utils'
import { appendLiveLogLines, mergeBufferedLogLines, parseLogStreamMessage } from './logsLogic'

const LOG_FILES_CACHE_KEY = 'page:logs:files'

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

function lineToneClass(line: string): string {
  if (/\bERROR\b|\bFATAL\b/i.test(line)) return 'text-danger'
  if (/\bWARN\b|\bWARNING\b/i.test(line)) return 'text-warning'
  if (/\bDEBUG\b/i.test(line)) return 'text-ink-muted'
  if (/\bTRACE\b/i.test(line)) return 'text-ink-faint'
  return 'text-ink'
}

export default function LogsPage() {
  const cachedFiles = getCachedView<LogFile[]>(LOG_FILES_CACHE_KEY)
  const [logFiles, setLogFiles] = useState<LogFile[]>(() => cachedFiles || [])
  const [selectedLog, setSelectedLog] = useState(() => cachedFiles?.[0]?.Name || '')
  const [lines, setLines] = useState<string[]>([])
  const [totalLines, setTotalLines] = useState(0)
  const [loading, setLoading] = useState(true)
  const [error, setError] = useState('')
  const [liveStream, setLiveStream] = useState(true)
  const [followBottom, setFollowBottom] = useState(true)
  const [streamState, setStreamState] = useState<'paused' | 'connecting' | 'live' | 'reconnecting'>('paused')
  const [levelFilter, setLevelFilter] = useState<'' | LogLevel>('')
  const [lineCount, setLineCount] = useState(500)
  const containerRef = useRef<HTMLDivElement>(null)
  const contentRequest = useRef(0)
  const loadedLogRef = useRef('')
  const tailLoadingRef = useRef(false)
  const pendingWsLinesRef = useRef<string[]>([])
  const followBottomRef = useRef(followBottom)
  followBottomRef.current = followBottom
  const lineCountRef = useRef(lineCount)
  lineCountRef.current = lineCount

  useEffect(() => {
    fetchLogList()
      .then(files => {
        setLogFiles(files)
        setCachedView(LOG_FILES_CACHE_KEY, files)
        setSelectedLog(current => (current && files.some(f => f.Name === current) ? current : files[0]?.Name || ''))
        if (files.length === 0) setLoading(false)
      })
      .catch(e => {
        setError(e instanceof Error ? e.message : '加载日志列表失败')
        setLoading(false)
      })
  }, [])

  const loadContent = useCallback(async () => {
    if (!selectedLog) return
    const request = ++contentRequest.current
    const switchingLog = loadedLogRef.current !== selectedLog
    tailLoadingRef.current = true
    pendingWsLinesRef.current = []
    if (switchingLog) {
      setLoading(true)
      setLines([])
      setTotalLines(0)
    }
    try {
      const result = await fetchLogTail(selectedLog, lineCount)
      if (request === contentRequest.current) {
        const merged = mergeBufferedLogLines(
          result.lines,
          result.total,
          pendingWsLinesRef.current,
          lineCountRef.current,
        )
        pendingWsLinesRef.current = []
        tailLoadingRef.current = false
        loadedLogRef.current = selectedLog
        setLines(merged.lines)
        setTotalLines(merged.total)
        setError('')
      }
    } catch (e) {
      if (request === contentRequest.current) {
        pendingWsLinesRef.current = []
        tailLoadingRef.current = false
        setError(e instanceof Error ? e.message : '加载日志内容失败')
      }
    } finally {
      if (request === contentRequest.current) setLoading(false)
    }
  }, [lineCount, selectedLog])

  useEffect(() => {
    if (!selectedLog) return
    void loadContent()
  }, [lineCount, selectedLog, loadContent])

  useEffect(() => {
    if (!liveStream || !selectedLog) {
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
        if (closed) {
          socket?.close()
          return
        }
        attempts = 0
        setStreamState('live')
      }
      socket.onmessage = event => {
        if (typeof event.data !== 'string') return
        const nextLines = parseLogStreamMessage(event.data)
        if (nextLines.length === 0) return
        if (tailLoadingRef.current) {
          pendingWsLinesRef.current.push(...nextLines)
          return
        }
        setLines(current => appendLiveLogLines(current, 0, nextLines, lineCountRef.current).lines)
        setTotalLines(current => current + nextLines.length)
        setError('')
      }
      socket.onerror = () => {
        if (socket?.readyState === WebSocket.OPEN) socket.close()
      }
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
      if (socket) {
        if (socket.readyState === WebSocket.CONNECTING) {
          const pending = socket
          pending.onopen = () => pending.close()
          pending.onmessage = null
          pending.onerror = null
          pending.onclose = null
        } else {
          socket.close()
        }
      }
    }
  }, [liveStream, selectedLog])

  useEffect(() => {
    if (followBottomRef.current && containerRef.current) {
      containerRef.current.scrollTop = containerRef.current.scrollHeight
    }
  }, [lines])

  const displayed = levelFilter ? lines.filter(line => logLevel(line) === levelFilter) : lines

  return (
    <div className="flex flex-col h-[calc(100vh-112px)]">
      <PageHeader
        title="日志"
        className="mb-3"
        actions={
          <div className="flex flex-wrap items-center gap-2">
            {logFiles.length > 0 && (
              <div className="w-56">
                <Select
                  value={selectedLog}
                  onValueChange={v => { setSelectedLog(v); setLevelFilter('') }}
                  options={logFiles.map(f => ({ value: f.Name, label: `${f.Name} (${formatBytes(f.Size)})` }))}
                />
              </div>
            )}
            <div className="w-28">
              <Select
                value={levelFilter}
                onValueChange={v => setLevelFilter(v as '' | LogLevel)}
                options={LOG_LEVEL_OPTIONS}
              />
            </div>
            <div className="w-28">
              <Select
                value={String(lineCount)}
                onValueChange={v => setLineCount(Number(v))}
                options={[
                  { value: '100', label: '100 行' },
                  { value: '200', label: '200 行' },
                  { value: '500', label: '500 行' },
                  { value: '1000', label: '1000 行' },
                  { value: '2000', label: '2000 行' },
                ]}
              />
            </div>
            <label className="inline-flex h-9 items-center gap-2 rounded-lg border border-line bg-surface px-2.5 text-xs text-ink-muted cursor-pointer">
              <Switch
                checked={liveStream}
                onCheckedChange={checked => {
                  setLiveStream(checked)
                  if (checked) setFollowBottom(true)
                }}
                aria-label="实时追踪"
              />
              <span>实时</span>
            </label>
            <Button variant="secondary" size="icon" title="刷新" onClick={() => void loadContent()}>
              <RefreshCw className="h-4 w-4" />
            </Button>
            {!followBottom && (
              <Button
                variant="secondary"
                size="icon"
                title="滚动到底部"
                onClick={() => {
                  setFollowBottom(true)
                  if (containerRef.current) {
                    containerRef.current.scrollTop = containerRef.current.scrollHeight
                  }
                }}
              >
                <ArrowDownToLine className="h-4 w-4" />
              </Button>
            )}
          </div>
        }
      />

      <div className="mb-2 flex items-center justify-between text-xs text-ink-faint tabular-nums">
        <span>
          {levelFilter ? `${displayed.length} / ${lines.length} 行` : `${displayed.length} 行`}（总计 {totalLines}）
        </span>
        {liveStream && (
          <Badge tone={streamState === 'live' ? 'success' : 'warning'}>
            {streamState === 'live' ? '实时连接' : '连接中'}
          </Badge>
        )}
      </div>

      <div
        ref={containerRef}
        className="flex-1 overflow-auto rounded-xl border border-line bg-code px-4 py-3 font-mono text-xs leading-relaxed"
        onScroll={() => {
          if (!containerRef.current) return
          const { scrollTop, scrollHeight, clientHeight } = containerRef.current
          const atBottom = scrollHeight - scrollTop - clientHeight < 40
          if (!atBottom && followBottomRef.current) setFollowBottom(false)
          else if (atBottom && !followBottomRef.current) setFollowBottom(true)
        }}
      >
        {loading ? (
          <div className="text-ink-faint">加载中...</div>
        ) : error ? (
          <div className="text-danger">{error}</div>
        ) : displayed.length === 0 ? (
          <div className="text-ink-faint">{levelFilter ? '无匹配日志' : '日志为空'}</div>
        ) : (
          displayed.map((line, i) => (
            <div key={i} className={cn('whitespace-pre-wrap break-all py-0.5', lineToneClass(line))}>
              {line}
            </div>
          ))
        )}
      </div>
    </div>
  )
}
