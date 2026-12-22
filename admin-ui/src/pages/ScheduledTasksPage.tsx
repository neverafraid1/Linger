import { useEffect, useState, useCallback } from 'react'
import { Clock3, LoaderCircle, Play, Plus, RefreshCw, Settings2, Square, Trash2 } from 'lucide-react'
import { api, type ScheduledTask } from '../api'
import { useFeedback } from '../components/Feedback'
import { Button } from '../components/ui/button'
import { Dialog, DialogContent, DialogFooter, DialogHeader, DialogTitle } from '../components/ui/dialog'
import { Field, Input } from '../components/ui/input'
import { AlertBanner, Badge, Card, LoadingState, PageHeader } from '../components/ui/primitives'
import { Select } from '../components/ui/select'
import { formatElapsedDuration, formatRelativeTime } from '../lib/format'
import { getCachedView, setCachedView } from '../lib/viewCache'
import { cn } from '../lib/utils'

const TASKS_CACHE_KEY = 'page:tasks'

const TICKS_PER_HOUR = 36_000_000_000
const TICKS_PER_SECOND = 10_000_000
const TICKS_PER_DAY = TICKS_PER_HOUR * 24

type ScheduleTrigger = NonNullable<ScheduledTask['Triggers']>[number]
type DraftScheduleTrigger = ScheduleTrigger & { _intervalInput?: string }
type ScheduleTriggerType = 'IntervalTrigger' | 'DailyTrigger' | 'WeeklyTrigger' | 'StartupTrigger'

const triggerTypes: Array<{ value: ScheduleTriggerType; label: string }> = [
  { value: 'IntervalTrigger', label: '按间隔' },
  { value: 'DailyTrigger', label: '每天' },
  { value: 'WeeklyTrigger', label: '每周' },
  { value: 'StartupTrigger', label: '启动时' },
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

function defaultTrigger(type: ScheduleTriggerType = 'IntervalTrigger'): DraftScheduleTrigger {
  switch (type) {
    case 'DailyTrigger': return { Type: type, TimeOfDayTicks: 0 }
    case 'WeeklyTrigger': return { Type: type, DayOfWeek: 'Monday', TimeOfDayTicks: 0 }
    case 'StartupTrigger': return { Type: type }
    default: return { Type: type, IntervalTicks: TICKS_PER_HOUR * 24, _intervalInput: '24' }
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

function statusMeta(status?: string): { label: string; tone: 'neutral' | 'success' | 'danger' | 'warning' } {
  switch (status) {
    case 'Completed': return { label: '已完成', tone: 'success' }
    case 'Failed':
    case 'Aborted': return { label: '失败', tone: 'danger' }
    case 'Cancelled': return { label: '已取消', tone: 'warning' }
    default: return { label: status || '-', tone: 'neutral' }
  }
}

function triggerSummary(trigger: ScheduleTrigger): string {
  switch (trigger.Type) {
    case 'IntervalTrigger': {
      const ticks = trigger.IntervalTicks
      return ticks && ticks > 0 ? `每 ${Math.round((ticks / TICKS_PER_HOUR) * 100) / 100} 小时` : '按间隔'
    }
    case 'DailyTrigger': return `每天 ${timeOfDayValue(trigger.TimeOfDayTicks)}`
    case 'WeeklyTrigger': {
      const day = daysOfWeek.find(entry => entry.value === trigger.DayOfWeek)?.label || trigger.DayOfWeek || '每周'
      return `${day} ${timeOfDayValue(trigger.TimeOfDayTicks)}`
    }
    case 'StartupTrigger': return '启动时'
    default: return trigger.Type
  }
}

export default function ScheduledTasksPage() {
  const { toast } = useFeedback()
  const cached = getCachedView<ScheduledTask[]>(TASKS_CACHE_KEY)
  const [tasks, setTasks] = useState<ScheduledTask[]>(() => cached || [])
  const [loading, setLoading] = useState(!cached)
  const [hasLoaded, setHasLoaded] = useState(Boolean(cached))
  const [error, setError] = useState('')
  const [actionId, setActionId] = useState<string | null>(null)
  const [scheduleTask, setScheduleTask] = useState<ScheduledTask | null>(null)
  const [scheduleTriggers, setScheduleTriggers] = useState<DraftScheduleTrigger[]>([])
  const [scheduleSaving, setScheduleSaving] = useState(false)

  const load = useCallback(async () => {
    setError('')
    try {
      const list = await api.getScheduledTasks()
      setTasks(list)
      setCachedView(TASKS_CACHE_KEY, list)
      setHasLoaded(true)
    } catch (e) {
      setError(e instanceof Error ? e.message : '加载失败')
    } finally {
      setLoading(false)
    }
  }, [])

  useEffect(() => { void load() }, [load])

  const runTask = useCallback(async (task: ScheduledTask) => {
    setActionId(task.Id)
    try {
      await api.runTask(task.Id)
      toast.info(`已启动「${task.Name}」`)
      await load()
    } catch (e) {
      toast.error(e instanceof Error ? e.message : '启动失败')
    } finally {
      setActionId(null)
    }
  }, [load, toast])

  const stopTask = useCallback(async (task: ScheduledTask) => {
    setActionId(task.Id)
    try {
      await api.stopTask(task.Id)
      toast.info(`已请求取消「${task.Name}」`)
      await load()
    } catch (e) {
      toast.error(e instanceof Error ? e.message : '取消失败')
    } finally {
      setActionId(null)
    }
  }, [load, toast])

  function openSchedule(task: ScheduledTask) {
    setScheduleTask(task)
    setScheduleTriggers(
      (task.Triggers || []).map(trigger => ({
        ...trigger,
        ...(trigger.Type === 'IntervalTrigger'
          ? { _intervalInput: String((trigger.IntervalTicks ?? TICKS_PER_HOUR * 24) / TICKS_PER_HOUR) }
          : {}),
      })),
    )
  }

  function updateScheduleTrigger(index: number, update: Partial<DraftScheduleTrigger>) {
    setScheduleTriggers(current =>
      current.map((trigger, triggerIndex) => (triggerIndex === index ? { ...trigger, ...update } : trigger)),
    )
  }

  function changeTriggerType(index: number, type: ScheduleTriggerType) {
    setScheduleTriggers(current =>
      current.map((trigger, triggerIndex) => (triggerIndex === index ? defaultTrigger(type) : trigger)),
    )
  }

  function serializeScheduleTriggers(): ScheduleTrigger[] {
    return scheduleTriggers.map((trigger, index) => {
      const position = `第 ${index + 1} 个触发器`
      switch (trigger.Type) {
        case 'IntervalTrigger': {
          const rawInput = trigger._intervalInput
          const hours =
            rawInput !== undefined
              ? rawInput.trim() === ''
                ? Number.NaN
                : Number(rawInput)
              : Number(trigger.IntervalTicks ?? 0) / TICKS_PER_HOUR
          if (!Number.isFinite(hours) || hours <= 0 || hours > 8760) {
            throw new Error(`${position}间隔需在 0–8760 小时之间`)
          }
          return { Type: 'IntervalTrigger', IntervalTicks: Math.round(hours * TICKS_PER_HOUR) }
        }
        case 'DailyTrigger': {
          const ticks = trigger.TimeOfDayTicks
          if (!Number.isInteger(ticks) || (ticks ?? -1) < 0 || (ticks ?? TICKS_PER_DAY) >= TICKS_PER_DAY) {
            throw new Error(`${position}时间无效`)
          }
          return { Type: 'DailyTrigger', TimeOfDayTicks: ticks }
        }
        case 'WeeklyTrigger': {
          const ticks = trigger.TimeOfDayTicks
          if (!daysOfWeek.some(day => day.value === trigger.DayOfWeek)) throw new Error(`${position}星期无效`)
          if (!Number.isInteger(ticks) || (ticks ?? -1) < 0 || (ticks ?? TICKS_PER_DAY) >= TICKS_PER_DAY) {
            throw new Error(`${position}时间无效`)
          }
          return { Type: 'WeeklyTrigger', DayOfWeek: trigger.DayOfWeek, TimeOfDayTicks: ticks }
        }
        case 'StartupTrigger':
          return { Type: 'StartupTrigger' }
        default:
          throw new Error(`${position}类型不受支持`)
      }
    })
  }

  async function saveSchedule() {
    if (!scheduleTask) return
    let triggers: ScheduleTrigger[]
    try {
      triggers = serializeScheduleTriggers()
    } catch (e) {
      toast.error(e instanceof Error ? e.message : '计划无效')
      return
    }
    setScheduleSaving(true)
    try {
      await api.updateTaskTriggers(scheduleTask.Id, triggers)
      setScheduleTask(null)
      toast.success('计划已保存')
      await load()
    } catch (e) {
      toast.error(e instanceof Error ? e.message : '保存失败')
    } finally {
      setScheduleSaving(false)
    }
  }

  const hasRunningTasks = tasks.some(t => t.State === 'Running' || t.State === 'Cancelling')

  useEffect(() => {
    if (!hasRunningTasks) return
    let disposed = false
    let timer: number | undefined
    const refresh = async () => {
      await load()
      if (!disposed) timer = window.setTimeout(() => void refresh(), 2000)
    }
    timer = window.setTimeout(() => void refresh(), 2000)
    return () => {
      disposed = true
      if (timer !== undefined) window.clearTimeout(timer)
    }
  }, [hasRunningTasks, load])

  const categories = [...new Set(tasks.map(t => t.Category || '其他'))].sort()

  return (
    <div>
      <PageHeader
        title="计划任务"
        actions={
          <Button variant="secondary" size="sm" onClick={() => void load()} disabled={loading}>
            <RefreshCw className={cn('h-3.5 w-3.5', loading && 'animate-spin')} />
            刷新
          </Button>
        }
      />

      {error && <AlertBanner tone="error">{error}</AlertBanner>}

      {loading && !hasLoaded ? (
        <LoadingState />
      ) : (
        <div className="space-y-5">
          {categories.map(category => (
            <div key={category} className="space-y-2">
              <h2 className="px-1 text-xs font-semibold uppercase tracking-wider text-ink-faint">{category}</h2>
              <Card className="divide-y divide-line overflow-hidden">
                {tasks
                  .filter(t => (t.Category || '其他') === category)
                  .map(task => {
                    const isRunning = task.State === 'Running'
                    const isCancelling = task.State === 'Cancelling'
                    const isActing = actionId === task.Id
                    const r = task.LastExecutionResult
                    const status = statusMeta(r?.Status)
                    const schedule =
                      task.Triggers && task.Triggers.length > 0
                        ? task.Triggers.map(triggerSummary).join(' · ')
                        : '仅手动'
                    return (
                      <div key={task.Id} className="flex items-center gap-3.5 px-4 py-3.5 transition-colors hover:bg-subtle/60">
                        <div
                          className={cn(
                            'flex h-9 w-9 shrink-0 items-center justify-center rounded-lg',
                            isRunning ? 'bg-success-soft text-success' : 'bg-subtle text-ink-muted',
                          )}
                        >
                          <Clock3 className="h-4 w-4" />
                        </div>

                        <div className="min-w-0 flex-1 space-y-1">
                          <div className="flex items-center gap-2 flex-wrap">
                            <span className="text-sm font-medium text-ink">{task.Name}</span>
                            {isRunning ? (
                              <Badge tone="success">运行中</Badge>
                            ) : r?.Status ? (
                              <Badge tone={status.tone}>{status.label}</Badge>
                            ) : null}
                          </div>

                          {isRunning ? (
                            <div className="flex items-center gap-2.5">
                              <div className="h-1.5 flex-1 max-w-[240px] overflow-hidden rounded-full bg-subtle">
                                <div
                                  className="h-full rounded-full bg-success transition-all"
                                  style={{ width: `${task.CurrentProgressPercentage ?? 0}%` }}
                                />
                              </div>
                              {task.CurrentProgressPercentage != null && (
                                <span className="text-xs text-ink-muted tabular-nums">
                                  {task.CurrentProgressPercentage.toFixed(0)}%
                                </span>
                              )}
                            </div>
                          ) : (
                            <div className="space-y-1">
                              <div className="flex flex-wrap items-center gap-x-3 gap-y-0.5 text-xs text-ink-faint">
                                <span>{schedule}</span>
                                {r && <span>上次：{formatRelativeTime(r.EndTimeUtc, { empty: '从未运行', justNow: true })}</span>}
                                {r?.StartTimeUtc && r?.EndTimeUtc && (
                                  <span className="tabular-nums">{formatElapsedDuration(r.StartTimeUtc, r.EndTimeUtc)}</span>
                                )}
                              </div>
                              {(r?.Status === 'Failed' || r?.Status === 'Aborted') && r?.ErrorMessage && (
                                <div className="text-xs text-danger break-all line-clamp-2">{r.ErrorMessage}</div>
                              )}
                            </div>
                          )}
                        </div>

                        <div className="flex items-center gap-1 shrink-0">
                          <Button
                            variant="ghost"
                            size="icon-sm"
                            title="触发计划"
                            onClick={() => openSchedule(task)}
                            disabled={isActing}
                          >
                            <Settings2 className="h-4 w-4" />
                          </Button>
                          <Button
                            variant={isRunning ? 'danger-subtle' : 'secondary'}
                            size="icon-sm"
                            title={isRunning ? '取消' : '立即运行'}
                            disabled={isActing || isCancelling}
                            onClick={() => (isRunning ? void stopTask(task) : void runTask(task))}
                          >
                            {isActing ? (
                              <LoaderCircle className="h-4 w-4 animate-spin" />
                            ) : isRunning || isCancelling ? (
                              <Square className="h-3.5 w-3.5" />
                            ) : (
                              <Play className="h-3.5 w-3.5" />
                            )}
                          </Button>
                        </div>
                      </div>
                    )
                  })}
              </Card>
            </div>
          ))}
        </div>
      )}

      <Dialog open={!!scheduleTask} onOpenChange={open => { if (!open && !scheduleSaving) setScheduleTask(null) }}>
        <DialogContent anchor="top" className="w-[min(480px,calc(100vw-32px))]">
          <DialogHeader>
            <DialogTitle>{scheduleTask?.Name} · 触发计划</DialogTitle>
          </DialogHeader>

          <div className="space-y-3">
            {scheduleTriggers.map((trigger, index) => (
              <div key={`${trigger.Type}-${index}`} className="rounded-xl border border-line bg-canvas/40 p-3.5 space-y-3">
                <div className="flex items-center justify-between">
                  <span className="text-xs font-semibold text-ink-muted">触发器 {index + 1}</span>
                  <Button
                    variant="ghost"
                    size="icon-sm"
                    className="hover:text-danger hover:bg-danger-soft"
                    onClick={() => setScheduleTriggers(current => current.filter((_, i) => i !== index))}
                    disabled={scheduleSaving}
                  >
                    <Trash2 className="h-3.5 w-3.5" />
                  </Button>
                </div>

                <Field label="类型">
                  <Select
                    value={trigger.Type}
                    onValueChange={v => changeTriggerType(index, v as ScheduleTriggerType)}
                    disabled={scheduleSaving}
                    options={triggerTypes}
                  />
                </Field>

                {trigger.Type === 'IntervalTrigger' && (
                  <Field label="间隔（小时）">
                    <Input
                      type="number"
                      min="0.01"
                      max="8760"
                      step="0.01"
                      value={trigger._intervalInput ?? String((trigger.IntervalTicks ?? TICKS_PER_HOUR * 24) / TICKS_PER_HOUR)}
                      onChange={e => {
                        const raw = e.target.value
                        const parsed = Number(raw)
                        updateScheduleTrigger(index, {
                          _intervalInput: raw,
                          ...(raw.trim() !== '' && Number.isFinite(parsed)
                            ? { IntervalTicks: Math.round(parsed * TICKS_PER_HOUR) }
                            : {}),
                        })
                      }}
                      disabled={scheduleSaving}
                    />
                  </Field>
                )}

                {(trigger.Type === 'DailyTrigger' || trigger.Type === 'WeeklyTrigger') && (
                  <Field label="时间">
                    <Input
                      type="time"
                      step="1"
                      value={timeOfDayValue(trigger.TimeOfDayTicks)}
                      onChange={e => {
                        const ticks = timeOfDayTicks(e.target.value)
                        if (ticks != null) updateScheduleTrigger(index, { TimeOfDayTicks: ticks })
                      }}
                      disabled={scheduleSaving}
                    />
                  </Field>
                )}

                {trigger.Type === 'WeeklyTrigger' && (
                  <Field label="星期">
                    <Select
                      value={trigger.DayOfWeek || 'Monday'}
                      onValueChange={v => updateScheduleTrigger(index, { DayOfWeek: v })}
                      disabled={scheduleSaving}
                      options={daysOfWeek}
                    />
                  </Field>
                )}
              </div>
            ))}

            <Button
              variant="secondary"
              size="sm"
              onClick={() => setScheduleTriggers(current => [...current, defaultTrigger()])}
              disabled={scheduleSaving}
            >
              <Plus className="h-3.5 w-3.5" />
              添加触发器
            </Button>
          </div>

          <DialogFooter>
            <Button variant="ghost" onClick={() => setScheduleTask(null)} disabled={scheduleSaving}>取消</Button>
            <Button variant="primary" onClick={() => void saveSchedule()} disabled={scheduleSaving}>
              {scheduleSaving ? '保存中...' : '保存'}
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>
    </div>
  )
}
