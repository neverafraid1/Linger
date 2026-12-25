//! Persistent scheduled-task definitions and execution state.

use chrono::{DateTime, Datelike, Duration, Utc};
use emby_core::error::{AppError, AppResult};
use emby_core::state::{AppState, FsEvent, FsEventKind};
use serde_json::{Value, json};
use sqlx::{FromRow, PgPool, Postgres, Transaction};
use tokio::sync::{mpsc, watch};

pub const REFRESH_LIBRARY_TASK_KEY: &str = "RefreshLibrary";
pub const INTRO_MARKERS_TASK_KEY: &str = "markers";
pub const REFRESH_CHAPTER_IMAGES_TASK_KEY: &str = "RefreshChapterImages";
pub const REFRESH_RECENT_EPISODES_TASK_KEY: &str = "RefreshRecentEpisodes";
pub const DUCKLOG_IMPORT_TASK_KEY: &str = "DuckLogImportPlaystates";
pub const DUCKLOG_EXPORT_TASK_KEY: &str = "DuckLogExportPlaystates";
pub const TRAKT_IMPORT_TASK_KEY: &str = "TraktImportPlaystates";
pub const TRAKT_EXPORT_TASK_KEY: &str = "TraktExportPlaystates";
pub const CLEAN_PLAYBACK_REPORTING_TASK_KEY: &str = "CleanPlaybackReportingHistory";
pub const REFRESH_EXTERNAL_LISTS_TASK_KEY: &str = "RefreshExternalLists";
pub const REFRESH_LIBRARY_COVERS_TASK_KEY: &str = "RefreshLibraryCovers";

const REFRESH_LIBRARY_TASK_ID: &str = "e5f76bba9f97427ebaa36e0467770001";
const INTRO_MARKERS_TASK_ID: &str = "e5f76bba9f97427ebaa36e0467770002";
const REFRESH_CHAPTER_IMAGES_TASK_ID: &str = "e5f76bba9f97427ebaa36e0467770003";
pub const REFRESH_RECENT_EPISODES_TASK_ID: &str = "e5f76bba9f97427ebaa36e0467770004";
const DUCKLOG_IMPORT_TASK_ID: &str = "e5f76bba9f97427ebaa36e0467770005";
const DUCKLOG_EXPORT_TASK_ID: &str = "e5f76bba9f97427ebaa36e0467770006";
const TRAKT_IMPORT_TASK_ID: &str = "e5f76bba9f97427ebaa36e0467770007";
const TRAKT_EXPORT_TASK_ID: &str = "e5f76bba9f97427ebaa36e0467770008";
const CLEAN_PLAYBACK_REPORTING_TASK_ID: &str = "e5f76bba9f97427ebaa36e0467770009";
const REFRESH_EXTERNAL_LISTS_TASK_ID: &str = "e5f76bba9f97427ebaa36e0467770010";
const REFRESH_LIBRARY_COVERS_TASK_ID: &str = "e5f76bba9f97427ebaa36e0467770011";
const CATCH_UP_DEFAULT_INTERVAL_TICKS: i64 = 432_000_000_000; // 12 hours
const TICKS_PER_HOUR: i64 = 36_000_000_000;
const TICKS_PER_DAY: i64 = 864_000_000_000;

const TASK_SELECT_COLS: &str = "id, key, name, description, category, state, current_progress, \
    last_execution_result, triggers, is_hidden, started_at, next_run_at";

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

const BUILTIN_TASKS: [BuiltinTask; 11] = [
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
    BuiltinTask {
        id: REFRESH_RECENT_EPISODES_TASK_ID,
        key: REFRESH_RECENT_EPISODES_TASK_KEY,
        name: "追更元数据刷新",
        description: "为近期入库或播出的连载剧集自动补全缺失标题、简介与单集封面。",
        category: "媒体库",
        default_triggers: no_triggers,
    },
    BuiltinTask {
        id: DUCKLOG_IMPORT_TASK_ID,
        key: DUCKLOG_IMPORT_TASK_KEY,
        name: "从 DuckLog 导入观看状态",
        description: "从已连接的 DuckLog 账号增量导入已看记录与续播进度。",
        category: "DuckLog",
        default_triggers: no_triggers,
    },
    BuiltinTask {
        id: DUCKLOG_EXPORT_TASK_ID,
        key: DUCKLOG_EXPORT_TASK_KEY,
        name: "导出观看状态到 DuckLog",
        description: "将本地新增已看记录差异同步到已连接的 DuckLog 账号。",
        category: "DuckLog",
        default_triggers: no_triggers,
    },
    BuiltinTask {
        id: TRAKT_IMPORT_TASK_ID,
        key: TRAKT_IMPORT_TASK_KEY,
        name: "从 Trakt 导入观看状态",
        description: "从已连接的 Trakt 账号增量导入已看记录与续播进度。",
        category: "Trakt",
        default_triggers: no_triggers,
    },
    BuiltinTask {
        id: TRAKT_EXPORT_TASK_ID,
        key: TRAKT_EXPORT_TASK_KEY,
        name: "导出观看状态到 Trakt",
        description: "将本地新增已看记录与片库 Collection 差异同步到已连接的 Trakt 账号。",
        category: "Trakt",
        default_triggers: no_triggers,
    },
    BuiltinTask {
        id: CLEAN_PLAYBACK_REPORTING_TASK_ID,
        key: CLEAN_PLAYBACK_REPORTING_TASK_KEY,
        name: "清理过期播放统计记录",
        description: "按配置的保留天数自动清理过期的播放统计明细记录。",
        category: "播放统计",
        default_triggers: daily_triggers,
    },
    BuiltinTask {
        id: REFRESH_EXTERNAL_LISTS_TASK_ID,
        key: REFRESH_EXTERNAL_LISTS_TASK_KEY,
        name: "同步外部榜单",
        description: "按配置周期自动拉取 MDBList 与 TMDB 外部榜单并同步关联虚拟库或合集。",
        category: "媒体库",
        default_triggers: hourly_triggers,
    },
    BuiltinTask {
        id: REFRESH_LIBRARY_COVERS_TASK_ID,
        key: REFRESH_LIBRARY_COVERS_TASK_KEY,
        name: "刷新媒体库与合集封面",
        description: "为未排除的媒体库和合集重新生成静态艺术封面（自动跳过手动上传的封面）。",
        category: "媒体库",
        default_triggers: no_triggers,
    },
];

fn hourly_triggers() -> Value {
    interval_triggers(TICKS_PER_HOUR)
}

fn daily_triggers() -> Value {
    interval_triggers(TICKS_PER_DAY)
}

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
    let mut tx = pool.begin().await?;
    ensure_builtin_tasks_tx(&mut tx).await?;
    tx.commit().await?;
    Ok(())
}

pub async fn ensure_builtin_tasks_tx(tx: &mut Transaction<'_, Postgres>) -> AppResult<()> {
    for task in BUILTIN_TASKS {
        sqlx::query(
            r#"INSERT INTO scheduled_tasks
                (id, key, name, description, category, is_hidden, triggers)
               VALUES ($1, $2, $3, $4, $5, FALSE, $6)
               ON CONFLICT (id) DO UPDATE
               SET key = EXCLUDED.key,
                   name = EXCLUDED.name,
                   description = EXCLUDED.description,
                   category = EXCLUDED.category"#,
        )
        .bind(task.id)
        .bind(task.key)
        .bind(task.name)
        .bind(task.description)
        .bind(task.category)
        .bind(builtin_task_triggers(&task))
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

/// Synchronize the managed 12-hour interval trigger for `RefreshRecentEpisodes`
/// when toggled from Media Enhancements, without overwriting user-defined
/// custom schedules configured in Scheduled Tasks.
pub async fn sync_catch_up_default_trigger_tx(
    tx: &mut Transaction<'_, Postgres>,
    enabled: bool,
) -> AppResult<()> {
    ensure_builtin_tasks_tx(tx).await?;
    let managed_default = interval_triggers(CATCH_UP_DEFAULT_INTERVAL_TICKS);
    if enabled {
        let next_run_at = next_run_after(&managed_default, Utc::now());
        sqlx::query(
            r#"UPDATE scheduled_tasks
               SET triggers = $2,
                   next_run_at = CASE WHEN state = 'Idle' THEN $3 ELSE next_run_at END
               WHERE id = $1 AND triggers = '[]'::jsonb"#,
        )
        .bind(REFRESH_RECENT_EPISODES_TASK_ID)
        .bind(&managed_default)
        .bind(next_run_at)
        .execute(&mut **tx)
        .await?;
    } else {
        sqlx::query(
            r#"UPDATE scheduled_tasks
               SET triggers = '[]'::jsonb,
                   next_run_at = NULL
               WHERE id = $1 AND triggers = $2"#,
        )
        .bind(REFRESH_RECENT_EPISODES_TASK_ID)
        .bind(&managed_default)
        .execute(&mut **tx)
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
    // example, Detect Episode Intros); Linlang currently has no disabled task
    // state, so only an explicit false excludes the built-in tasks.
    let include_enabled_tasks = is_enabled_filter_includes_builtin_tasks(is_enabled);
    let rows = sqlx::query_as(trusted_sql!(
        r#"SELECT {TASK_SELECT_COLS}
           FROM scheduled_tasks
           WHERE ($1::BOOLEAN IS NULL OR is_hidden = $1)
             AND $2::BOOLEAN
           ORDER BY name, id"#
    ))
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
    let row = sqlx::query_as(trusted_sql!(
        r#"SELECT {TASK_SELECT_COLS}
           FROM scheduled_tasks WHERE id = $1"#
    ))
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub async fn get_by_key(pool: &PgPool, key: &str) -> AppResult<Option<ScheduledTaskRow>> {
    let row = sqlx::query_as(trusted_sql!(
        r#"SELECT {TASK_SELECT_COLS}
           FROM scheduled_tasks WHERE key = $1"#
    ))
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

enum StartTaskKeyResult {
    Started(String),
    NotFound,
    NotIdle,
}

async fn start_returning_key(pool: &PgPool, id: &str) -> AppResult<StartTaskKeyResult> {
    if let Some(key) = sqlx::query_scalar::<_, String>(
        r#"UPDATE scheduled_tasks
           SET state = 'Running', current_progress = 0, started_at = NOW(), next_run_at = NULL
           WHERE id = $1 AND state = 'Idle'
           RETURNING key"#,
    )
    .bind(id)
    .fetch_optional(pool)
    .await?
    {
        return Ok(StartTaskKeyResult::Started(key));
    }
    let exists =
        sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM scheduled_tasks WHERE id = $1)")
            .bind(id)
            .fetch_one(pool)
            .await?;
    Ok(if exists {
        StartTaskKeyResult::NotIdle
    } else {
        StartTaskKeyResult::NotFound
    })
}

async fn reserve_task_slot<'a>(
    state: &'a AppState,
    shutdown: &mut watch::Receiver<bool>,
) -> AppResult<Option<mpsc::Permit<'a, FsEvent>>> {
    tokio::select! {
        biased;
        _ = shutdown.wait_for(|&stopping| stopping) => Ok(None),
        permit = state.fs_event_tx.reserve() => permit.map(Some).map_err(|_| {
            AppError::InternalError("Scheduled task worker is unavailable".into())
        }),
    }
}

// No suspension point between a successful claim and publishing its event.
fn enqueue_claimed_task(state: &AppState, key: String, permit: mpsc::Permit<'_, FsEvent>) {
    state.track_claimed_task(&key);
    permit.send(FsEvent {
        library_id: None,
        path: std::path::PathBuf::from("/"),
        kind: FsEventKind::RunScheduledTask { key },
    });
}

/// Wait for queue capacity before a manual start can change the task state.
pub async fn dispatch_by_id(state: &AppState, id: &str) -> AppResult<StartTaskResult> {
    let mut shutdown = state.subscribe_job_shutdown();
    let stopping = || AppError::ServiceUnavailable("Server is shutting down".into());
    let permit = reserve_task_slot(state, &mut shutdown)
        .await?
        .ok_or_else(stopping)?;
    ensure_builtin_tasks(&state.db).await?;
    // Cover the claim query until enqueue installs the per-key guard.
    let _claiming = state.track_active_job();
    if *shutdown.borrow() {
        return Err(stopping());
    }
    let key = match start_returning_key(&state.db, id).await? {
        StartTaskKeyResult::Started(key) => key,
        StartTaskKeyResult::NotFound => return Ok(StartTaskResult::NotFound),
        StartTaskKeyResult::NotIdle => return Ok(StartTaskResult::NotIdle),
    };
    enqueue_claimed_task(state, key, permit);
    Ok(StartTaskResult::Started)
}

pub enum CancelTaskResult {
    CancelRequested(String),
    NotFound,
    NotRunning,
}

pub async fn request_cancel(pool: &PgPool, id: &str) -> AppResult<CancelTaskResult> {
    if let Some(key) = sqlx::query_scalar::<_, String>(
        "UPDATE scheduled_tasks SET state = 'Cancelling' WHERE id = $1 AND state = 'Running' RETURNING key",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?
    {
        return Ok(CancelTaskResult::CancelRequested(key));
    }
    let exists: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM scheduled_tasks WHERE id = $1)")
            .bind(id)
            .fetch_one(pool)
            .await?;
    if exists {
        Ok(CancelTaskResult::NotRunning)
    } else {
        Ok(CancelTaskResult::NotFound)
    }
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
                    return Err("IntervalTicks is outside Linlang's supported range.".into());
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
                    "Task trigger type {kind} is not supported by Linlang."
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
        return Err("MaxRuntimeTicks is outside Linlang's supported range.".into());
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
            "Status": "Cancelled",
            "Name": task.name,
            "Key": task.key,
            "Id": task.id,
            "ErrorMessage": "SERVER_SHUTDOWN: The server restarted before this task completed.",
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

/// Claim at most one batch of due tasks, with a reserved slot for every row.
pub async fn dispatch_due_tasks(
    state: &AppState,
    shutdown: &mut watch::Receiver<bool>,
) -> AppResult<()> {
    let Some(first) = reserve_task_slot(state, shutdown).await? else {
        return Ok(());
    };
    // Never wait for additional capacity while holding a slot. The next
    // scheduler pass picks up any remaining due rows.
    let mut permits = vec![first];
    while permits.len() < BUILTIN_TASKS.len()
        && let Ok(permit) = state.fs_event_tx.try_reserve()
    {
        permits.push(permit);
    }
    let _claiming = state.track_active_job();
    let keys = take_due_tasks(&state.db, shutdown, permits.len() as i64).await?;
    for (key, permit) in keys.into_iter().zip(permits) {
        enqueue_claimed_task(state, key, permit);
    }
    Ok(())
}

async fn take_due_tasks(
    pool: &PgPool,
    shutdown: &mut watch::Receiver<bool>,
    limit: i64,
) -> AppResult<Vec<String>> {
    // Dropping an autocommit UPDATE could leave Running rows without their
    // returned keys. Allow shutdown to roll back only before COMMIT begins.
    let (tx, started) = tokio::select! {
        biased;
        _ = shutdown.wait_for(|&stopping| stopping) => return Ok(Vec::new()),
        result = claim_due_tasks(pool, limit) => result?,
    };
    tx.commit().await?;
    Ok(started)
}

async fn claim_due_tasks(
    pool: &PgPool,
    limit: i64,
) -> AppResult<(Transaction<'static, Postgres>, Vec<String>)> {
    let mut tx = pool.begin().await?;
    let started = sqlx::query_scalar(
        r#"WITH claimed AS (
               SELECT id
               FROM scheduled_tasks
               WHERE state = 'Idle' AND next_run_at <= NOW()
               ORDER BY next_run_at, id
               LIMIT $1
               FOR UPDATE SKIP LOCKED
           )
           UPDATE scheduled_tasks target
           SET state = 'Running', current_progress = 0, started_at = NOW(), next_run_at = NULL
           FROM claimed
           WHERE target.id = claimed.id
           RETURNING target.key"#,
    )
    .bind(limit)
    .fetch_all(&mut *tx)
    .await?;
    Ok((tx, started))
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskCompletionStatus {
    Completed,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone)]
pub struct TaskCompletion {
    pub id: String,
    pub key: String,
    pub name: String,
    pub status: TaskCompletionStatus,
    pub error_message: Option<String>,
}

pub async fn finish_by_key(
    pool: &PgPool,
    key: &str,
    error: Option<&str>,
) -> AppResult<Option<TaskCompletion>> {
    finish_task(pool, key, error, false).await
}

pub async fn finish_cancelled_by_key(
    pool: &PgPool,
    key: &str,
    error_message: Option<&str>,
) -> AppResult<Option<TaskCompletion>> {
    finish_task(pool, key, error_message, true).await
}

async fn finish_task(
    pool: &PgPool,
    key: &str,
    error: Option<&str>,
    force_cancel: bool,
) -> AppResult<Option<TaskCompletion>> {
    let mut tx = pool.begin().await?;
    let Some(task) = sqlx::query_as::<_, ScheduledTaskRow>(trusted_sql!(
        r#"SELECT {TASK_SELECT_COLS}
           FROM scheduled_tasks
           WHERE key = $1
           FOR UPDATE"#
    ))
    .bind(key)
    .fetch_optional(&mut *tx)
    .await?
    else {
        tx.rollback().await?;
        return Ok(None);
    };
    if task.state != "Running" && task.state != "Cancelling" {
        tx.rollback().await?;
        return Ok(None);
    }

    let end_time = Utc::now();
    let cancelled = force_cancel || task.state == "Cancelling";
    let (status, status_enum) = if cancelled {
        ("Cancelled", TaskCompletionStatus::Cancelled)
    } else if error.is_some() {
        ("Failed", TaskCompletionStatus::Failed)
    } else {
        ("Completed", TaskCompletionStatus::Completed)
    };
    // A regular completion racing a user cancel discards the worker error.
    let effective_error = error
        .filter(|_| force_cancel || !cancelled)
        .map(str::to_string);
    let mut result = json!({
        "StartTimeUtc": task.started_at.unwrap_or(end_time),
        "EndTimeUtc": end_time,
        "Status": status,
        "Name": task.name,
        "Key": task.key,
        "Id": task.id,
    });
    if let Some(error_message) = effective_error.as_deref() {
        result["ErrorMessage"] = json!(error_message);
    }
    let next_run_at = next_run_after(&task.triggers, end_time);
    sqlx::query(
        r#"UPDATE scheduled_tasks
           SET state = 'Idle', current_progress = NULL, started_at = NULL,
               last_execution_result = $2, next_run_at = $3
           WHERE id = $1"#,
    )
    .bind(&task.id)
    .bind(result)
    .bind(next_run_at)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Some(TaskCompletion {
        id: task.id,
        key: task.key,
        name: task.name,
        status: status_enum,
        error_message: effective_error,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn stopped_scheduler_skips_the_claim_query() -> AppResult<()> {
        let pool = PgPool::connect_lazy("postgres://localhost:1/unused")?;
        pool.close().await;
        let (_tx, mut shutdown) = tokio::sync::watch::channel(true);
        assert!(take_due_tasks(&pool, &mut shutdown, 1).await?.is_empty());
        Ok(())
    }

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

        let external_lists = BUILTIN_TASKS
            .iter()
            .find(|task| task.key == REFRESH_EXTERNAL_LISTS_TASK_KEY)
            .expect("external list sync task exists");
        assert_eq!(external_lists.name, "同步外部榜单");
        assert_eq!(external_lists.category, "媒体库");
        assert_eq!(
            builtin_task_triggers(external_lists),
            interval_triggers(TICKS_PER_HOUR)
        );

        let library_covers = BUILTIN_TASKS
            .iter()
            .find(|task| task.key == REFRESH_LIBRARY_COVERS_TASK_KEY)
            .expect("library covers refresh task exists");
        assert_eq!(library_covers.name, "刷新媒体库与合集封面");
        assert_eq!(library_covers.category, "媒体库");
        assert_eq!(builtin_task_triggers(library_covers), json!([]));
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
