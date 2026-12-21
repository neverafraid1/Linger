import { useEffect, useState, useCallback } from 'react'
import { Clock3, LoaderCircle, Play, Plus, RefreshCw, Settings2, Square, Trash2 } from 'lucide-react'
import { api, ScheduledTask } from '../api'

const TICKS_PER_HOUR = 36_000_000_000
const TICKS_PER_SECOND = 10_000_000
const TICKS_PER_DAY = TICKS_PER_HOUR * 24

type ScheduleTrigger = NonNullable<ScheduledTask['Triggers']>[number]
type ScheduleTriggerType = 'IntervalTrigger' | 'DailyTrigger' | 'WeeklyTrigger' | 'StartupTrigger'

const triggerTypes: Array<{ value: ScheduleTriggerType; label: string }> = [
  { value: 'IntervalTrigger', label: '按间隔运行' },
  { value: 'DailyTrigger', label: '每天' },
  { value: 'WeeklyTrigger', label: '每周' },
  { value: 'StartupTrigger', label: '服务器启动时' },
]

const daysOfWeek = [
  { value: 'Sunday', label: '星期日' },
  { value: 'Monday', label: '星期一' },
  { value: 'Tuesday', label: '星期二' },
  { value: 'Wednesday', label: '星期三' },
  { value: 'Thursday', label: '星期四' },
  { value: 'Friday', label: '星期五' },
  { value: 'Saturday', label: '星期六' },
]

function defaultTrigger(type: ScheduleTriggerType = 'IntervalTrigger'): ScheduleTrigger {
  switch (type) {
    case 'DailyTrigger':
      return { Type: type, TimeOfDayTicks: 0 }
    case 'WeeklyTrigger':
      return { Type: type, DayOfWeek: 'Monday', TimeOfDayTicks: 0 }
    case 'StartupTrigger':
      return { Type: type }
    default:
      return { Type: type, IntervalTicks: TICKS_PER_HOUR * 24 }
  }
}

function timeOfDayValue(ticks?: number): string {
  const seconds = Math.round((ticks ?? 0) / TICKS_PER_SECOND)
  if (!Number.isFinite(seconds) || seconds < 0 || seconds >= 24 * 60 * 60) return '00:00:00'
  const hours = Math.floor(seconds / 3600)
  const minutes = Math.floor((seconds % 3600) / 60)
  const remainingSeconds = seconds % 60
  return [hours, minutes, remainingSeconds].map(value => String(value).padStart(2, '0')).join(':')
}

function timeOfDayTicks(value: string): number | null {
  const match = /^(\d{2}):(\d{2})(?::(\d{2}))?$/.exec(value)
  if (!match) return null
  const hours = Number(match[1])
  const minutes = Number(match[2])
  const seconds = Number(match[3] || 0)
  if (hours > 23 || minutes > 59 || seconds > 59) return null
  return (hours * 3600 + minutes * 60 + seconds) * TICKS_PER_SECOND
}

function formatLastRan(task: ScheduledTask): string {
  const r = task.LastExecutionResult
  if (!r) return '从未运行'
  const end = r.EndTimeUtc ? new Date(r.EndTimeUtc) : null
  if (!end) return '从未运行'
  const diff = Date.now() - end.getTime()
  const mins = Math.floor(diff / 60000)
  if (mins < 60) return `${mins} 分钟前`
  const hours = Math.floor(mins / 60)
  if (hours < 24) return `${hours} 小时前`
  return end.toLocaleDateString('zh-CN')
}

function formatDuration(start?: string, end?: string): string {
  if (!start || !end) return ''
  const ms = new Date(end).getTime() - new Date(start).getTime()
  if (ms < 1000) return `${ms}ms`
  const secs = Math.floor(ms / 1000)
  if (secs < 60) return `${secs}秒`
  return `${Math.floor(secs / 60)}分${secs % 60}秒`
}

function statusColor(status?: string): string {
  if (!status) return 'var(--text2)'
  if (status === 'Completed') return 'var(--success)'
  if (status === 'Failed' || status === 'Aborted') return 'var(--danger)'
  if (status === 'Cancelled') return 'var(--warning)'
  return 'var(--text2)'
}

function statusLabel(status?: string): string {
  const map: Record<string, string> = {
    Completed: '已完成', Failed: '失败', Aborted: '已中止',
    Cancelled: '已取消', Running: '运行中',
  }
  return status ? (map[status] || status) : '-'
}

function triggerSummary(trigger: ScheduleTrigger): string {
  switch (trigger.Type) {
    case 'IntervalTrigger': {
      const ticks = trigger.IntervalTicks
      return ticks && ticks > 0 ? `每 ${Math.round((ticks / TICKS_PER_HOUR) * 100) / 100} 小时` : '按间隔运行'
    }
    case 'DailyTrigger':
      return `每天 ${timeOfDayValue(trigger.TimeOfDayTicks)}`
    case 'WeeklyTrigger': {
      const day = daysOfWeek.find(entry => entry.value === trigger.DayOfWeek)?.label || trigger.DayOfWeek || '每周'
      return `${day} ${timeOfDayValue(trigger.TimeOfDayTicks)}`
    }
    case 'StartupTrigger':
      return '服务器启动时'
    default:
      return trigger.Type
  }
}

function scheduleSummary(task: ScheduledTask): string {
  const triggers = task.Triggers || []
  return triggers.length > 0 ? triggers.map(triggerSummary).join(' · ') : '未启用自动运行'
}

function TaskRow({
  task,
  actionId,
  onRun,
  onStop,
  onEditSchedule,
}: {
  task: ScheduledTask
  actionId: string | null
  onRun: (task: ScheduledTask) => void
  onStop: (task: ScheduledTask) => void
  onEditSchedule: (task: ScheduledTask) => void
}) {
  const isRunning = task.State === 'Running'
  const isCancelling = task.State === 'Cancelling'
  const r = task.LastExecutionResult
  const isActing = actionId === task.Id

  return (
    <div className="list-item">
      <div style={{
        width: 40, height: 40, borderRadius: '50%',
        background: isRunning ? 'var(--success)' : 'var(--accent)',
        display: 'flex', alignItems: 'center', justifyContent: 'center',
        flexShrink: 0,
        opacity: isCancelling ? 0.6 : 1,
      }}>
        <Clock3 size={18} />
      </div>

      <div style={{ flex: 1, minWidth: 0 }}>
        <div className="flex items-center gap-2" style={{ marginBottom: 3 }}>
          <span style={{ fontSize: 14, fontWeight: 500 }}>{task.Name}</span>
          {task.Category && (
            <span className="badge badge-gray" style={{ fontSize: 10 }}>{task.Category}</span>
          )}
        </div>

        {isRunning ? (
          <div>
            <div className="flex items-center gap-2" style={{ marginBottom: 4 }}>
              <span className="text-sm" style={{ color: 'var(--success)' }}>运行中</span>
              {task.CurrentProgressPercentage != null && (
                <span className="text-muted text-sm">{task.CurrentProgressPercentage.toFixed(0)}%</span>
              )}
            </div>
            <div className="progress-bar" style={{ maxWidth: 240 }}>
              <div className="progress-bar-fill running" style={{ width: `${task.CurrentProgressPercentage ?? 0}%` }} />
            </div>
          </div>
        ) : (
          <div className="text-muted text-sm">
            {r ? (
              <span>
                上次运行：{formatLastRan(task)}
                {r.Status && (
                  <span style={{ marginLeft: 8, color: statusColor(r.Status) }}>
                    {statusLabel(r.Status)}
                  </span>
                )}
                {r.StartTimeUtc && r.EndTimeUtc && (
                  <span style={{ marginLeft: 8 }}>
                    耗时 {formatDuration(r.StartTimeUtc, r.EndTimeUtc)}
                  </span>
                )}
              </span>
            ) : (
            <span>{task.Description || '从未运行'}</span>
            )}
          </div>
        )}
        <div className="text-muted text-sm" style={{ marginTop: 4 }}>{scheduleSummary(task)}</div>
      </div>

      <button className="icon-btn" type="button" title="计划设置" aria-label="计划设置" onClick={() => onEditSchedule(task)} disabled={isActing}>
        <Settings2 size={17} />
      </button>
      <button
        className="icon-btn"
        title={isRunning ? '取消任务' : isCancelling ? '正在取消' : '运行任务'}
        aria-label={isRunning ? '取消任务' : isCancelling ? '正在取消' : '运行任务'}
        disabled={isActing || isCancelling}
        onClick={() => isRunning ? onStop(task) : onRun(task)}
      >
        {isActing ? <LoaderCircle size={18} className="spin" /> : isRunning || isCancelling ? <Square size={17} /> : <Play size={18} />}
      </button>
    </div>
  )
}

export default function ScheduledTasksPage() {
  const [tasks, setTasks] = useState<ScheduledTask[]>([])
  const [loading, setLoading] = useState(true)
  const [error, setError] = useState('')
  const [actionId, setActionId] = useState<string | null>(null)
  const [scheduleTask, setScheduleTask] = useState<ScheduledTask | null>(null)
  const [scheduleTriggers, setScheduleTriggers] = useState<ScheduleTrigger[]>([])
  const [scheduleSaving, setScheduleSaving] = useState(false)

  const load = useCallback(async () => {
    setError('')
    try {
      setTasks(await api.getScheduledTasks())
    } catch (e) {
      setError(e instanceof Error ? e.message : '加载失败')
    } finally {
      setLoading(false)
    }
  }, [])

  useEffect(() => { void load() }, [load])

  const runTask = useCallback(async (task: ScheduledTask) => {
    setActionId(task.Id)
    setError('')
    try {
      await api.runTask(task.Id)
      await load()
    } catch (e) {
      setError(e instanceof Error ? e.message : '任务启动失败')
    } finally {
      setActionId(null)
    }
  }, [load])

  const stopTask = useCallback(async (task: ScheduledTask) => {
    setActionId(task.Id)
    setError('')
    try {
      await api.stopTask(task.Id)
      await load()
    } catch (e) {
      setError(e instanceof Error ? e.message : '任务取消失败')
    } finally {
      setActionId(null)
    }
  }, [load])

  function openSchedule(task: ScheduledTask) {
    setScheduleTask(task)
    setScheduleTriggers((task.Triggers || []).map(trigger => ({ ...trigger })))
  }

  function updateScheduleTrigger(index: number, update: Partial<ScheduleTrigger>) {
    setScheduleTriggers(current => current.map((trigger, triggerIndex) => (
      triggerIndex === index ? { ...trigger, ...update } : trigger
    )))
  }

  function changeTriggerType(index: number, type: ScheduleTriggerType) {
    setScheduleTriggers(current => current.map((trigger, triggerIndex) => (
      triggerIndex === index ? defaultTrigger(type) : trigger
    )))
  }

  function removeScheduleTrigger(index: number) {
    setScheduleTriggers(current => current.filter((_, triggerIndex) => triggerIndex !== index))
  }

  function serializeScheduleTriggers(): ScheduleTrigger[] {
    return scheduleTriggers.map((trigger, index) => {
      const position = `第 ${index + 1} 个触发器`
      switch (trigger.Type) {
        case 'IntervalTrigger': {
          const hours = Number(trigger.IntervalTicks ?? 0) / TICKS_PER_HOUR
          if (!Number.isFinite(hours) || hours <= 0 || hours > 8760) {
            throw new Error(`${position}的间隔必须在 0 到 8760 小时之间`)
          }
          return { Type: 'IntervalTrigger', IntervalTicks: Math.round(hours * TICKS_PER_HOUR) }
        }
        case 'DailyTrigger': {
          const ticks = trigger.TimeOfDayTicks
          if (!Number.isInteger(ticks) || (ticks ?? -1) < 0 || (ticks ?? TICKS_PER_DAY) >= TICKS_PER_DAY) {
            throw new Error(`${position}需要有效的每日执行时间`)
          }
          return { Type: 'DailyTrigger', TimeOfDayTicks: ticks }
        }
        case 'WeeklyTrigger': {
          const ticks = trigger.TimeOfDayTicks
          if (!daysOfWeek.some(day => day.value === trigger.DayOfWeek)) {
            throw new Error(`${position}需要有效的星期`)
          }
          if (!Number.isInteger(ticks) || (ticks ?? -1) < 0 || (ticks ?? TICKS_PER_DAY) >= TICKS_PER_DAY) {
            throw new Error(`${position}需要有效的每周执行时间`)
          }
          return { Type: 'WeeklyTrigger', DayOfWeek: trigger.DayOfWeek, TimeOfDayTicks: ticks }
        }
        case 'StartupTrigger':
          return { Type: 'StartupTrigger' }
        default:
          throw new Error(`${position}的类型不受支持`)
      }
    })
  }

  async function saveSchedule() {
    if (!scheduleTask) return
    let triggers: ScheduleTrigger[]
    try {
      triggers = serializeScheduleTriggers()
    } catch (e) {
      setError(e instanceof Error ? e.message : '计划设置无效')
      return
    }
    setScheduleSaving(true)
    setError('')
    try {
      await api.updateTaskTriggers(scheduleTask.Id, triggers)
      setScheduleTask(null)
      await load()
    } catch (e) {
      setError(e instanceof Error ? e.message : '保存计划失败')
    } finally {
      setScheduleSaving(false)
    }
  }

  const hasRunningTasks = tasks.some(t => t.State === 'Running' || t.State === 'Cancelling')

  // 有任务运行时每 2 秒刷新；上一轮完成后再安排下一轮，避免慢请求重叠。
  useEffect(() => {
    if (!hasRunningTasks) return
    let disposed = false
    let timer: number | undefined
    const refresh = async () => {
      await load()
      if (!disposed) timer = window.setTimeout(() => void refresh(), 2000)
    }
    timer = window.setTimeout(() => void refresh(), 2000)
    return () => { disposed = true; if (timer !== undefined) window.clearTimeout(timer) }
  }, [hasRunningTasks, load])

  // 按 Category 分组
  const categories = [...new Set(tasks.map(t => t.Category || '其他'))].sort()
  const byCategory = (cat: string) => tasks.filter(t => (t.Category || '其他') === cat)

  return (
    <div>
      <div className="flex items-center justify-between mb-6">
        <h1 className="page-title" style={{ marginBottom: 0 }}>计划任务</h1>
        <button className="icon-btn" title="刷新任务" aria-label="刷新任务" onClick={() => void load()} disabled={loading}>
          <RefreshCw size={19} className={loading ? 'spin' : ''} />
        </button>
      </div>

      {error && <div className="alert alert-error mb-4">{error}</div>}

      {loading ? (
        <div className="text-muted">加载中...</div>
      ) : (
        <div style={{ display: 'flex', flexDirection: 'column', gap: 20 }}>
          {categories.map(cat => (
            <div key={cat}>
              <h2 style={{ fontSize: 13, fontWeight: 600, color: 'var(--text2)', textTransform: 'uppercase', letterSpacing: '0.6px', marginBottom: 8 }}>
                {cat}
              </h2>
              <div className="card-flat" style={{ border: '1px solid var(--border)' }}>
                {byCategory(cat).map(task => (
                  <TaskRow key={task.Id} task={task} actionId={actionId} onRun={runTask} onStop={stopTask} onEditSchedule={openSchedule} />
                ))}
              </div>
            </div>
          ))}
        </div>
      )}

      {scheduleTask && (
        <div className="modal-overlay" onClick={() => !scheduleSaving && setScheduleTask(null)}>
          <div className="modal" onClick={event => event.stopPropagation()}>
            <h3>计划设置</h3>
            <div className="text-muted text-sm" style={{ marginBottom: 16 }}>{scheduleTask.Name}</div>
            {scheduleTriggers.map((trigger, index) => (
              <div className="card-flat" style={{ border: '1px solid var(--border)', padding: 14, marginBottom: 12 }} key={`${trigger.Type}-${index}`}>
                <div className="flex items-center justify-between" style={{ marginBottom: 12 }}>
                  <span className="text-sm" style={{ fontWeight: 500 }}>触发器 {index + 1}</span>
                  <button type="button" className="icon-btn" title="删除触发器" aria-label="删除触发器" onClick={() => removeScheduleTrigger(index)} disabled={scheduleSaving}>
                    <Trash2 size={16} />
                  </button>
                </div>
                <div className="form-group" style={{ marginBottom: trigger.Type === 'StartupTrigger' ? 0 : 12 }}>
                  <label>类型</label>
                  <select value={trigger.Type} onChange={event => changeTriggerType(index, event.target.value as ScheduleTriggerType)} disabled={scheduleSaving}>
                    {triggerTypes.map(type => <option value={type.value} key={type.value}>{type.label}</option>)}
                  </select>
                </div>
                {trigger.Type === 'IntervalTrigger' && (
                  <div className="form-group" style={{ marginBottom: 0 }}>
                    <label>间隔（小时）</label>
                    <input type="number" min="0.01" max="8760" step="0.01" value={String((trigger.IntervalTicks ?? TICKS_PER_HOUR * 24) / TICKS_PER_HOUR)} onChange={event => updateScheduleTrigger(index, { IntervalTicks: Math.round(Number(event.target.value) * TICKS_PER_HOUR) })} disabled={scheduleSaving} />
                  </div>
                )}
                {(trigger.Type === 'DailyTrigger' || trigger.Type === 'WeeklyTrigger') && (
                  <div className="form-group" style={{ marginBottom: 0 }}>
                    <label>时间</label>
                    <input type="time" step="1" value={timeOfDayValue(trigger.TimeOfDayTicks)} onChange={event => {
                      const ticks = timeOfDayTicks(event.target.value)
                      if (ticks != null) updateScheduleTrigger(index, { TimeOfDayTicks: ticks })
                    }} disabled={scheduleSaving} />
                  </div>
                )}
                {trigger.Type === 'WeeklyTrigger' && (
                  <div className="form-group" style={{ marginTop: 12, marginBottom: 0 }}>
                    <label>星期</label>
                    <select value={trigger.DayOfWeek || 'Monday'} onChange={event => updateScheduleTrigger(index, { DayOfWeek: event.target.value })} disabled={scheduleSaving}>
                      {daysOfWeek.map(day => <option value={day.value} key={day.value}>{day.label}</option>)}
                    </select>
                  </div>
                )}
              </div>
            ))}
            <button type="button" className="btn-ghost" onClick={() => setScheduleTriggers(current => [...current, defaultTrigger()])} disabled={scheduleSaving}>
              <Plus size={16} /> 添加触发器
            </button>
            <div className="modal-actions">
              <button type="button" className="btn-ghost" onClick={() => setScheduleTask(null)} disabled={scheduleSaving}>取消</button>
              <button type="button" className="btn-primary" onClick={() => void saveSchedule()} disabled={scheduleSaving}>{scheduleSaving ? '保存中...' : '保存'}</button>
            </div>
          </div>
        </div>
      )}
    </div>
  )
}
