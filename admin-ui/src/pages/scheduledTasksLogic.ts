import type { ScheduledTask } from '../api'

export const TICKS_PER_HOUR = 36_000_000_000
export const TICKS_PER_MINUTE = 600_000_000
export const TICKS_PER_SECOND = 10_000_000
export const TICKS_PER_DAY = TICKS_PER_HOUR * 24

export type ScheduleTrigger = NonNullable<ScheduledTask['Triggers']>[number]
export type DraftScheduleTrigger = ScheduleTrigger & { _intervalInput?: string }
export type ScheduleTriggerType = 'IntervalTrigger' | 'DailyTrigger' | 'WeeklyTrigger' | 'StartupTrigger'

export const TRIGGER_TYPES: Array<{ value: ScheduleTriggerType; label: string }> = [
  { value: 'IntervalTrigger', label: '按间隔' },
  { value: 'DailyTrigger', label: '每天' },
  { value: 'WeeklyTrigger', label: '每周' },
  { value: 'StartupTrigger', label: '启动时' },
]

export const DAYS_OF_WEEK = [
  { value: 'Sunday', label: '星期日' },
  { value: 'Monday', label: '星期一' },
  { value: 'Tuesday', label: '星期二' },
  { value: 'Wednesday', label: '星期三' },
  { value: 'Thursday', label: '星期四' },
  { value: 'Friday', label: '星期五' },
  { value: 'Saturday', label: '星期六' },
]

export function defaultTrigger(type: ScheduleTriggerType = 'IntervalTrigger'): DraftScheduleTrigger {
  switch (type) {
    case 'DailyTrigger': return { Type: type, TimeOfDayTicks: 0 }
    case 'WeeklyTrigger': return { Type: type, DayOfWeek: 'Monday', TimeOfDayTicks: 0 }
    case 'StartupTrigger': return { Type: type }
    default: return { Type: type, IntervalTicks: TICKS_PER_HOUR * 24, _intervalInput: '24' }
  }
}

export function timeOfDayValue(ticks?: number): string {
  const seconds = Math.round((ticks ?? 0) / TICKS_PER_SECOND)
  if (!Number.isFinite(seconds) || seconds < 0 || seconds >= 24 * 60 * 60) return '00:00:00'
  const hours = Math.floor(seconds / 3600)
  const minutes = Math.floor((seconds % 3600) / 60)
  const remainingSeconds = seconds % 60
  return [hours, minutes, remainingSeconds].map(value => String(value).padStart(2, '0')).join(':')
}

export function timeOfDayTicks(value: string): number | null {
  const match = /^(\d{2}):(\d{2})(?::(\d{2}))?$/.exec(value)
  if (!match) return null
  const hours = Number(match[1])
  const minutes = Number(match[2])
  const seconds = Number(match[3] || 0)
  if (hours > 23 || minutes > 59 || seconds > 59) return null
  return (hours * 3600 + minutes * 60 + seconds) * TICKS_PER_SECOND
}

function shiftTicksAndDay(
  ticks: number,
  dayOfWeek: string | undefined,
  deltaMinutes: number,
): { ticks: number; dayOfWeek?: string } {
  const safeTicks = Number.isFinite(ticks) ? ticks : 0
  const shifted = safeTicks + deltaMinutes * TICKS_PER_MINUTE
  const dayDelta = Math.floor(shifted / TICKS_PER_DAY)
  const wrappedTicks = shifted - dayDelta * TICKS_PER_DAY
  if (!dayOfWeek) return { ticks: wrappedTicks }
  const dayIndex = DAYS_OF_WEEK.findIndex(day => day.value === dayOfWeek)
  if (dayIndex < 0) return { ticks: wrappedTicks, dayOfWeek }
  const nextIndex = ((dayIndex + dayDelta) % 7 + 7) % 7
  return { ticks: wrappedTicks, dayOfWeek: DAYS_OF_WEEK[nextIndex].value }
}

function withPreservedMaxRuntime(
  source: Pick<ScheduleTrigger, 'MaxRuntimeTicks'>,
  target: ScheduleTrigger,
): ScheduleTrigger {
  if (source.MaxRuntimeTicks !== undefined) {
    return { ...target, MaxRuntimeTicks: source.MaxRuntimeTicks }
  }
  return target
}

/**
 * Converts backend UTC triggers into browser-local draft triggers for editing.
 * `tzOffsetMinutes` follows `-new Date().getTimezoneOffset()` (e.g. UTC+8 = +480).
 */
export function openDraftTriggers(
  triggers: ScheduleTrigger[],
  tzOffsetMinutes: number,
): DraftScheduleTrigger[] {
  return triggers.map(trigger => {
    if (trigger.Type === 'IntervalTrigger') {
      return {
        ...trigger,
        _intervalInput: String((trigger.IntervalTicks ?? TICKS_PER_HOUR * 24) / TICKS_PER_HOUR),
      }
    }
    if (trigger.Type === 'DailyTrigger') {
      const local = shiftTicksAndDay(trigger.TimeOfDayTicks ?? 0, undefined, tzOffsetMinutes)
      return { ...trigger, TimeOfDayTicks: local.ticks }
    }
    if (trigger.Type === 'WeeklyTrigger') {
      const local = shiftTicksAndDay(trigger.TimeOfDayTicks ?? 0, trigger.DayOfWeek, tzOffsetMinutes)
      return {
        ...trigger,
        TimeOfDayTicks: local.ticks,
        DayOfWeek: local.dayOfWeek ?? trigger.DayOfWeek,
      }
    }
    return { ...trigger }
  })
}

export function triggerSummary(trigger: ScheduleTrigger, tzOffsetMinutes: number): string {
  switch (trigger.Type) {
    case 'IntervalTrigger': {
      const ticks = trigger.IntervalTicks
      return ticks && ticks > 0 ? `每 ${Math.round((ticks / TICKS_PER_HOUR) * 100) / 100} 小时` : '按间隔'
    }
    case 'DailyTrigger': {
      const local = shiftTicksAndDay(trigger.TimeOfDayTicks ?? 0, undefined, tzOffsetMinutes)
      return `每天 ${timeOfDayValue(local.ticks)}`
    }
    case 'WeeklyTrigger': {
      const local = shiftTicksAndDay(trigger.TimeOfDayTicks ?? 0, trigger.DayOfWeek, tzOffsetMinutes)
      const day = DAYS_OF_WEEK.find(entry => entry.value === local.dayOfWeek)?.label || local.dayOfWeek || '每周'
      return `${day} ${timeOfDayValue(local.ticks)}`
    }
    case 'StartupTrigger': return '启动时'
    default: return trigger.Type
  }
}

/**
 * Validates local draft triggers and converts Daily/Weekly schedules back to
 * UTC ticks/weekday for the backend scheduler while preserving `MaxRuntimeTicks`.
 */
export function serializeScheduleTriggers(
  scheduleTriggers: DraftScheduleTrigger[],
  tzOffsetMinutes: number,
): ScheduleTrigger[] {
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
        return withPreservedMaxRuntime(trigger, {
          Type: 'IntervalTrigger',
          IntervalTicks: Math.round(hours * TICKS_PER_HOUR),
        })
      }
      case 'DailyTrigger': {
        const ticks = trigger.TimeOfDayTicks
        if (!Number.isInteger(ticks) || (ticks ?? -1) < 0 || (ticks ?? TICKS_PER_DAY) >= TICKS_PER_DAY) {
          throw new Error(`${position}时间无效`)
        }
        const utc = shiftTicksAndDay(ticks!, undefined, -tzOffsetMinutes)
        return withPreservedMaxRuntime(trigger, {
          Type: 'DailyTrigger',
          TimeOfDayTicks: utc.ticks,
        })
      }
      case 'WeeklyTrigger': {
        const ticks = trigger.TimeOfDayTicks
        if (!DAYS_OF_WEEK.some(day => day.value === trigger.DayOfWeek)) throw new Error(`${position}星期无效`)
        if (!Number.isInteger(ticks) || (ticks ?? -1) < 0 || (ticks ?? TICKS_PER_DAY) >= TICKS_PER_DAY) {
          throw new Error(`${position}时间无效`)
        }
        const utc = shiftTicksAndDay(ticks!, trigger.DayOfWeek, -tzOffsetMinutes)
        return withPreservedMaxRuntime(trigger, {
          Type: 'WeeklyTrigger',
          DayOfWeek: utc.dayOfWeek,
          TimeOfDayTicks: utc.ticks,
        })
      }
      case 'StartupTrigger':
        return withPreservedMaxRuntime(trigger, { Type: 'StartupTrigger' })
      default:
        throw new Error(`${position}类型不受支持`)
    }
  })
}
