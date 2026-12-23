import test from 'node:test'
import assert from 'node:assert/strict'
import {
  TICKS_PER_HOUR,
  openDraftTriggers,
  serializeScheduleTriggers,
  timeOfDayTicks,
  timeOfDayValue,
  triggerSummary,
} from '../src/pages/scheduledTasksLogic.js'

test('DailyTrigger converts between backend UTC ticks and local display/editor ticks', () => {
  // Backend stores 19:00 UTC -> in UTC+8 (+480 min) that is 03:00 local time.
  const utcTrigger = { Type: 'DailyTrigger', TimeOfDayTicks: 19 * TICKS_PER_HOUR }
  assert.equal(triggerSummary(utcTrigger, 480), '每天 03:00:00')

  const drafts = openDraftTriggers([utcTrigger], 480)
  assert.equal(timeOfDayValue(drafts[0].TimeOfDayTicks), '03:00:00')

  // Saving 03:00 local time in UTC+8 converts back to 19:00 UTC.
  const serialized = serializeScheduleTriggers(drafts, 480)
  assert.equal(serialized[0].TimeOfDayTicks, 19 * TICKS_PER_HOUR)
})

test('WeeklyTrigger shifts weekday across midnight when converting between UTC and local time', () => {
  // Backend stores Sunday 20:00 UTC -> in UTC+8 (+480 min) that is Monday 04:00 local time.
  const utcWeekly = {
    Type: 'WeeklyTrigger',
    DayOfWeek: 'Sunday',
    TimeOfDayTicks: 20 * TICKS_PER_HOUR,
  }
  assert.equal(triggerSummary(utcWeekly, 480), '星期一 04:00:00')

  const drafts = openDraftTriggers([utcWeekly], 480)
  assert.equal(drafts[0].DayOfWeek, 'Monday')
  assert.equal(timeOfDayValue(drafts[0].TimeOfDayTicks), '04:00:00')

  const serialized = serializeScheduleTriggers(drafts, 480)
  assert.equal(serialized[0].DayOfWeek, 'Sunday')
  assert.equal(serialized[0].TimeOfDayTicks, 20 * TICKS_PER_HOUR)

  // Negative UTC offset: UTC-5 (-300 min), Monday 02:00 UTC -> Sunday 21:00 local time.
  const utcMondayEarly = {
    Type: 'WeeklyTrigger',
    DayOfWeek: 'Monday',
    TimeOfDayTicks: 2 * TICKS_PER_HOUR,
  }
  assert.equal(triggerSummary(utcMondayEarly, -300), '星期日 21:00:00')
  const negDrafts = openDraftTriggers([utcMondayEarly], -300)
  assert.equal(negDrafts[0].DayOfWeek, 'Sunday')
  assert.equal(timeOfDayValue(negDrafts[0].TimeOfDayTicks), '21:00:00')
  const negSerialized = serializeScheduleTriggers(negDrafts, -300)
  assert.equal(negSerialized[0].DayOfWeek, 'Monday')
  assert.equal(negSerialized[0].TimeOfDayTicks, 2 * TICKS_PER_HOUR)
})

test('serializeScheduleTriggers preserves MaxRuntimeTicks across all trigger types', () => {
  const maxRuntime = 2 * TICKS_PER_HOUR
  const initial = [
    { Type: 'IntervalTrigger', IntervalTicks: 6 * TICKS_PER_HOUR, MaxRuntimeTicks: maxRuntime },
    { Type: 'DailyTrigger', TimeOfDayTicks: 18 * TICKS_PER_HOUR, MaxRuntimeTicks: maxRuntime },
    {
      Type: 'WeeklyTrigger',
      DayOfWeek: 'Wednesday',
      TimeOfDayTicks: 22 * TICKS_PER_HOUR,
      MaxRuntimeTicks: maxRuntime,
    },
    { Type: 'StartupTrigger', MaxRuntimeTicks: maxRuntime },
  ]
  const drafts = openDraftTriggers(initial, 480)
  const serialized = serializeScheduleTriggers(drafts, 480)
  for (let i = 0; i < initial.length; i += 1) {
    assert.equal(
      serialized[i].MaxRuntimeTicks,
      maxRuntime,
      `trigger ${initial[i].Type} must preserve MaxRuntimeTicks`,
    )
  }
})

test('timeOfDayTicks rejects malformed or out-of-range clock strings', () => {
  assert.equal(timeOfDayTicks('23:59:59'), (23 * 3600 + 59 * 60 + 59) * 10_000_000)
  assert.equal(timeOfDayTicks('08:30'), (8 * 3600 + 30 * 60) * 10_000_000)
  assert.equal(timeOfDayTicks('24:00:00'), null)
  assert.equal(timeOfDayTicks('12:60:00'), null)
  assert.equal(timeOfDayTicks('invalid'), null)
})
