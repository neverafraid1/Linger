//! Persistent scheduled-task definitions and execution state.

use chrono::{DateTime, Datelike, Duration, Utc};
use emby_core::error::AppResult;
use serde_json::{Value, json};
use sqlx::{FromRow, PgPool};

pub const REFRESH_LIBRARY_TASK_KEY: &str = "RefreshLibrary";
pub const INTRO_MARKERS_TASK_KEY: &str = "markers";
pub const REFRESH_CHAPTER_IMAGES_TASK_KEY: &str = "RefreshChapterImages";

const REFRESH_LIBRARY_TASK_ID: &str = "e5f76bba9f97427ebaa36e0467770001";
const INTRO_MARKERS_TASK_ID: &str = "e5f76bba9f97427ebaa36e0467770002";
const REFRESH_CHAPTER_IMAGES_TASK_ID: &str = "e5f76bba9f97427ebaa36e0467770003";
const TICKS_PER_DAY: i64 = 864_000_000_000;

#[derive(Debug, Clone, FromRow)]
pub struct ScheduledTaskRow {
    pub id: String,
    pub key: String,
    pub name: String,
    pub description: Option<String>,
    pub category: Option<String>,
    pub state: String,
    pub current_progress: Option<f32>,
    pub last_execution_result: Option<Value>,
    pub triggers: Value,
    pub is_hidden: bool,
    pub started_at: Option<DateTime<Utc>>,
    pub next_run_at: Option<DateTime<Utc>>,
}

struct BuiltinTask {
    id: &'static str,
    key: &'static str,
    name: &'static str,
    description: &'static str,
    category: &'static str,
    default_triggers: fn() -> Value,
}

const BUILTIN_TASKS: [BuiltinTask; 3] = [
    BuiltinTask {
        id: REFRESH_LIBRARY_TASK_ID,
        key: REFRESH_LIBRARY_TASK_KEY,
        name: "扫描媒体库",
        description: "扫描媒体库中的新增和已更新文件。",
        category: "媒体库",
        default_triggers: no_triggers,
    },
    BuiltinTask {
        id: INTRO_MARKERS_TASK_ID,
        key: INTRO_MARKERS_TASK_KEY,
        name: "检测剧集片头片尾",
        description: "为已启用的剧集检测片头和片尾的起止时间。",
        category: "媒体库",
        default_triggers: no_triggers,
    },
    BuiltinTask {
        id: REFRESH_CHAPTER_IMAGES_TASK_ID,
        key: REFRESH_CHAPTER_IMAGES_TASK_KEY,
        name: "提取视频预览缩略图",
        description: "为视频生成预览缩略图。",
        category: "媒体库",
        default_triggers: no_triggers,
    },
];

fn interval_triggers(interval_ticks: i64) -> Value {
    json!([{
        "Type": "IntervalTrigger",
        "IntervalTicks": interval_ticks,
    }])
}

fn no_triggers() -> Value {
    json!([])
}

fn builtin_task_triggers(task: &BuiltinTask) -> Value {
    (task.default_triggers)()
}

pub async fn ensure_builtin_tasks(pool: &PgPool) -> AppResult<()> {
    for task in BUILTIN_TASKS {
        sqlx::query(
            r#"INSERT INTO scheduled_tasks
                (id, key, name, description, category, is_hidden, triggers)
               VALUES ($1, $2, $3, $4, $5, FALSE, $6)
               ON CONFLICT (id) DO UPDATE
               SET name = EXCLUDED.name,
                   description = EXCLUDED.description,
                   category = EXCLUDED.category"#,
        )
        .bind(task.id)
        .bind(task.key)
        .bind(task.name)
        .bind(task.description)
        .bind(task.category)
        .bind(builtin_task_triggers(&task))
        .execute(pool)
        .await?;
    }
    // Keep the three media-processing tasks opt-in.  Upgrade only the exact
    // schedules that older Linger versions created by default; user-defined
    // schedules are left intact.
    for (key, legacy_default) in [
        (INTRO_MARKERS_TASK_KEY, interval_triggers(864_000_000_000)),
        (REFRESH_LIBRARY_TASK_KEY, interval_triggers(432_000_000_000)),
        (
            REFRESH_CHAPTER_IMAGES_TASK_KEY,
            json!([{
                "Type": "DailyTrigger",
                "TimeOfDayTicks": 72_000_000_000i64,
                "MaxRuntimeTicks": 144_000_000_000i64,
            }]),
        ),
    ] {
        sqlx::query(
            r#"UPDATE scheduled_tasks
               SET triggers = '[]'::jsonb, next_run_at = NULL
               WHERE key = $1 AND triggers = $2"#,
        )
        .bind(key)
        .bind(legacy_default)
        .execute(pool)
        .await?;
    }
    Ok(())
}

pub async fn list(
    pool: &PgPool,
    is_hidden: Option<bool>,
    is_enabled: Option<bool>,
) -> AppResult<Vec<ScheduledTaskRow>> {
    // A missing trigger means that a task is not scheduled, not that it is
    // disabled. Emby still includes those tasks for IsEnabled=true (for
    // example, Detect Episode Intros); Linger currently has no disabled task
    // state, so only an explicit false excludes the built-in tasks.
    let include_enabled_tasks = is_enabled_filter_includes_builtin_tasks(is_enabled);
    let rows = sqlx::query_as(
        r#"SELECT id, key, name, description, category, state, current_progress,
                  last_execution_result, triggers, is_hidden, started_at, next_run_at
           FROM scheduled_tasks
           WHERE ($1::BOOLEAN IS NULL OR is_hidden = $1)
             AND $2::BOOLEAN
           ORDER BY name, id"#,
    )
    .bind(is_hidden)
    .bind(include_enabled_tasks)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

fn is_enabled_filter_includes_builtin_tasks(is_enabled: Option<bool>) -> bool {
    is_enabled != Some(false)
}

pub async fn get_by_id(pool: &PgPool, id: &str) -> AppResult<Option<ScheduledTaskRow>> {
    let row = sqlx::query_as(
        r#"SELECT id, key, name, description, category, state, current_progress,
                  last_execution_result, triggers, is_hidden, started_at, next_run_at
           FROM scheduled_tasks WHERE id = $1"#,
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub async fn get_by_key(pool: &PgPool, key: &str) -> AppResult<Option<ScheduledTaskRow>> {
    let row = sqlx::query_as(
        r#"SELECT id, key, name, description, category, state, current_progress,
                  last_execution_result, triggers, is_hidden, started_at, next_run_at
           FROM scheduled_tasks WHERE key = $1"#,
    )
    .bind(key)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub enum StartTaskResult {
    Started,
    NotFound,
    NotIdle,
}

pub async fn start(pool: &PgPool, id: &str) -> AppResult<StartTaskResult> {
    let Some(task) = get_by_id(pool, id).await? else {
        return Ok(StartTaskResult::NotFound);
    };
    if task.state != "Idle" {
        return Ok(StartTaskResult::NotIdle);
    }
    let updated = sqlx::query(
        r#"UPDATE scheduled_tasks
           SET state = 'Running', current_progress = 0, started_at = NOW(), next_run_at = NULL
           WHERE id = $1 AND state = 'Idle'"#,
    )
    .bind(id)
    .execute(pool)
    .await?;
    Ok(if updated.rows_affected() == 1 {
        StartTaskResult::Started
    } else {
        StartTaskResult::NotIdle
    })
}

pub enum CancelTaskResult {
    CancelRequested(String),
    NotFound,
    NotRunning,
}

pub async fn request_cancel(pool: &PgPool, id: &str) -> AppResult<CancelTaskResult> {
    let Some(task) = get_by_id(pool, id).await? else {
        return Ok(CancelTaskResult::NotFound);
    };
    if task.state != "Running" {
        return Ok(CancelTaskResult::NotRunning);
    }
    sqlx::query(
        "UPDATE scheduled_tasks SET state = 'Cancelling' WHERE id = $1 AND state = 'Running'",
    )
    .bind(id)
    .execute(pool)
    .await?;
    Ok(CancelTaskResult::CancelRequested(task.key))
}

pub fn validate_triggers(triggers: &Value) -> Result<(), String> {
    let Some(entries) = triggers.as_array() else {
        return Err("Task triggers must be a JSON array.".into());
    };
    for trigger in entries {
        let Some(kind) = trigger.get("Type").and_then(Value::as_str) else {
            return Err("Each task trigger must provide Type.".into());
        };
        validate_max_runtime(trigger)?;
        match kind {
            "IntervalTrigger" => {
                let Some(ticks) = trigger.get("IntervalTicks").and_then(Value::as_i64) else {
                    return Err("IntervalTrigger requires a positive IntervalTicks value.".into());
                };
                if ticks <= 0 || ticks.checked_mul(100).is_none() {
                    return Err("IntervalTicks is outside Linger's supported range.".into());
                }
            }
            "DailyTrigger" => validate_time_of_day(trigger)?,
            "WeeklyTrigger" => {
                validate_time_of_day(trigger)?;
                if trigger
                    .get("DayOfWeek")
                    .and_then(Value::as_str)
                    .and_then(day_of_week)
                    .is_none()
                {
                    return Err("WeeklyTrigger requires a valid DayOfWeek value.".into());
                }
            }
            "StartupTrigger" => {}
            _ => {
                return Err(format!(
                    "Task trigger type {kind} is not supported by Linger."
                ));
            }
        }
    }
    Ok(())
}

fn validate_max_runtime(trigger: &Value) -> Result<(), String> {
    let Some(value) = trigger.get("MaxRuntimeTicks") else {
        return Ok(());
    };
    if value.is_null() {
        return Ok(());
    }
    let Some(ticks) = value.as_i64() else {
        return Err("MaxRuntimeTicks must be a positive integer or null.".into());
    };
    if ticks <= 0 || ticks.checked_mul(100).is_none() {
        return Err("MaxRuntimeTicks is outside Linger's supported range.".into());
    }
    Ok(())
}

fn validate_time_of_day(trigger: &Value) -> Result<(), String> {
    let Some(ticks) = trigger.get("TimeOfDayTicks").and_then(Value::as_i64) else {
        return Err("DailyTrigger requires a TimeOfDayTicks value.".into());
    };
    if !(0..TICKS_PER_DAY).contains(&ticks) {
        return Err("TimeOfDayTicks must be within a single day.".into());
    }
    Ok(())
}

fn day_of_week(value: &str) -> Option<u32> {
    match value {
        "Sunday" => Some(0),
        "Monday" => Some(1),
        "Tuesday" => Some(2),
        "Wednesday" => Some(3),
        "Thursday" => Some(4),
        "Friday" => Some(5),
        "Saturday" => Some(6),
        _ => None,
    }
}

fn ticks_to_duration(ticks: i64) -> Option<Duration> {
    ticks.checked_mul(100).map(Duration::nanoseconds)
}

fn next_time_of_day(from: DateTime<Utc>, ticks: i64) -> Option<DateTime<Utc>> {
    let time = ticks_to_duration(ticks)?;
    let midnight = from.date_naive().and_hms_opt(0, 0, 0)?;
    let candidate = DateTime::from_naive_utc_and_offset(midnight.checked_add_signed(time)?, Utc);
    if candidate > from {
        Some(candidate)
    } else {
        Some(candidate + Duration::days(1))
    }
}

fn next_weekly_time(from: DateTime<Utc>, ticks: i64, target_day: u32) -> Option<DateTime<Utc>> {
    let current_day = from.weekday().num_days_from_sunday();
    let days_until = (target_day + 7 - current_day) % 7;
    let date = from
        .date_naive()
        .checked_add_signed(Duration::days(i64::from(days_until)))?;
    let time = ticks_to_duration(ticks)?;
    let midnight = date.and_hms_opt(0, 0, 0)?;
    let candidate = DateTime::from_naive_utc_and_offset(midnight.checked_add_signed(time)?, Utc);
    if candidate > from {
        Some(candidate)
    } else {
        Some(candidate + Duration::days(7))
    }
}

fn has_startup_trigger(triggers: &Value) -> bool {
    triggers.as_array().is_some_and(|entries| {
        entries
            .iter()
            .any(|trigger| trigger.get("Type").and_then(Value::as_str) == Some("StartupTrigger"))
    })
}

fn next_run_after(triggers: &Value, from: DateTime<Utc>) -> Option<DateTime<Utc>> {
    triggers
        .as_array()?
        .iter()
        .filter_map(
            |trigger| match trigger.get("Type").and_then(Value::as_str) {
                Some("IntervalTrigger") => trigger
                    .get("IntervalTicks")
                    .and_then(Value::as_i64)
                    .and_then(ticks_to_duration)
                    .and_then(|duration| from.checked_add_signed(duration)),
                Some("DailyTrigger") => trigger
                    .get("TimeOfDayTicks")
                    .and_then(Value::as_i64)
                    .and_then(|ticks| next_time_of_day(from, ticks)),
                Some("WeeklyTrigger") => trigger
                    .get("TimeOfDayTicks")
                    .and_then(Value::as_i64)
                    .zip(
                        trigger
                            .get("DayOfWeek")
                            .and_then(Value::as_str)
                            .and_then(day_of_week),
                    )
                    .and_then(|(ticks, day)| next_weekly_time(from, ticks, day)),
                _ => None,
            },
        )
        .min()
}

pub async fn set_triggers(pool: &PgPool, id: &str, triggers: Value) -> AppResult<bool> {
    let next_run_at = next_run_after(&triggers, Utc::now());
    let updated =
        sqlx::query("UPDATE scheduled_tasks SET triggers = $2, next_run_at = $3 WHERE id = $1")
            .bind(id)
            .bind(triggers)
            .bind(next_run_at)
            .execute(pool)
            .await?;
    Ok(updated.rows_affected() == 1)
}

pub async fn initialize_next_runs(pool: &PgPool) -> AppResult<()> {
    for task in list(pool, None, None).await? {
        if task.state != "Idle" {
            continue;
        }
        let next_run_at = if has_startup_trigger(&task.triggers) {
            Some(Utc::now())
        } else if task.next_run_at.is_none() {
            next_run_after(&task.triggers, Utc::now())
        } else {
            None
        };
        let Some(next_run_at) = next_run_at else {
            continue;
        };
        sqlx::query("UPDATE scheduled_tasks SET next_run_at = $2 WHERE id = $1 AND state = 'Idle'")
            .bind(task.id)
            .bind(next_run_at)
            .execute(pool)
            .await?;
    }
    Ok(())
}

/// A process restart cannot resume an in-memory scanner or marker detector.
/// Preserve that fact in task history instead of leaving a stale Running state.
pub async fn recover_interrupted_tasks(pool: &PgPool) -> AppResult<()> {
    for task in list(pool, None, None).await? {
        if task.state != "Running" && task.state != "Cancelling" {
            continue;
        }
        let end_time = Utc::now();
        let result = json!({
            "StartTimeUtc": task.started_at.unwrap_or(end_time),
            "EndTimeUtc": end_time,
            "Status": "Aborted",
            "Name": task.name,
            "Key": task.key,
            "Id": task.id,
            "ErrorMessage": "The server restarted before this task completed.",
        });
        let next_run_at = next_run_after(&task.triggers, end_time);
        sqlx::query(
            r#"UPDATE scheduled_tasks
               SET state = 'Idle', current_progress = NULL, started_at = NULL,
                   last_execution_result = $2, next_run_at = $3
               WHERE id = $1 AND state IN ('Running', 'Cancelling')"#,
        )
        .bind(task.id)
        .bind(result)
        .bind(next_run_at)
        .execute(pool)
        .await?;
    }
    Ok(())
}

pub async fn take_due_tasks(pool: &PgPool) -> AppResult<Vec<ScheduledTaskRow>> {
    let due: Vec<ScheduledTaskRow> = sqlx::query_as(
        r#"SELECT id, key, name, description, category, state, current_progress,
                  last_execution_result, triggers, is_hidden, started_at, next_run_at
           FROM scheduled_tasks
           WHERE state = 'Idle' AND next_run_at <= NOW()
           ORDER BY next_run_at, id"#,
    )
    .fetch_all(pool)
    .await?;

    let mut started = Vec::new();
    for mut task in due {
        let update = sqlx::query(
            r#"UPDATE scheduled_tasks
               SET state = 'Running', current_progress = 0, started_at = NOW(), next_run_at = NULL
               WHERE id = $1 AND state = 'Idle' AND next_run_at <= NOW()"#,
        )
        .bind(&task.id)
        .execute(pool)
        .await?;
        if update.rows_affected() == 1 {
            task.state = "Running".into();
            task.current_progress = Some(0.0);
            task.started_at = Some(Utc::now());
            task.next_run_at = None;
            started.push(task);
        }
    }
    Ok(started)
}

/// Returns seconds until the earliest idle scheduled task becomes due according
/// to PostgreSQL's own clock, avoiding host/database clock-skew spin loops.
pub async fn next_due_delay_secs(pool: &PgPool) -> AppResult<Option<f64>> {
    let delay_secs = sqlx::query_scalar::<_, Option<f64>>(
        r#"SELECT EXTRACT(EPOCH FROM (MIN(next_run_at) - NOW()))::double precision
           FROM scheduled_tasks
           WHERE state = 'Idle' AND next_run_at IS NOT NULL"#,
    )
    .fetch_one(pool)
    .await?;
    Ok(delay_secs)
}

pub async fn is_cancelling(pool: &PgPool, key: &str) -> AppResult<bool> {
    Ok(get_by_key(pool, key)
        .await?
        .is_some_and(|task| task.state == "Cancelling"))
}

pub async fn set_progress_by_key(pool: &PgPool, key: &str, progress: f32) -> AppResult<()> {
    sqlx::query(
        "UPDATE scheduled_tasks SET current_progress = $2 WHERE key = $1 AND state IN ('Running', 'Cancelling')",
    )
    .bind(key)
    .bind(progress.clamp(0.0, 100.0))
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn finish_by_key(pool: &PgPool, key: &str, error: Option<&str>) -> AppResult<()> {
    let mut tx = pool.begin().await?;
    let Some(task) = sqlx::query_as::<_, ScheduledTaskRow>(
        r#"SELECT id, key, name, description, category, state, current_progress,
                  last_execution_result, triggers, is_hidden, started_at, next_run_at
           FROM scheduled_tasks
           WHERE key = $1
           FOR UPDATE"#,
    )
    .bind(key)
    .fetch_optional(&mut *tx)
    .await?
    else {
        tx.rollback().await?;
        return Ok(());
    };
    if task.state != "Running" && task.state != "Cancelling" {
        tx.rollback().await?;
        return Ok(());
    }

    let end_time = Utc::now();
    let cancelled = task.state == "Cancelling";
    let status = if cancelled {
        "Cancelled"
    } else if error.is_some() {
        "Failed"
    } else {
        "Completed"
    };
    let mut result = json!({
        "StartTimeUtc": task.started_at.unwrap_or(end_time),
        "EndTimeUtc": end_time,
        "Status": status,
        "Name": task.name,
        "Key": task.key,
        "Id": task.id,
    });
    if let Some(error_message) = error.filter(|_| !cancelled) {
        result["ErrorMessage"] = json!(error_message);
    }
    let next_run_at = next_run_after(&task.triggers, end_time);
    sqlx::query(
        r#"UPDATE scheduled_tasks
           SET state = 'Idle', current_progress = NULL, started_at = NULL,
               last_execution_result = $2, next_run_at = $3
           WHERE id = $1"#,
    )
    .bind(task.id)
    .bind(result)
    .bind(next_run_at)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_empty_or_interval_triggers() {
        assert!(validate_triggers(&json!([])).is_ok());
        assert!(validate_triggers(&interval_triggers(100)).is_ok());
    }

    #[test]
    fn accepts_the_schedulable_trigger_shapes_used_by_emby() {
        assert!(validate_triggers(&json!([{"Type": "StartupTrigger"}])).is_ok());
        assert!(
            validate_triggers(&json!([
                {"Type": "DailyTrigger", "TimeOfDayTicks": 72_000_000_000i64}
            ]))
            .is_ok()
        );
        assert!(
            validate_triggers(&json!([
                {
                    "Type": "WeeklyTrigger",
                    "TimeOfDayTicks": 108_000_000_000i64,
                    "DayOfWeek": "Sunday"
                }
            ]))
            .is_ok()
        );
    }

    #[test]
    fn rejects_invalid_trigger_shapes() {
        assert!(validate_triggers(&json!({})).is_err());
        assert!(validate_triggers(&json!([{"Type": "DailyTrigger"}])).is_err());
        assert!(
            validate_triggers(&json!([{"Type": "IntervalTrigger", "IntervalTicks": 0}])).is_err()
        );
        assert!(
            validate_triggers(&json!([
                {"Type": "DailyTrigger", "TimeOfDayTicks": 0, "MaxRuntimeTicks": 0}
            ]))
            .is_err()
        );
        assert!(
            validate_triggers(&json!([
                {"Type": "DailyTrigger", "TimeOfDayTicks": 0, "MaxRuntimeTicks": "one hour"}
            ]))
            .is_err()
        );
    }

    #[test]
    fn accepts_emby_task_time_limits() {
        assert!(
            validate_triggers(&json!([{
                "Type": "DailyTrigger",
                "TimeOfDayTicks": 72_000_000_000i64,
                "MaxRuntimeTicks": 144_000_000_000i64,
            }]))
            .is_ok()
        );
        assert!(
            validate_triggers(&json!([
                {"Type": "DailyTrigger", "TimeOfDayTicks": 0, "MaxRuntimeTicks": null}
            ]))
            .is_ok()
        );
    }

    #[test]
    fn builtin_media_tasks_are_disabled_by_default_and_localized() {
        let marker = BUILTIN_TASKS
            .iter()
            .find(|task| task.key == INTRO_MARKERS_TASK_KEY)
            .expect("marker task exists");
        let refresh = BUILTIN_TASKS
            .iter()
            .find(|task| task.key == REFRESH_LIBRARY_TASK_KEY)
            .expect("library refresh task exists");
        let previews = BUILTIN_TASKS
            .iter()
            .find(|task| task.key == REFRESH_CHAPTER_IMAGES_TASK_KEY)
            .expect("preview task exists");

        assert_eq!(marker.name, "检测剧集片头片尾");
        assert_eq!(refresh.name, "扫描媒体库");
        assert_eq!(previews.name, "提取视频预览缩略图");
        assert_eq!(builtin_task_triggers(marker), json!([]));
        assert_eq!(builtin_task_triggers(refresh), json!([]));
        assert_eq!(builtin_task_triggers(previews), json!([]));
    }

    #[test]
    fn enabled_filter_does_not_treat_missing_triggers_as_disabled() {
        assert!(is_enabled_filter_includes_builtin_tasks(None));
        assert!(is_enabled_filter_includes_builtin_tasks(Some(true)));
        assert!(!is_enabled_filter_includes_builtin_tasks(Some(false)));
    }

    #[test]
    fn computes_daily_weekly_and_interval_next_runs() {
        let from = "2026-07-29T01:30:00Z"
            .parse::<DateTime<Utc>>()
            .expect("valid test timestamp");
        let daily = next_run_after(
            &json!([{"Type": "DailyTrigger", "TimeOfDayTicks": 72_000_000_000i64}]),
            from,
        )
        .expect("daily trigger has a next run");
        assert_eq!(daily.to_rfc3339(), "2026-07-29T02:00:00+00:00");

        let weekly = next_run_after(
            &json!([
                {
                    "Type": "WeeklyTrigger",
                    "TimeOfDayTicks": 108_000_000_000i64,
                    "DayOfWeek": "Sunday"
                }
            ]),
            from,
        )
        .expect("weekly trigger has a next run");
        assert_eq!(weekly.to_rfc3339(), "2026-08-02T03:00:00+00:00");

        let startup_only = json!([{"Type": "StartupTrigger"}]);
        assert!(has_startup_trigger(&startup_only));
        assert_eq!(next_run_after(&startup_only, from), None);
    }
}
