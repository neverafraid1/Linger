//! PostgreSQL repository for Playback Reporting activity logs, exclusions,
//! Emby `/user_usage_stats/*` reports, Linlang admin analytics, and library
//! asset summaries.

use chrono::{DateTime, Datelike, Duration as ChronoDuration, Timelike, Utc};
use emby_core::error::{AppError, AppResult};
use futures_util::TryStreamExt;
use sqlx::{FromRow, PgPool, Postgres, QueryBuilder, Transaction};
use std::collections::BTreeMap;
use tokio::sync::watch;
use uuid::Uuid;

pub const MIN_TZ_OFFSET_MINS: i32 = -720;
pub const MAX_TZ_OFFSET_MINS: i32 = 840;

pub fn clamp_tz_offset_mins(mins: i32) -> i32 {
    mins.clamp(MIN_TZ_OFFSET_MINS, MAX_TZ_OFFSET_MINS)
}

pub fn uuid_to_raw(id: Uuid) -> String {
    id.simple().to_string()
}

pub fn normalize_user_id_raw(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Ok(uuid) = Uuid::parse_str(trimmed) {
        return uuid.simple().to_string();
    }
    trimmed.replace('-', "").to_ascii_lowercase()
}

/// Formats an item name according to Emby's PlaybackReporting convention:
/// Episodes use `"{SeriesName} - s{Season:02}e{Episode:02} - {EpisodeName}"`.
pub fn format_emby_item_name(
    item_type: &str,
    name: &str,
    series_name: Option<&str>,
    season_number: Option<i32>,
    episode_number: Option<i32>,
) -> String {
    if item_type == "Episode" {
        let series = series_name
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Unknown Series");
        let season = season_number.unwrap_or(0).max(0);
        let episode = episode_number.unwrap_or(0).max(0);
        format!("{series} - s{season:02}e{episode:02} - {name}")
    } else {
        name.to_string()
    }
}

#[derive(Debug, Clone)]
pub struct PlaybackItemContext {
    pub item_id: Uuid,
    pub item_public_id: String,
    pub entity_id: Uuid,
    pub series_id: Option<Uuid>,
    pub series_name: Option<String>,
    pub item_type: String,
    pub item_name: String,
    pub season_number: Option<i32>,
    pub episode_number: Option<i32>,
    pub user_exists: bool,
    pub user_name: Option<String>,
    pub session_client_name: Option<String>,
    pub session_device_name: Option<String>,
    pub session_remote_address: Option<String>,
}

#[derive(Debug, Clone)]
pub struct NewPlaybackActivity {
    pub started_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub user_id: Option<Uuid>,
    pub user_id_raw: String,
    pub user_name_snapshot: String,
    pub item_id: Option<Uuid>,
    pub item_public_id: String,
    pub entity_id: Option<Uuid>,
    pub series_id: Option<Uuid>,
    pub series_name: Option<String>,
    pub item_type: String,
    pub item_name: String,
    pub playback_method: String,
    pub transcode_reasons: String,
    pub client_name: String,
    pub device_id: String,
    pub device_name: String,
    pub remote_address: String,
    pub play_duration_secs: i32,
    pub pause_duration_secs: i32,
}

#[derive(Debug, Clone, FromRow)]
pub struct PlaybackActivityRow {
    pub id: i64,
    pub started_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub user_id: Option<Uuid>,
    pub user_id_raw: String,
    pub user_name: String,
    pub item_id: Option<Uuid>,
    pub item_public_id: String,
    pub entity_id: Option<Uuid>,
    pub series_id: Option<Uuid>,
    pub series_name: Option<String>,
    pub item_type: String,
    pub item_name: String,
    pub playback_method: String,
    pub transcode_reasons: String,
    pub client_name: String,
    pub device_id: String,
    pub device_name: String,
    pub remote_address: String,
    pub play_duration_secs: i32,
    pub pause_duration_secs: i32,
    pub net_duration_secs: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BreakdownDimension {
    ItemType,
    PlaybackMethod,
    ClientName,
    DeviceName,
    UserId,
}

impl BreakdownDimension {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "itemtype" => Some(Self::ItemType),
            "playbackmethod" => Some(Self::PlaybackMethod),
            "clientname" => Some(Self::ClientName),
            "devicename" => Some(Self::DeviceName),
            "userid" => Some(Self::UserId),
            _ => None,
        }
    }

    fn column_expr(self) -> &'static str {
        match self {
            Self::ItemType => "pa.item_type",
            Self::PlaybackMethod => "pa.playback_method",
            Self::ClientName => "COALESCE(NULLIF(pa.client_name, ''), 'Unknown')",
            Self::DeviceName => "COALESCE(NULLIF(pa.device_name, ''), 'Unknown')",
            Self::UserId => "pa.user_id_raw",
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct PlaybackStatsFilter {
    pub start_utc: Option<DateTime<Utc>>,
    pub end_utc: Option<DateTime<Utc>>,
    pub tz_offset_mins: i32,
    pub user_id_raw: Option<String>,
    pub item_types: Vec<String>,
    pub min_duration_secs: i32,
    pub exclude_ignored_users: bool,
}

#[derive(Debug, Clone, Default)]
pub struct PlaybackHistoryFilter {
    pub stats: PlaybackStatsFilter,
    pub search: Option<String>,
    pub client_name: Option<String>,
    pub device_name: Option<String>,
    pub remote_address: Option<String>,
    pub start_index: i64,
    pub limit: i64,
}

#[derive(Debug, Clone, Default, FromRow)]
pub struct PlaybackOverviewTotals {
    pub total_plays: i64,
    pub total_duration_secs: i64,
    pub active_users: i64,
    pub direct_play_count: i64,
    pub direct_stream_count: i64,
    pub transcode_count: i64,
    pub other_method_count: i64,
}

#[derive(Debug, Clone, FromRow)]
pub struct DailyTotalRow {
    pub day: String,
    pub play_count: i64,
    pub total_duration_secs: i64,
}

#[derive(Debug, Clone, FromRow)]
pub struct DailyUserUsageRow {
    pub user_id_raw: String,
    pub day: String,
    pub value: i64,
}

#[derive(Debug, Clone, FromRow)]
pub struct BreakdownRow {
    pub label: String,
    pub count: i64,
    pub time_secs: i64,
}

#[derive(Debug, Clone, FromRow)]
pub struct MediaRankingRow {
    pub label: String,
    pub item_public_id: String,
    pub count: i64,
    pub time_secs: i64,
}

#[derive(Debug, Clone, FromRow)]
pub struct UserActivitySummaryRow {
    pub user_id_raw: String,
    pub user_name: String,
    pub latest_date: DateTime<Utc>,
    pub total_count: i64,
    pub total_time_secs: i64,
    pub latest_item_name: String,
    pub latest_device_name: String,
    pub latest_item_public_id: String,
}

#[derive(Debug, Clone, FromRow)]
pub struct UserPlaylistRow {
    pub play_date: String,
    pub play_time: String,
    pub user_id_raw: String,
    pub item_name: String,
    pub item_public_id: String,
    pub item_type: String,
    pub duration_secs: i64,
    pub remote_address: String,
}

#[derive(Debug, Clone, FromRow)]
pub struct AssetBucketRow {
    pub label: String,
    pub count: i64,
}

#[derive(Debug, Clone, Default)]
pub struct LibraryAssetStats {
    pub movie_count: i64,
    pub series_count: i64,
    pub episode_count: i64,
    pub total_runtime_ticks: i64,
    pub local_storage_bytes: i64,
    pub by_resolution: Vec<AssetBucketRow>,
    pub by_video_codec: Vec<AssetBucketRow>,
}

// ── Context & Write Operations ──────────────────────────────────

#[derive(FromRow)]
struct MediaContextRow {
    item_id: Uuid,
    item_public_id: i64,
    entity_id: Uuid,
    series_id: Option<Uuid>,
    series_name: Option<String>,
    item_type: String,
    item_name: String,
    season_number: Option<i32>,
    episode_number: Option<i32>,
}

#[derive(FromRow)]
struct SessionContextRow {
    client_name: Option<String>,
    device_name: Option<String>,
    remote_end_point: Option<String>,
}

/// Resolves media entity/version/series metadata plus optional user & session
/// snapshots for a playback start event. Never fails when the user or session
/// row is absent (e.g. API key playback or concurrent user deletion).
pub async fn get_playback_context(
    pool: &PgPool,
    item_id: Uuid,
    user_id: Uuid,
    session_id: &str,
) -> AppResult<Option<PlaybackItemContext>> {
    let media = sqlx::query_as::<_, MediaContextRow>(
        r#"SELECT mv.id AS item_id,
                  mv.public_id AS item_public_id,
                  mv.entity_id,
                  me.series_id,
                  COALESCE(NULLIF(se.name, ''), NULLIF(me.extra_data->>'SeriesName', '')) AS series_name,
                  me.type AS item_type,
                  me.name AS item_name,
                  me.parent_index_number AS season_number,
                  me.index_number AS episode_number
           FROM media_versions mv
           JOIN media_entities me ON me.id = mv.entity_id
           LEFT JOIN media_versions sv ON sv.id = me.series_id
           LEFT JOIN media_entities se ON se.id = sv.entity_id
           WHERE mv.id = $1"#,
    )
    .bind(item_id)
    .fetch_optional(pool)
    .await?;

    let Some(media) = media else {
        return Ok(None);
    };

    let user_name: Option<String> = if user_id.is_nil() {
        None
    } else {
        sqlx::query_scalar("SELECT name FROM users WHERE id = $1")
            .bind(user_id)
            .fetch_optional(pool)
            .await?
    };

    let session = if session_id.trim().is_empty() {
        None
    } else {
        sqlx::query_as::<_, SessionContextRow>(
            "SELECT client_name, device_name, remote_end_point FROM sessions WHERE id = $1",
        )
        .bind(session_id)
        .fetch_optional(pool)
        .await?
    };

    Ok(Some(PlaybackItemContext {
        item_id: media.item_id,
        item_public_id: media.item_public_id.to_string(),
        entity_id: media.entity_id,
        series_id: media.series_id,
        series_name: media.series_name,
        item_type: media.item_type,
        item_name: media.item_name,
        season_number: media.season_number,
        episode_number: media.episode_number,
        user_exists: user_name.is_some(),
        user_name,
        session_client_name: session.as_ref().and_then(|s| s.client_name.clone()),
        session_device_name: session.as_ref().and_then(|s| s.device_name.clone()),
        session_remote_address: session.as_ref().and_then(|s| s.remote_end_point.clone()),
    }))
}

pub async fn insert_activity(pool: &PgPool, entry: &NewPlaybackActivity) -> AppResult<i64> {
    let play_secs = entry.play_duration_secs.max(0);
    let pause_secs = entry.pause_duration_secs.clamp(0, play_secs);

    let result = insert_activity_inner(pool, entry, entry.user_id, play_secs, pause_secs).await;
    match result {
        Ok(id) => Ok(id),
        Err(sqlx::Error::Database(db_err))
            if db_err.code().as_deref() == Some("23503") && entry.user_id.is_some() =>
        {
            // User was deleted concurrently between event capture and insert;
            // keep the history row with `user_id = NULL` and normalized raw ID.
            let id = insert_activity_inner(pool, entry, None, play_secs, pause_secs).await?;
            Ok(id)
        }
        Err(err) => Err(err.into()),
    }
}

async fn insert_activity_inner(
    pool: &PgPool,
    entry: &NewPlaybackActivity,
    user_id: Option<Uuid>,
    play_secs: i32,
    pause_secs: i32,
) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        r#"INSERT INTO playback_activity (
               started_at, updated_at, user_id, user_id_raw, user_name_snapshot,
               item_id, item_public_id, entity_id, series_id, series_name,
               item_type, item_name, playback_method, transcode_reasons,
               client_name, device_id, device_name, remote_address,
               play_duration_secs, pause_duration_secs
           )
           VALUES (
               $1, $2, $3, $4, $5,
               $6, $7, $8, $9, $10,
               $11, $12, $13, $14,
               $15, $16, $17, $18,
               $19, $20
           )
           RETURNING id"#,
    )
    .bind(entry.started_at)
    .bind(entry.updated_at)
    .bind(user_id)
    .bind(&entry.user_id_raw)
    .bind(&entry.user_name_snapshot)
    .bind(entry.item_id)
    .bind(&entry.item_public_id)
    .bind(entry.entity_id)
    .bind(entry.series_id)
    .bind(&entry.series_name)
    .bind(&entry.item_type)
    .bind(&entry.item_name)
    .bind(&entry.playback_method)
    .bind(&entry.transcode_reasons)
    .bind(&entry.client_name)
    .bind(&entry.device_id)
    .bind(&entry.device_name)
    .bind(&entry.remote_address)
    .bind(play_secs)
    .bind(pause_secs)
    .fetch_one(pool)
    .await
}

#[derive(Debug, Clone)]
pub struct ImportedPlaybackActivity {
    pub source_import_key: String,
    pub started_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub user_id: Uuid,
    pub user_id_raw: String,
    pub user_name_snapshot: String,
    pub item_id: Option<Uuid>,
    pub item_public_id: String,
    pub entity_id: Option<Uuid>,
    pub series_id: Option<Uuid>,
    pub series_name: Option<String>,
    pub item_type: String,
    pub item_name: String,
    pub playback_method: String,
    pub remote_address: String,
    pub play_duration_secs: i32,
}

#[derive(Debug, Clone, Default)]
pub struct ImportPlaybackHistoryResult {
    pub inserted: usize,
    pub updated: usize,
    pub conflict_skipped: usize,
}

/// Idempotently upserts imported Playback Reporting history rows using the
/// partial unique index on `source_import_key`.
///
/// Re-runs safely:
/// - Update `play_duration_secs` monotonically (`GREATEST`) when an in-progress
///   source play finished longer on a subsequent import;
/// - Backfill `item_id` / `item_public_id` / `entity_id` / `series_id` / `series_name`
///   once media libraries are imported;
/// - Refuse to overwrite a row owned by a different target `user_id` (counting it
///   as `conflict_skipped`).
pub async fn insert_imported_activities_batch(
    pool: &PgPool,
    entries: &[ImportedPlaybackActivity],
) -> AppResult<ImportPlaybackHistoryResult> {
    if entries.is_empty() {
        return Ok(ImportPlaybackHistoryResult::default());
    }

    // Deduplicate within the batch by `source_import_key` so PostgreSQL's
    // `ON CONFLICT DO UPDATE` never touches the same target row twice.
    let mut dedup: std::collections::HashMap<String, ImportedPlaybackActivity> =
        std::collections::HashMap::with_capacity(entries.len());
    for entry in entries {
        dedup
            .entry(entry.source_import_key.clone())
            .and_modify(|existing| {
                if entry.play_duration_secs > existing.play_duration_secs {
                    existing.play_duration_secs = entry.play_duration_secs;
                    existing.updated_at = existing.updated_at.max(entry.updated_at);
                }
                if existing.item_id.is_none() && entry.item_id.is_some() {
                    existing.item_id = entry.item_id;
                    existing.item_public_id = entry.item_public_id.clone();
                    existing.entity_id = entry.entity_id;
                    existing.series_id = entry.series_id;
                    existing.series_name = entry.series_name.clone();
                }
            })
            .or_insert_with(|| entry.clone());
    }

    let mut ordered: Vec<ImportedPlaybackActivity> = dedup.into_values().collect();
    ordered.sort_by(|a, b| a.source_import_key.cmp(&b.source_import_key));
    let total = ordered.len();

    let mut import_keys = Vec::with_capacity(total);
    let mut started_ats = Vec::with_capacity(total);
    let mut updated_ats = Vec::with_capacity(total);
    let mut user_ids = Vec::with_capacity(total);
    let mut user_id_raws = Vec::with_capacity(total);
    let mut user_names = Vec::with_capacity(total);
    let mut item_ids = Vec::with_capacity(total);
    let mut item_public_ids = Vec::with_capacity(total);
    let mut entity_ids = Vec::with_capacity(total);
    let mut series_ids = Vec::with_capacity(total);
    let mut series_names = Vec::with_capacity(total);
    let mut item_types = Vec::with_capacity(total);
    let mut item_names = Vec::with_capacity(total);
    let mut playback_methods = Vec::with_capacity(total);
    let mut remote_addresses = Vec::with_capacity(total);
    let mut play_durations = Vec::with_capacity(total);

    for e in ordered {
        import_keys.push(e.source_import_key);
        started_ats.push(e.started_at);
        updated_ats.push(e.updated_at.max(e.started_at));
        user_ids.push(e.user_id);
        user_id_raws.push(e.user_id_raw);
        user_names.push(e.user_name_snapshot);
        item_ids.push(e.item_id);
        item_public_ids.push(e.item_public_id);
        entity_ids.push(e.entity_id);
        series_ids.push(e.series_id);
        series_names.push(e.series_name);
        item_types.push(e.item_type);
        item_names.push(e.item_name);
        playback_methods.push(e.playback_method);
        remote_addresses.push(e.remote_address);
        play_durations.push(e.play_duration_secs.max(0));
    }

    let outcomes: Vec<bool> = sqlx::query_scalar(
        r#"INSERT INTO playback_activity (
               source_import_key, started_at, updated_at,
               user_id, user_id_raw, user_name_snapshot,
               item_id, item_public_id, entity_id, series_id, series_name,
               item_type, item_name, playback_method, transcode_reasons,
               client_name, device_id, device_name, remote_address,
               play_duration_secs, pause_duration_secs
           )
           SELECT inc.source_import_key,
                  inc.started_at,
                  inc.updated_at,
                  inc.user_id,
                  inc.user_id_raw,
                  inc.user_name_snapshot,
                  inc.item_id,
                  inc.item_public_id,
                  inc.entity_id,
                  inc.series_id,
                  inc.series_name,
                  inc.item_type,
                  inc.item_name,
                  inc.playback_method,
                  '',
                  '',
                  '',
                  '',
                  inc.remote_address,
                  inc.play_duration_secs,
                  0
             FROM UNNEST(
                 $1::text[],
                 $2::timestamptz[],
                 $3::timestamptz[],
                 $4::uuid[],
                 $5::text[],
                 $6::text[],
                 $7::uuid[],
                 $8::text[],
                 $9::uuid[],
                 $10::uuid[],
                 $11::text[],
                 $12::text[],
                 $13::text[],
                 $14::text[],
                 $15::text[],
                 $16::integer[]
             ) AS inc(
                 source_import_key, started_at, updated_at,
                 user_id, user_id_raw, user_name_snapshot,
                 item_id, item_public_id, entity_id, series_id, series_name,
                 item_type, item_name, playback_method, remote_address,
                 play_duration_secs
             )
           ON CONFLICT (source_import_key) WHERE source_import_key IS NOT NULL
           DO UPDATE SET
               play_duration_secs = GREATEST(playback_activity.play_duration_secs, EXCLUDED.play_duration_secs),
               updated_at = GREATEST(playback_activity.updated_at, EXCLUDED.updated_at),
               item_id = COALESCE(playback_activity.item_id, EXCLUDED.item_id),
               item_public_id = CASE
                   WHEN playback_activity.item_public_id = '' THEN EXCLUDED.item_public_id
                   ELSE playback_activity.item_public_id
               END,
               entity_id = COALESCE(playback_activity.entity_id, EXCLUDED.entity_id),
               series_id = COALESCE(playback_activity.series_id, EXCLUDED.series_id),
               series_name = COALESCE(playback_activity.series_name, EXCLUDED.series_name)
           WHERE playback_activity.user_id = EXCLUDED.user_id
           RETURNING (xmax = 0) AS inserted"#,
    )
    .bind(&import_keys)
    .bind(&started_ats)
    .bind(&updated_ats)
    .bind(&user_ids)
    .bind(&user_id_raws)
    .bind(&user_names)
    .bind(&item_ids)
    .bind(&item_public_ids)
    .bind(&entity_ids)
    .bind(&series_ids)
    .bind(&series_names)
    .bind(&item_types)
    .bind(&item_names)
    .bind(&playback_methods)
    .bind(&remote_addresses)
    .bind(&play_durations)
    .fetch_all(pool)
    .await?;

    let inserted = outcomes.iter().filter(|&&is_ins| is_ins).count();
    let updated = outcomes.len().saturating_sub(inserted);
    let conflict_skipped = total.saturating_sub(outcomes.len());
    Ok(ImportPlaybackHistoryResult {
        inserted,
        updated,
        conflict_skipped,
    })
}

#[derive(Debug, Clone)]
pub struct ActivityDurationUpdate {
    pub id: i64,
    pub play_duration_secs: i32,
    pub pause_duration_secs: i32,
    pub playback_method: Option<String>,
    pub updated_at: DateTime<Utc>,
}

/// Updates one or more playback activity rows in a single transaction.
pub async fn update_activity_batch(
    pool: &PgPool,
    updates: &[ActivityDurationUpdate],
) -> AppResult<()> {
    if updates.is_empty() {
        return Ok(());
    }
    if updates.len() == 1 {
        let u = &updates[0];
        let play = u.play_duration_secs.max(0);
        let pause = u.pause_duration_secs.clamp(0, play);
        sqlx::query(
            r#"UPDATE playback_activity
               SET play_duration_secs = $2,
                   pause_duration_secs = $3,
                   playback_method = COALESCE($4, playback_method),
                   updated_at = $5
               WHERE id = $1"#,
        )
        .bind(u.id)
        .bind(play)
        .bind(pause)
        .bind(&u.playback_method)
        .bind(u.updated_at)
        .execute(pool)
        .await?;
        return Ok(());
    }

    let mut tx = pool.begin().await?;
    for u in updates {
        let play = u.play_duration_secs.max(0);
        let pause = u.pause_duration_secs.clamp(0, play);
        sqlx::query(
            r#"UPDATE playback_activity
               SET play_duration_secs = $2,
                   pause_duration_secs = $3,
                   playback_method = COALESCE($4, playback_method),
                   updated_at = $5
               WHERE id = $1"#,
        )
        .bind(u.id)
        .bind(play)
        .bind(pause)
        .bind(&u.playback_method)
        .bind(u.updated_at)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

pub async fn delete_activity(pool: &PgPool, id: i64) -> AppResult<bool> {
    let res = sqlx::query("DELETE FROM playback_activity WHERE id = $1")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(res.rows_affected() > 0)
}

pub async fn delete_activities(pool: &PgPool, ids: &[i64]) -> AppResult<u64> {
    if ids.is_empty() {
        return Ok(0);
    }
    let res = sqlx::query("DELETE FROM playback_activity WHERE id = ANY($1)")
        .bind(ids)
        .execute(pool)
        .await?;
    Ok(res.rows_affected())
}

/// Deletes expired activity rows in bounded batches, checking optional task
/// cancellation between batches.
pub async fn delete_older_than_batched(
    pool: &PgPool,
    cutoff: DateTime<Utc>,
    batch_size: i64,
    cancel_rx: Option<&watch::Receiver<bool>>,
) -> AppResult<u64> {
    let batch_size = batch_size.clamp(100, 10_000);
    let mut total_deleted: u64 = 0;
    loop {
        if cancel_rx.is_some_and(|rx| *rx.borrow()) {
            break;
        }
        let res = sqlx::query(
            r#"WITH doomed AS (
                   SELECT id
                   FROM playback_activity
                   WHERE started_at < $1
                   ORDER BY started_at ASC, id ASC
                   LIMIT $2
               )
               DELETE FROM playback_activity
               WHERE id IN (SELECT id FROM doomed)"#,
        )
        .bind(cutoff)
        .bind(batch_size)
        .execute(pool)
        .await?;
        let deleted = res.rows_affected();
        total_deleted = total_deleted.saturating_add(deleted);
        if (deleted as i64) < batch_size {
            break;
        }
    }
    Ok(total_deleted)
}

pub async fn delete_unknown_users(pool: &PgPool) -> AppResult<u64> {
    let res = sqlx::query(
        r#"DELETE FROM playback_activity pa
           WHERE pa.user_id_raw = ''
              OR NOT EXISTS (
                  SELECT 1 FROM users u
                  WHERE REPLACE(u.id::text, '-', '') = pa.user_id_raw
              )"#,
    )
    .execute(pool)
    .await?;
    Ok(res.rows_affected())
}

// ── Ignored Users (Emby `UserList`) ─────────────────────────────

pub async fn list_ignored_users(pool: &PgPool) -> AppResult<Vec<String>> {
    let rows: Vec<String> = sqlx::query_scalar(
        "SELECT user_id_raw FROM playback_reporting_ignored_users ORDER BY user_id_raw ASC",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn add_ignored_user(pool: &PgPool, user_id_raw: &str) -> AppResult<()> {
    let normalized = normalize_user_id_raw(user_id_raw);
    if normalized.is_empty() {
        return Err(AppError::ValidationError("Invalid user ID".into()));
    }
    sqlx::query(
        r#"INSERT INTO playback_reporting_ignored_users (user_id_raw)
           VALUES ($1)
           ON CONFLICT (user_id_raw) DO NOTHING"#,
    )
    .bind(&normalized)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn remove_ignored_user(pool: &PgPool, user_id_raw: &str) -> AppResult<()> {
    let normalized = normalize_user_id_raw(user_id_raw);
    if normalized.is_empty() {
        return Err(AppError::ValidationError("Invalid user ID".into()));
    }
    sqlx::query("DELETE FROM playback_reporting_ignored_users WHERE user_id_raw = $1")
        .bind(&normalized)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn replace_ignored_users_tx(
    tx: &mut Transaction<'_, Postgres>,
    user_ids: &[String],
) -> AppResult<()> {
    sqlx::query("DELETE FROM playback_reporting_ignored_users")
        .execute(&mut **tx)
        .await?;
    let mut normalized: Vec<String> = user_ids
        .iter()
        .map(|id| normalize_user_id_raw(id))
        .filter(|id| !id.is_empty())
        .collect();
    normalized.sort();
    normalized.dedup();
    if !normalized.is_empty() {
        sqlx::query(
            r#"INSERT INTO playback_reporting_ignored_users (user_id_raw)
               SELECT UNNEST($1::TEXT[])
               ON CONFLICT (user_id_raw) DO NOTHING"#,
        )
        .bind(&normalized)
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

// ── Shared Parameterized Filter Helper ──────────────────────────

fn push_stats_where(qb: &mut QueryBuilder<Postgres>, filter: &PlaybackStatsFilter) {
    qb.push(" WHERE 1=1");
    if let Some(start) = filter.start_utc {
        qb.push(" AND pa.started_at >= ").push_bind(start);
    }
    if let Some(end) = filter.end_utc {
        qb.push(" AND pa.started_at < ").push_bind(end);
    }
    if let Some(uid) = filter.user_id_raw.as_deref().filter(|s| !s.is_empty()) {
        qb.push(" AND pa.user_id_raw = ").push_bind(uid.to_string());
    }
    if !filter.item_types.is_empty() {
        qb.push(" AND pa.item_type = ANY(")
            .push_bind(filter.item_types.clone())
            .push(")");
    }
    if filter.min_duration_secs > 0 {
        qb.push(" AND GREATEST(pa.play_duration_secs - pa.pause_duration_secs, 0) >= ")
            .push_bind(filter.min_duration_secs);
    }
    if filter.exclude_ignored_users {
        qb.push(
            " AND NOT EXISTS (SELECT 1 FROM playback_reporting_ignored_users iu WHERE iu.user_id_raw = pa.user_id_raw)",
        );
    }
}

// ── Report & Analytics Queries ──────────────────────────────────

pub async fn query_overview_totals(
    pool: &PgPool,
    filter: &PlaybackStatsFilter,
) -> AppResult<PlaybackOverviewTotals> {
    let mut qb = QueryBuilder::<Postgres>::new(
        r#"SELECT COUNT(*)::BIGINT AS total_plays,
                  COALESCE(SUM(GREATEST(pa.play_duration_secs - pa.pause_duration_secs, 0)), 0)::BIGINT AS total_duration_secs,
                  COUNT(DISTINCT pa.user_id_raw)::BIGINT AS active_users,
                  COUNT(*) FILTER (WHERE pa.playback_method = 'DirectPlay')::BIGINT AS direct_play_count,
                  COUNT(*) FILTER (WHERE pa.playback_method = 'DirectStream')::BIGINT AS direct_stream_count,
                  COUNT(*) FILTER (WHERE pa.playback_method LIKE 'Transcode%')::BIGINT AS transcode_count,
                  COUNT(*) FILTER (WHERE pa.playback_method NOT IN ('DirectPlay', 'DirectStream') AND pa.playback_method NOT LIKE 'Transcode%')::BIGINT AS other_method_count
           FROM playback_activity pa"#,
    );
    push_stats_where(&mut qb, filter);
    let row = qb
        .build_query_as::<PlaybackOverviewTotals>()
        .fetch_one(pool)
        .await?;
    Ok(row)
}

pub async fn query_daily_totals(
    pool: &PgPool,
    filter: &PlaybackStatsFilter,
) -> AppResult<Vec<DailyTotalRow>> {
    let tz = clamp_tz_offset_mins(filter.tz_offset_mins);
    let mut qb = QueryBuilder::<Postgres>::new(
        "SELECT TO_CHAR((pa.started_at AT TIME ZONE 'UTC') + make_interval(mins => ",
    );
    qb.push_bind(tz);
    qb.push(
        "), 'YYYY-MM-DD') AS day, \
         COUNT(*)::BIGINT AS play_count, \
         COALESCE(SUM(GREATEST(pa.play_duration_secs - pa.pause_duration_secs, 0)), 0)::BIGINT AS total_duration_secs \
         FROM playback_activity pa",
    );
    push_stats_where(&mut qb, filter);
    qb.push(" GROUP BY day ORDER BY day ASC");
    let rows = qb.build_query_as::<DailyTotalRow>().fetch_all(pool).await?;
    Ok(rows)
}

pub async fn query_daily_user_usage(
    pool: &PgPool,
    filter: &PlaybackStatsFilter,
    count_mode: bool,
) -> AppResult<Vec<DailyUserUsageRow>> {
    let tz = clamp_tz_offset_mins(filter.tz_offset_mins);
    let mut qb = QueryBuilder::<Postgres>::new(
        "SELECT COALESCE(NULLIF(pa.user_id_raw, ''), 'unknown') AS user_id_raw, \
         TO_CHAR((pa.started_at AT TIME ZONE 'UTC') + make_interval(mins => ",
    );
    qb.push_bind(tz);
    if count_mode {
        qb.push("), 'YYYY-MM-DD') AS day, COUNT(*)::BIGINT AS value FROM playback_activity pa");
    } else {
        qb.push(
            "), 'YYYY-MM-DD') AS day, \
             COALESCE(SUM(GREATEST(pa.play_duration_secs - pa.pause_duration_secs, 0)), 0)::BIGINT AS value \
             FROM playback_activity pa",
        );
    }
    push_stats_where(&mut qb, filter);
    qb.push(" GROUP BY user_id_raw, day ORDER BY user_id_raw ASC, day ASC");
    let rows = qb
        .build_query_as::<DailyUserUsageRow>()
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

/// Streams `(started_at, net_duration_secs)` rows and splits net watch time
/// across local `"{day_of_week}-{HH}"` buckets (`0` = Sunday .. `6` = Saturday),
/// keeping memory strictly O(168) regardless of history table size.
pub async fn accumulate_hourly_heatmap(
    pool: &PgPool,
    filter: &PlaybackStatsFilter,
) -> AppResult<BTreeMap<String, i64>> {
    let tz = clamp_tz_offset_mins(filter.tz_offset_mins);
    let mut buckets = BTreeMap::new();
    for day in 0..7 {
        for hour in 0..24 {
            buckets.insert(format!("{day}-{hour:02}"), 0i64);
        }
    }

    let mut qb = QueryBuilder::<Postgres>::new(
        "SELECT pa.started_at, \
         GREATEST(pa.play_duration_secs - pa.pause_duration_secs, 0)::INTEGER AS net_secs \
         FROM playback_activity pa",
    );
    push_stats_where(&mut qb, filter);

    let mut stream = qb.build_query_as::<(DateTime<Utc>, i32)>().fetch(pool);
    while let Some((started_at, net_secs)) = stream.try_next().await? {
        add_duration_to_hourly_buckets(&mut buckets, started_at, net_secs as i64, tz);
    }
    Ok(buckets)
}

/// Distributes a continuous net watch duration starting at `started_at` (UTC)
/// across local `"{dow}-{HH}"` hourly buckets (matching Emby PlaybackReporting
/// semantics: `0 = Sunday .. 6 = Saturday`).
pub fn add_duration_to_hourly_buckets(
    buckets: &mut BTreeMap<String, i64>,
    started_at_utc: DateTime<Utc>,
    net_secs: i64,
    tz_offset_mins: i32,
) {
    let mut remaining = net_secs.max(0);
    if remaining == 0 {
        return;
    }
    let offset = ChronoDuration::minutes(i64::from(clamp_tz_offset_mins(tz_offset_mins)));
    let mut cursor = (started_at_utc + offset).naive_utc();
    let mut secs_left_in_hour =
        3600 - (i64::from(cursor.minute()) * 60 + i64::from(cursor.second()));
    if secs_left_in_hour <= 0 {
        secs_left_in_hour = 3600;
    }

    while remaining > 0 {
        let dow = cursor.weekday().num_days_from_sunday();
        let hour = cursor.hour();
        let key = format!("{dow}-{hour:02}");
        let chunk = remaining.min(secs_left_in_hour);
        *buckets.entry(key).or_insert(0) += chunk;
        remaining -= chunk;
        cursor += ChronoDuration::seconds(secs_left_in_hour);
        secs_left_in_hour = 3600;
    }
}

pub async fn query_breakdown(
    pool: &PgPool,
    filter: &PlaybackStatsFilter,
    dimension: BreakdownDimension,
) -> AppResult<Vec<BreakdownRow>> {
    let col = dimension.column_expr();
    let mut qb = QueryBuilder::<Postgres>::new(format!(
        "SELECT {col} AS label, \
         COUNT(*)::BIGINT AS count, \
         COALESCE(SUM(GREATEST(pa.play_duration_secs - pa.pause_duration_secs, 0)), 0)::BIGINT AS time_secs \
         FROM playback_activity pa"
    ));
    push_stats_where(&mut qb, filter);
    qb.push(format!(
        " GROUP BY {col} ORDER BY time_secs DESC, count DESC, label ASC"
    ));
    let rows = qb.build_query_as::<BreakdownRow>().fetch_all(pool).await?;
    Ok(rows)
}

pub async fn query_top_movies(
    pool: &PgPool,
    filter: &PlaybackStatsFilter,
    limit: Option<i64>,
) -> AppResult<Vec<MediaRankingRow>> {
    let mut qb = QueryBuilder::<Postgres>::new(
        r#"WITH filtered AS (
               SELECT COALESCE(pa.entity_id::text, pa.item_name) AS group_key,
                      pa.item_name,
                      pa.item_public_id,
                      pa.started_at,
                      pa.id,
                      GREATEST(pa.play_duration_secs - pa.pause_duration_secs, 0)::BIGINT AS net_secs
               FROM playback_activity pa"#,
    );
    push_stats_where(&mut qb, filter);
    qb.push(
        r#" AND pa.item_type = 'Movie'
           ),
           grouped AS (
               SELECT group_key,
                      COUNT(*)::BIGINT AS count,
                      COALESCE(SUM(net_secs), 0)::BIGINT AS time_secs
               FROM filtered
               GROUP BY group_key
           ),
           latest_meta AS (
               SELECT DISTINCT ON (group_key)
                      group_key,
                      item_name,
                      item_public_id
               FROM filtered
               ORDER BY group_key, started_at DESC, id DESC
           )
           SELECT m.item_name AS label,
                  m.item_public_id,
                  g.count,
                  g.time_secs
           FROM grouped g
           JOIN latest_meta m ON m.group_key = g.group_key
           ORDER BY g.time_secs DESC, g.count DESC, m.item_name ASC"#,
    );
    if let Some(lim) = limit {
        qb.push(" LIMIT ").push_bind(lim.max(1));
    }
    let rows = qb
        .build_query_as::<MediaRankingRow>()
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

pub async fn query_top_tv_shows(
    pool: &PgPool,
    filter: &PlaybackStatsFilter,
    limit: Option<i64>,
) -> AppResult<Vec<MediaRankingRow>> {
    // Extract series title from Emby PlaybackReporting formatted episode names
    // (`"{SeriesName} - s01e01 - {Episode}"`) before falling back to
    // `SPLIT_PART` so hyphenated series like `"Star Wars - The Clone Wars"` are
    // never truncated when `series_name` is NULL.
    const SHOW_LABEL_EXPR: &str = r#"COALESCE(
        NULLIF(pa.series_name, ''),
        NULLIF(
            BTRIM(
                NULLIF(
                    REGEXP_REPLACE(pa.item_name, '\s+-\s+s[0-9]+e[0-9]+(\s+-\s+.*)?$', '', 'i'),
                    pa.item_name
                )
            ),
            ''
        ),
        NULLIF(SPLIT_PART(pa.item_name, ' - ', 1), ''),
        pa.item_name
    )"#;
    let mut qb = QueryBuilder::<Postgres>::new(format!(
        r#"WITH filtered AS (
               SELECT COALESCE(pa.series_id::text, {SHOW_LABEL_EXPR}) AS group_key,
                      {SHOW_LABEL_EXPR} AS show_label,
                      pa.item_public_id,
                      pa.started_at,
                      pa.id,
                      GREATEST(pa.play_duration_secs - pa.pause_duration_secs, 0)::BIGINT AS net_secs
               FROM playback_activity pa"#
    ));
    push_stats_where(&mut qb, filter);
    qb.push(
        r#" AND pa.item_type = 'Episode'
           ),
           grouped AS (
               SELECT group_key,
                      COUNT(*)::BIGINT AS count,
                      COALESCE(SUM(net_secs), 0)::BIGINT AS time_secs
               FROM filtered
               GROUP BY group_key
           ),
           latest_meta AS (
               SELECT DISTINCT ON (group_key)
                      group_key,
                      show_label,
                      item_public_id
               FROM filtered
               ORDER BY group_key, started_at DESC, id DESC
           )
           SELECT m.show_label AS label,
                  m.item_public_id,
                  g.count,
                  g.time_secs
           FROM grouped g
           JOIN latest_meta m ON m.group_key = g.group_key
           ORDER BY g.time_secs DESC, g.count DESC, m.show_label ASC"#,
    );
    if let Some(lim) = limit {
        qb.push(" LIMIT ").push_bind(lim.max(1));
    }
    let rows = qb
        .build_query_as::<MediaRankingRow>()
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

pub async fn query_user_activity_summary(
    pool: &PgPool,
    filter: &PlaybackStatsFilter,
) -> AppResult<Vec<UserActivitySummaryRow>> {
    let mut qb = QueryBuilder::<Postgres>::new(
        r#"WITH filtered AS (
               SELECT pa.id,
                      pa.started_at,
                      pa.user_id,
                      pa.user_id_raw,
                      pa.user_name_snapshot,
                      pa.item_name,
                      pa.device_name,
                      pa.item_public_id,
                      GREATEST(pa.play_duration_secs - pa.pause_duration_secs, 0)::BIGINT AS net_secs
               FROM playback_activity pa"#,
    );
    push_stats_where(&mut qb, filter);
    qb.push(
        r#" ),
           agg AS (
               SELECT user_id_raw,
                      MAX(started_at) AS latest_date,
                      COUNT(*)::BIGINT AS total_count,
                      COALESCE(SUM(net_secs), 0)::BIGINT AS total_time_secs
               FROM filtered
               GROUP BY user_id_raw
           ),
           latest AS (
               SELECT DISTINCT ON (user_id_raw)
                      user_id_raw,
                      user_id,
                      user_name_snapshot,
                      item_name,
                      device_name,
                      item_public_id
               FROM filtered
               ORDER BY user_id_raw, started_at DESC, id DESC
           )
           SELECT a.user_id_raw,
                  COALESCE(NULLIF(u.name, ''), NULLIF(l.user_name_snapshot, ''), 'Not Known') AS user_name,
                  a.latest_date,
                  a.total_count,
                  a.total_time_secs,
                  l.item_name AS latest_item_name,
                  l.device_name AS latest_device_name,
                  l.item_public_id AS latest_item_public_id
           FROM agg a
           JOIN latest l ON l.user_id_raw = a.user_id_raw
           LEFT JOIN users u ON u.id = l.user_id
           ORDER BY a.latest_date DESC"#,
    );
    let rows = qb
        .build_query_as::<UserActivitySummaryRow>()
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

fn build_playlist_name_like_pattern(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let has_wildcard = trimmed.contains('*');
    let converted = escape_like(trimmed).replace('*', "%");
    Some(if has_wildcard {
        converted
    } else {
        format!("%{converted}%")
    })
}

pub async fn query_user_playlist(
    pool: &PgPool,
    filter: &PlaybackStatsFilter,
    filter_name: Option<&str>,
    aggregate: bool,
) -> AppResult<Vec<UserPlaylistRow>> {
    let tz = clamp_tz_offset_mins(filter.tz_offset_mins);
    let name_pattern = filter_name.and_then(build_playlist_name_like_pattern);

    let mut qb = QueryBuilder::<Postgres>::new(
        "SELECT TO_CHAR((pa.started_at AT TIME ZONE 'UTC') + make_interval(mins => ",
    );
    qb.push_bind(tz);
    qb.push("), 'YYYY-MM-DD') AS play_date, ");
    if aggregate {
        qb.push("MIN(TO_CHAR((pa.started_at AT TIME ZONE 'UTC') + make_interval(mins => ");
        qb.push_bind(tz);
        qb.push(
            "), 'HH24:MI:SS')) AS play_time, \
             pa.user_id_raw, \
             pa.item_name, \
             pa.item_public_id, \
             pa.item_type, \
             COALESCE(SUM(GREATEST(pa.play_duration_secs - pa.pause_duration_secs, 0)), 0)::BIGINT AS duration_secs, \
             COALESCE(MAX(pa.remote_address), '') AS remote_address \
             FROM playback_activity pa",
        );
    } else {
        qb.push("TO_CHAR((pa.started_at AT TIME ZONE 'UTC') + make_interval(mins => ");
        qb.push_bind(tz);
        qb.push(
            "), 'HH24:MI:SS') AS play_time, \
             pa.user_id_raw, \
             pa.item_name, \
             pa.item_public_id, \
             pa.item_type, \
             GREATEST(pa.play_duration_secs - pa.pause_duration_secs, 0)::BIGINT AS duration_secs, \
             pa.remote_address \
             FROM playback_activity pa",
        );
    }
    push_stats_where(&mut qb, filter);
    if let Some(pat) = name_pattern {
        qb.push(" AND pa.item_name ILIKE ")
            .push_bind(pat)
            .push(" ESCAPE '\\'");
    }
    if aggregate {
        qb.push(
            " GROUP BY play_date, pa.user_id_raw, pa.item_name, pa.item_public_id, pa.item_type \
              ORDER BY play_date DESC, play_time DESC",
        );
    } else {
        qb.push(" ORDER BY pa.started_at DESC, pa.id DESC");
    }
    let rows = qb
        .build_query_as::<UserPlaylistRow>()
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

pub async fn query_user_day_items(
    pool: &PgPool,
    filter: &PlaybackStatsFilter,
) -> AppResult<Vec<PlaybackActivityRow>> {
    let mut qb = QueryBuilder::<Postgres>::new(
        r#"SELECT pa.id,
                  pa.started_at,
                  pa.updated_at,
                  pa.user_id,
                  pa.user_id_raw,
                  COALESCE(NULLIF(u.name, ''), NULLIF(pa.user_name_snapshot, ''), 'Not Known') AS user_name,
                  pa.item_id,
                  pa.item_public_id,
                  pa.entity_id,
                  pa.series_id,
                  pa.series_name,
                  pa.item_type,
                  pa.item_name,
                  pa.playback_method,
                  pa.transcode_reasons,
                  pa.client_name,
                  pa.device_id,
                  pa.device_name,
                  pa.remote_address,
                  pa.play_duration_secs,
                  pa.pause_duration_secs,
                  GREATEST(pa.play_duration_secs - pa.pause_duration_secs, 0)::INTEGER AS net_duration_secs
           FROM playback_activity pa
           LEFT JOIN users u ON u.id = pa.user_id"#,
    );
    push_stats_where(&mut qb, filter);
    qb.push(" ORDER BY pa.started_at ASC, pa.id ASC");
    let rows = qb
        .build_query_as::<PlaybackActivityRow>()
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

pub async fn query_type_filter_list(pool: &PgPool) -> AppResult<Vec<String>> {
    let rows: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT item_type FROM playback_activity WHERE item_type <> '' ORDER BY item_type ASC",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

fn push_history_extra_where(qb: &mut QueryBuilder<Postgres>, filter: &PlaybackHistoryFilter) {
    if let Some(search) = filter
        .search
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let pat = format!("%{}%", escape_like(search));
        qb.push(" AND (pa.item_name ILIKE ")
            .push_bind(pat.clone())
            .push(" ESCAPE '\\' OR COALESCE(pa.series_name, '') ILIKE ")
            .push_bind(pat.clone())
            .push(" ESCAPE '\\' OR COALESCE(u.name, pa.user_name_snapshot) ILIKE ")
            .push_bind(pat)
            .push(" ESCAPE '\\')");
    }
    if let Some(client) = filter
        .client_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let pat = format!("%{}%", escape_like(client));
        qb.push(" AND pa.client_name ILIKE ")
            .push_bind(pat)
            .push(" ESCAPE '\\'");
    }
    if let Some(device) = filter
        .device_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let pat = format!("%{}%", escape_like(device));
        qb.push(" AND pa.device_name ILIKE ")
            .push_bind(pat)
            .push(" ESCAPE '\\'");
    }
    if let Some(ip) = filter
        .remote_address
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let pat = format!("%{}%", escape_like(ip));
        qb.push(" AND pa.remote_address ILIKE ")
            .push_bind(pat)
            .push(" ESCAPE '\\'");
    }
}

fn escape_like(raw: &str) -> String {
    raw.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

pub async fn query_history_page(
    pool: &PgPool,
    filter: &PlaybackHistoryFilter,
) -> AppResult<(Vec<PlaybackActivityRow>, i64)> {
    let mut count_qb = QueryBuilder::<Postgres>::new(
        "SELECT COUNT(*)::BIGINT FROM playback_activity pa LEFT JOIN users u ON u.id = pa.user_id",
    );
    push_stats_where(&mut count_qb, &filter.stats);
    push_history_extra_where(&mut count_qb, filter);
    let total: i64 = count_qb.build_query_scalar().fetch_one(pool).await?;

    let limit = filter.limit.clamp(1, 200);
    let offset = filter.start_index.max(0);
    let mut rows_qb = QueryBuilder::<Postgres>::new(
        r#"SELECT pa.id,
                  pa.started_at,
                  pa.updated_at,
                  pa.user_id,
                  pa.user_id_raw,
                  COALESCE(NULLIF(u.name, ''), NULLIF(pa.user_name_snapshot, ''), 'Not Known') AS user_name,
                  pa.item_id,
                  pa.item_public_id,
                  pa.entity_id,
                  pa.series_id,
                  pa.series_name,
                  pa.item_type,
                  pa.item_name,
                  pa.playback_method,
                  pa.transcode_reasons,
                  pa.client_name,
                  pa.device_id,
                  pa.device_name,
                  pa.remote_address,
                  pa.play_duration_secs,
                  pa.pause_duration_secs,
                  GREATEST(pa.play_duration_secs - pa.pause_duration_secs, 0)::INTEGER AS net_duration_secs
           FROM playback_activity pa
           LEFT JOIN users u ON u.id = pa.user_id"#,
    );
    push_stats_where(&mut rows_qb, &filter.stats);
    push_history_extra_where(&mut rows_qb, filter);
    rows_qb
        .push(" ORDER BY pa.started_at DESC, pa.id DESC LIMIT ")
        .push_bind(limit)
        .push(" OFFSET ")
        .push_bind(offset);

    let rows = rows_qb
        .build_query_as::<PlaybackActivityRow>()
        .fetch_all(pool)
        .await?;
    Ok((rows, total))
}

// ── Library Asset Summary ───────────────────────────────────────

#[derive(FromRow)]
struct AssetTotalsRow {
    movie_count: i64,
    series_count: i64,
    episode_count: i64,
    total_runtime_ticks: i64,
}

/// Computes global media library asset statistics with explicit semantics:
/// - Movie / Series / Episode counts are canonical entities (multi-version deduplicated).
/// - Total runtime ticks sum each playable entity's primary version.
/// - Local storage bytes sum all non-synthetic, non-STRM physical versions.
/// - Resolution (`4K`: `width >= 3800`) and video codec distributions reflect primary versions.
pub async fn query_library_asset_stats(pool: &PgPool) -> AppResult<LibraryAssetStats> {
    let totals = sqlx::query_as::<_, AssetTotalsRow>(
        r#"SELECT COUNT(*) FILTER (WHERE me.type = 'Movie')::BIGINT AS movie_count,
                  COUNT(*) FILTER (WHERE me.type = 'Series')::BIGINT AS series_count,
                  COUNT(*) FILTER (WHERE me.type = 'Episode')::BIGINT AS episode_count,
                  COALESCE(
                      SUM(
                          CASE
                              WHEN me.type IN ('Movie', 'Episode', 'Video')
                              THEN COALESCE(mv.run_time_ticks, 0)
                              ELSE 0
                          END
                      ),
                      0
                  )::BIGINT AS total_runtime_ticks
           FROM media_entities me
           LEFT JOIN media_versions mv ON mv.id = me.primary_version_id"#,
    )
    .fetch_one(pool)
    .await?;

    let local_storage_bytes: i64 = sqlx::query_scalar(
        r#"SELECT COALESCE(SUM(COALESCE(size, 0)), 0)::BIGINT
           FROM media_versions
           WHERE NOT is_synthetic
             AND strm_target IS NULL
             AND entity_type IN ('Movie', 'Episode', 'Video')"#,
    )
    .fetch_one(pool)
    .await?;

    let by_resolution = sqlx::query_as::<_, AssetBucketRow>(
        r#"SELECT CASE
                      WHEN mv.width >= 3800 OR mv.height >= 2000 THEN '4K'
                      WHEN mv.width >= 1800 OR mv.height >= 1000 THEN '1080p'
                      WHEN mv.width >= 1200 OR mv.height >= 680 THEN '720p'
                      WHEN mv.width > 0 OR mv.height > 0 THEN 'SD'
                      ELSE '未知'
                  END AS label,
                  COUNT(*)::BIGINT AS count
           FROM media_entities me
           JOIN media_versions mv ON mv.id = me.primary_version_id
           WHERE me.type IN ('Movie', 'Episode', 'Video')
           GROUP BY label
           ORDER BY count DESC, label ASC"#,
    )
    .fetch_all(pool)
    .await?;

    let by_video_codec = sqlx::query_as::<_, AssetBucketRow>(
        r#"SELECT CASE LOWER(COALESCE(NULLIF(TRIM(mv.video_codec), ''), ''))
                      WHEN 'hevc' THEN 'HEVC / H.265'
                      WHEN 'h265' THEN 'HEVC / H.265'
                      WHEN 'h264' THEN 'H.264 / AVC'
                      WHEN 'avc' THEN 'H.264 / AVC'
                      WHEN 'av1' THEN 'AV1'
                      WHEN 'vp9' THEN 'VP9'
                      WHEN 'mpeg4' THEN 'MPEG-4'
                      WHEN 'mpeg2video' THEN 'MPEG-2'
                      WHEN '' THEN '未知'
                      ELSE UPPER(TRIM(mv.video_codec))
                  END AS label,
                  COUNT(*)::BIGINT AS count
           FROM media_entities me
           JOIN media_versions mv ON mv.id = me.primary_version_id
           WHERE me.type IN ('Movie', 'Episode', 'Video')
           GROUP BY label
           ORDER BY count DESC, label ASC"#,
    )
    .fetch_all(pool)
    .await?;

    Ok(LibraryAssetStats {
        movie_count: totals.movie_count,
        series_count: totals.series_count,
        episode_count: totals.episode_count,
        total_runtime_ticks: totals.total_runtime_ticks,
        local_storage_bytes,
        by_resolution,
        by_video_codec,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn formats_episode_and_movie_names_matching_emby_convention() {
        assert_eq!(
            format_emby_item_name("Episode", "Pilot", Some("Breaking Bad"), Some(1), Some(1)),
            "Breaking Bad - s01e01 - Pilot"
        );
        assert_eq!(
            format_emby_item_name(
                "Episode",
                "Ambush",
                Some("Star Wars - The Clone Wars"),
                Some(1),
                Some(1)
            ),
            "Star Wars - The Clone Wars - s01e01 - Ambush"
        );
        assert_eq!(
            format_emby_item_name("Movie", "Inception", None, None, None),
            "Inception"
        );
    }

    #[test]
    fn hourly_bucket_splitter_handles_cross_midnight_and_timezone_offset() {
        let mut buckets = BTreeMap::new();
        // Saturday 2026-12-19 14:30:00 UTC == 22:30:00 UTC+8 (Saturday dow=6).
        // Watching 7200s (2h): 30m in 6-22, 60m in 6-23, 30m in 0-00 (Sunday!).
        let start = Utc.with_ymd_and_hms(2026, 12, 19, 14, 30, 0).unwrap();
        add_duration_to_hourly_buckets(&mut buckets, start, 7200, 480);

        assert_eq!(buckets.get("6-22"), Some(&1800));
        assert_eq!(buckets.get("6-23"), Some(&3600));
        assert_eq!(buckets.get("0-00"), Some(&1800));
        assert_eq!(buckets.values().sum::<i64>(), 7200);
    }

    #[test]
    fn normalizes_user_ids_and_validates_breakdown_dimensions() {
        let uid = Uuid::new_v4();
        assert_eq!(
            normalize_user_id_raw(&uid.to_string()),
            uid.simple().to_string()
        );
        assert_eq!(
            normalize_user_id_raw(&uid.simple().to_string().to_uppercase()),
            uid.simple().to_string()
        );
        assert_eq!(
            BreakdownDimension::parse("PlaybackMethod"),
            Some(BreakdownDimension::PlaybackMethod)
        );
        assert_eq!(
            BreakdownDimension::parse("userid"),
            Some(BreakdownDimension::UserId)
        );
        assert_eq!(BreakdownDimension::parse("DROP TABLE"), None);
    }

    #[test]
    fn playlist_name_like_pattern_preserves_substring_search_for_literal_percent_and_wildcards() {
        assert_eq!(
            build_playlist_name_like_pattern("100%").as_deref(),
            Some("%100\\%%")
        );
        assert_eq!(
            build_playlist_name_like_pattern("100%*").as_deref(),
            Some("100\\%%")
        );
        assert_eq!(
            build_playlist_name_like_pattern("a_b\\c").as_deref(),
            Some("%a\\_b\\\\c%")
        );
        assert_eq!(
            build_playlist_name_like_pattern("*Interstellar*").as_deref(),
            Some("%Interstellar%")
        );
        assert_eq!(build_playlist_name_like_pattern("   "), None);
    }
}
