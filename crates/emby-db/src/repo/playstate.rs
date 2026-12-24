//! Repository for `user_item_data` table keyed by content-addressed `data_key`.

use chrono::{DateTime, Utc};
use emby_core::error::AppResult;
use sqlx::PgPool;
use std::collections::HashMap;
use uuid::Uuid;

use crate::models::UserItemDataRow;
use crate::repo::user_data_key::{
    ResolvedMediaRef, resolve_media_refs_locked, resolve_single_version_data_key_locked,
    resolve_version_data_keys_locked,
};

#[derive(Debug, Clone)]
pub struct ImportedUserItemData {
    pub media_ref: ResolvedMediaRef,
    pub played: bool,
    pub play_count: i32,
    pub playback_position_ticks: i64,
    pub is_favorite: bool,
    pub last_played_date: Option<DateTime<Utc>>,
    pub rating: Option<f32>,
    pub hide_from_resume: Option<bool>,
}

#[derive(Debug, Clone, Default)]
pub struct MergeImportedUserDataStats {
    pub merged: usize,
    pub deferred: usize,
    pub skipped: usize,
}

/// Atomic watch-state snapshot shared between Emby filter-query fusion
/// (`user_sync.rs`) and batch `data_key` deduplication (`playstate.rs`).
#[derive(Debug, Clone)]
pub struct WatchStateSnapshot {
    pub played: bool,
    pub play_count: i32,
    pub playback_position_ticks: i64,
    pub is_favorite: bool,
    pub last_played_date: Option<DateTime<Utc>>,
    pub rating: Option<f32>,
    pub hide_from_resume: Option<bool>,
}

/// Single source of truth for comparing two watch-state snapshots of the same
/// logical work. Compares BEFORE mutating `play_count` so equal-timestamp
/// higher-`play_count` snapshots properly win tie-breaks (e.g. `hide_from_resume`).
fn incoming_watch_snapshot_wins(
    incoming: &WatchStateSnapshot,
    existing: &WatchStateSnapshot,
) -> bool {
    match (incoming.last_played_date, existing.last_played_date) {
        (Some(a), Some(b)) if a != b => a > b,
        (Some(_), None) => true,
        (None, Some(_)) => false,
        _ => {
            (
                incoming.played,
                incoming.playback_position_ticks,
                incoming.play_count,
            ) > (
                existing.played,
                existing.playback_position_ticks,
                existing.play_count,
            )
        }
    }
}

/// Non-destructively merges `incoming` into `existing` as one atomic snapshot:
/// `(played, playback_position_ticks, last_played_date)` come from the winning
/// snapshot, `is_favorite` is OR-ed, and `play_count` takes the maximum.
pub fn merge_watch_snapshot(existing: &mut WatchStateSnapshot, incoming: WatchStateSnapshot) {
    let incoming_wins = incoming_watch_snapshot_wins(&incoming, existing);
    existing.is_favorite |= incoming.is_favorite;
    if existing.rating.is_none() {
        existing.rating = incoming.rating;
    }
    existing.play_count = existing.play_count.max(incoming.play_count);
    if incoming_wins {
        existing.played = incoming.played;
        existing.playback_position_ticks = incoming.playback_position_ticks;
        existing.last_played_date = incoming.last_played_date;
        if incoming.hide_from_resume.is_some() {
            existing.hide_from_resume = incoming.hide_from_resume;
        }
    } else if existing.hide_from_resume.is_none() {
        existing.hide_from_resume = incoming.hide_from_resume;
    }
}

#[derive(Debug, Clone)]
struct AggregatedUserItemData {
    snapshot: WatchStateSnapshot,
    is_deferred: bool,
}

impl AggregatedUserItemData {
    fn merge_with(&mut self, incoming: Self) {
        self.is_deferred &= incoming.is_deferred;
        merge_watch_snapshot(&mut self.snapshot, incoming.snapshot);
    }
}

const LOCAL_HAS_NO_WATCH_SQL: &str = "(
    user_item_data.playback_position_updated_at IS NULL
    AND user_item_data.last_played_date IS NULL
    AND NOT user_item_data.played
    AND user_item_data.playback_position_ticks = 0
    AND user_item_data.play_count = 0
)";

const SOURCE_IS_NEWER_SQL: &str = "(
    EXCLUDED.last_played_date IS NOT NULL
    AND (
        GREATEST(user_item_data.playback_position_updated_at, user_item_data.last_played_date) IS NULL
        OR EXCLUDED.last_played_date > GREATEST(user_item_data.playback_position_updated_at, user_item_data.last_played_date)
    )
)";

const SOURCE_HAS_WATCH_SQL: &str = "(
    EXCLUDED.played
    OR EXCLUDED.playback_position_ticks > 0
    OR EXCLUDED.play_count > 0
    OR EXCLUDED.last_played_date IS NOT NULL
)";

/// Non-destructively merges a batch of imported Emby user item states into
/// `user_item_data` inside a single transaction following Linlang's strict
/// lock hierarchy (Tier 1d -> Tier 2a -> Tier 2c -> Tier 3 ordered by `data_key COLLATE "C"`).
///
/// Guarantees:
/// - Deduplicates multiple source versions resolving to the same `data_key`
///   within the batch (preventing PG18 `ON CONFLICT DO UPDATE` cardinality errors).
/// - Protects local manual "Mark Unplayed" resets (`playback_position_updated_at IS NOT NULL`)
///   and newer local watch/rewatch progress against older or undated source records.
pub async fn merge_imported_user_data_batch(
    pool: &PgPool,
    user_id: Uuid,
    entries: &[ImportedUserItemData],
) -> AppResult<MergeImportedUserDataStats> {
    if entries.is_empty() {
        return Ok(MergeImportedUserDataStats::default());
    }
    let mut tx = pool.begin().await?;
    let refs: Vec<ResolvedMediaRef> = entries.iter().map(|e| e.media_ref.clone()).collect();
    let resolved_keys = resolve_media_refs_locked(&mut tx, &refs).await?;

    let mut aggregated: HashMap<String, AggregatedUserItemData> = HashMap::new();
    let mut skipped = 0usize;
    for (entry, maybe_resolved) in entries.iter().zip(resolved_keys) {
        let Some(resolved) = maybe_resolved else {
            skipped += 1;
            continue;
        };
        let candidate = AggregatedUserItemData {
            snapshot: WatchStateSnapshot {
                played: entry.played,
                play_count: entry.play_count.max(0),
                playback_position_ticks: entry.playback_position_ticks.max(0),
                is_favorite: entry.is_favorite,
                last_played_date: entry.last_played_date,
                rating: entry.rating,
                hide_from_resume: entry.hide_from_resume,
            },
            is_deferred: resolved.is_deferred,
        };
        aggregated
            .entry(resolved.data_key)
            .and_modify(|existing| existing.merge_with(candidate.clone()))
            .or_insert(candidate);
    }

    if aggregated.is_empty() {
        tx.commit().await?;
        return Ok(MergeImportedUserDataStats {
            merged: 0,
            deferred: 0,
            skipped,
        });
    }

    let mut sorted: Vec<(String, AggregatedUserItemData)> = aggregated.into_iter().collect();
    sorted.sort_by(|a, b| a.0.cmp(&b.0));

    let merged = sorted.len();
    let deferred = sorted.iter().filter(|(_, v)| v.is_deferred).count();

    let mut keys = Vec::with_capacity(merged);
    let mut played_vec = Vec::with_capacity(merged);
    let mut play_counts = Vec::with_capacity(merged);
    let mut positions = Vec::with_capacity(merged);
    let mut favorites = Vec::with_capacity(merged);
    let mut last_played_dates: Vec<Option<DateTime<Utc>>> = Vec::with_capacity(merged);
    let mut ratings: Vec<Option<f32>> = Vec::with_capacity(merged);
    let mut hide_set_vec = Vec::with_capacity(merged);
    let mut hide_val_vec = Vec::with_capacity(merged);

    for (key, item) in sorted {
        keys.push(key);
        played_vec.push(item.snapshot.played);
        play_counts.push(item.snapshot.play_count);
        positions.push(item.snapshot.playback_position_ticks);
        favorites.push(item.snapshot.is_favorite);
        last_played_dates.push(item.snapshot.last_played_date);
        ratings.push(item.snapshot.rating);
        hide_set_vec.push(item.snapshot.hide_from_resume.is_some());
        hide_val_vec.push(item.snapshot.hide_from_resume.unwrap_or(false));
    }

    let any_hide_set = hide_set_vec.iter().any(|&v| v);
    let use_watch =
        format!("({SOURCE_HAS_WATCH_SQL} AND ({LOCAL_HAS_NO_WATCH_SQL} OR {SOURCE_IS_NEWER_SQL}))");
    let hide_update_clause = if any_hide_set {
        format!(
            "CASE WHEN (SELECT inc2.hide_set FROM incoming inc2 WHERE inc2.data_key = EXCLUDED.data_key LIMIT 1) AND ({LOCAL_HAS_NO_WATCH_SQL} OR {SOURCE_IS_NEWER_SQL}) THEN EXCLUDED.hide_from_resume ELSE user_item_data.hide_from_resume END"
        )
    } else {
        "user_item_data.hide_from_resume".to_owned()
    };
    let cte_mod = if any_hide_set { "MATERIALIZED " } else { "" };

    sqlx::query(trusted_sql!(
        r#"WITH incoming AS {cte_mod}(
               SELECT *
                 FROM UNNEST(
                     $2::text[],
                     $3::boolean[],
                     $4::integer[],
                     $5::bigint[],
                     $6::boolean[],
                     $7::timestamptz[],
                     $8::real[],
                     $9::boolean[],
                     $10::boolean[]
                 ) AS inc(
                     data_key, played, play_count, playback_position_ticks,
                     is_favorite, last_played_date, rating, hide_set, hide_val
                 )
           )
           INSERT INTO user_item_data (
               user_id, data_key, playback_position_ticks, play_count,
               is_favorite, played, last_played_date, rating,
               hide_from_resume, playback_position_updated_at
           )
           SELECT $1,
                  inc.data_key,
                  inc.playback_position_ticks,
                  inc.play_count,
                  inc.is_favorite,
                  inc.played,
                  inc.last_played_date,
                  inc.rating,
                  CASE WHEN inc.hide_set THEN inc.hide_val ELSE FALSE END,
                  inc.last_played_date
             FROM incoming AS inc
            ORDER BY inc.data_key COLLATE "C"
           ON CONFLICT (user_id, data_key) DO UPDATE SET
               is_favorite = user_item_data.is_favorite OR EXCLUDED.is_favorite,
               rating = COALESCE(user_item_data.rating, EXCLUDED.rating),
               played = CASE WHEN {use_watch} THEN EXCLUDED.played ELSE user_item_data.played END,
               playback_position_ticks = CASE WHEN {use_watch} THEN EXCLUDED.playback_position_ticks ELSE user_item_data.playback_position_ticks END,
               play_count = CASE WHEN {use_watch} THEN GREATEST(user_item_data.play_count, EXCLUDED.play_count) ELSE user_item_data.play_count END,
               last_played_date = CASE WHEN {use_watch} THEN COALESCE(EXCLUDED.last_played_date, user_item_data.last_played_date) ELSE user_item_data.last_played_date END,
               playback_position_updated_at = CASE WHEN {use_watch} THEN COALESCE(EXCLUDED.last_played_date, user_item_data.playback_position_updated_at) ELSE user_item_data.playback_position_updated_at END,
               hide_from_resume = {hide_update_clause}"#
    ))
    .bind(user_id)
    .bind(&keys)
    .bind(&played_vec)
    .bind(&play_counts)
    .bind(&positions)
    .bind(&favorites)
    .bind(&last_played_dates)
    .bind(&ratings)
    .bind(&hide_set_vec)
    .bind(&hide_val_vec)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;
    Ok(MergeImportedUserDataStats {
        merged,
        deferred,
        skipped,
    })
}

const SELECT_COLS: &str = "u.user_id, u.data_key, u.playback_position_ticks, u.play_count, u.is_favorite, u.played, u.last_played_date, u.rating, u.hide_from_resume";

pub async fn get(pool: &PgPool, user_id: Uuid, item_id: i64) -> AppResult<Option<UserItemDataRow>> {
    let row = sqlx::query_as::<_, UserItemDataRow>(trusted_sql!(
        r#"SELECT {SELECT_COLS}
           FROM media_versions version
           JOIN media_entities entity ON entity.id = version.entity_id
           JOIN user_item_data u
             ON u.user_id = $1
            AND u.data_key = entity.user_data_key
           WHERE version.id = $2"#
    ))
    .bind(user_id)
    .bind(item_id)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

/// Returns the most recently played visible primary media version IDs for
/// recommendation-style views.
///
/// Pushes library, parental-rating, and tag visibility predicates inside the
/// `LATERAL` candidate selector so a user with access only to Library B is
/// never shadowed by an earlier-created copy in Library A.
#[allow(clippy::too_many_arguments)]
pub async fn get_recently_played_item_ids_for_user(
    pool: &PgPool,
    user_id: Uuid,
    item_type: Option<&str>,
    visible_library_ids: &[i64],
    parental_rating_limit: Option<i32>,
    policy_tags: Option<&[String]>,
    policy_inclusive: bool,
    limit: i64,
) -> AppResult<Vec<i64>> {
    if visible_library_ids.is_empty() || limit <= 0 {
        return Ok(Vec::new());
    }
    let normalized_tags = crate::repo::normalize_policy_tags(policy_tags);
    let policy_filter = crate::repo::policy_filter_sql(
        "e",
        "$4",
        "$5",
        "$6",
        normalized_tags.is_some(),
        policy_inclusive,
    );
    let ids = sqlx::query_scalar::<_, i64>(trusted_sql!(
        r#"SELECT resolved.primary_version_id
           FROM user_item_data u
           JOIN LATERAL (
               SELECT e.primary_version_id
               FROM media_entities e
               WHERE e.user_data_key = u.data_key
                 AND e.primary_version_id IS NOT NULL
                 AND ($2::text IS NULL OR e.type = $2)
                 AND e.library_id = ANY($3)
                 AND {policy_filter}
               ORDER BY e.date_created ASC, e.id ASC
               LIMIT 1
           ) resolved ON TRUE
           WHERE u.user_id = $1
             AND u.last_played_date IS NOT NULL
           ORDER BY u.last_played_date DESC, resolved.primary_version_id ASC
           LIMIT $7"#,
    ))
    .bind(user_id)
    .bind(item_type)
    .bind(visible_library_ids)
    .bind(parental_rating_limit)
    .bind(normalized_tags.as_deref())
    .bind(policy_inclusive)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(ids)
}

/// Loads playback state for a page of media version IDs in one query.
///
/// Every physical version of an entity shares its canonical `entity.user_data_key`,
/// so multi-version items automatically present unified playback, watched, and
/// favorite state without lateral sibling aggregation.
pub async fn get_for_user_and_ids(
    pool: &PgPool,
    user_id: Uuid,
    item_ids: &[i64],
) -> AppResult<HashMap<i64, UserItemDataRow>> {
    if item_ids.is_empty() {
        return Ok(HashMap::new());
    }

    #[derive(sqlx::FromRow)]
    struct Row {
        id: i64,
        user_id: Uuid,
        data_key: String,
        playback_position_ticks: i64,
        play_count: i32,
        is_favorite: bool,
        played: bool,
        last_played_date: Option<DateTime<Utc>>,
        rating: Option<f32>,
        hide_from_resume: bool,
    }

    let rows = sqlx::query_as::<_, Row>(
        r#"SELECT version.id,
                  data.user_id,
                  data.data_key,
                  data.playback_position_ticks,
                  data.play_count,
                  data.is_favorite,
                  data.played,
                  data.last_played_date,
                  data.rating,
                  data.hide_from_resume
           FROM media_versions version
           JOIN media_entities entity ON entity.id = version.entity_id
           JOIN user_item_data data
             ON data.user_id = $1
            AND data.data_key = entity.user_data_key
           WHERE version.id = ANY($2)"#,
    )
    .bind(user_id)
    .bind(item_ids)
    .fetch_all(pool)
    .await?;

    Ok(rows
        .into_iter()
        .map(|row| {
            (
                row.id,
                UserItemDataRow {
                    user_id: row.user_id,
                    data_key: row.data_key,
                    playback_position_ticks: row.playback_position_ticks,
                    play_count: row.play_count,
                    is_favorite: row.is_favorite,
                    played: row.played,
                    last_played_date: row.last_played_date,
                    rating: row.rating,
                    hide_from_resume: row.hide_from_resume,
                },
            )
        })
        .collect())
}

fn is_explicit_reset(played: bool, play_count: Option<i32>, position_ticks: i64) -> bool {
    !played && play_count == Some(0) && position_ticks == 0
}

/// An explicit zero-count reset has exactly the same semantics as Mark Unplayed.
/// Omitting the count preserves the existing history.
pub async fn update_from_user_data(
    pool: &PgPool,
    user_id: Uuid,
    item_id: i64,
    position_ticks: i64,
    played: bool,
    play_count: Option<i32>,
) -> AppResult<()> {
    let position_ticks = position_ticks.max(0);
    let play_count = play_count.map(|count| count.max(0));
    if is_explicit_reset(played, play_count, position_ticks) {
        return mark_unplayed(pool, user_id, item_id).await;
    }
    let mut tx = pool.begin().await?;
    let Some(data_key) = resolve_single_version_data_key_locked(&mut tx, item_id).await? else {
        tx.commit().await?;
        return Ok(());
    };
    sqlx::query(
        r#"INSERT INTO user_item_data (
                user_id, data_key, playback_position_ticks, play_count, played,
                last_played_date, playback_position_updated_at, hide_from_resume
           ) VALUES (
                $1, $2, $3, COALESCE($5, 0), $4,
                CASE WHEN $3 > 0 THEN NOW() ELSE NULL END, NOW(), FALSE
           )
           ON CONFLICT (user_id, data_key) DO UPDATE SET
               playback_position_ticks = $3,
               played = $4,
               play_count = COALESCE($5, user_item_data.play_count),
               last_played_date = COALESCE(
                   user_item_data.last_played_date,
                   CASE WHEN $3 > 0 THEN NOW() ELSE NULL END
               ),
               playback_position_updated_at = NOW(),
               hide_from_resume = CASE WHEN $3 > 0 THEN FALSE ELSE user_item_data.hide_from_resume END"#,
    )
    .bind(user_id)
    .bind(&data_key)
    .bind(position_ticks)
    .bind(played)
    .bind(play_count)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Persists the latest resumable position reported by a playback session.
///
/// This does not increment play count: clients can send many progress reports
/// during one play. Starting another play of an item previously marked watched
/// makes it resumable again as soon as the position advances.
pub async fn record_playback_progress(
    pool: &PgPool,
    user_id: Uuid,
    item_id: i64,
    position_ticks: i64,
    run_time_ticks: Option<i64>,
    played_to_completion: Option<bool>,
    reported_at: DateTime<Utc>,
) -> AppResult<()> {
    let Some((position_ticks, played)) =
        normalized_playback_state(position_ticks, run_time_ticks, played_to_completion)
    else {
        return Ok(());
    };
    let mut tx = pool.begin().await?;
    let Some(data_key) = resolve_single_version_data_key_locked(&mut tx, item_id).await? else {
        tx.commit().await?;
        return Ok(());
    };
    sqlx::query(
        r#"INSERT INTO user_item_data (
                user_id, data_key, playback_position_ticks, played,
                last_played_date, playback_position_updated_at, hide_from_resume
           ) VALUES ($1, $2, $3, $4, $5, $5, FALSE)
           ON CONFLICT (user_id, data_key) DO UPDATE SET
               playback_position_ticks = EXCLUDED.playback_position_ticks,
               played = EXCLUDED.played,
               last_played_date = COALESCE(user_item_data.last_played_date, EXCLUDED.last_played_date),
               playback_position_updated_at = EXCLUDED.playback_position_updated_at,
               hide_from_resume = FALSE
           WHERE user_item_data.playback_position_updated_at IS NULL
              OR EXCLUDED.playback_position_updated_at >= user_item_data.playback_position_updated_at"#,
    )
    .bind(user_id)
    .bind(&data_key)
    .bind(position_ticks)
    .bind(played)
    .bind(reported_at)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

pub type PlaybackProgressUpdate = (
    String,
    Uuid,
    i64,
    i64,
    Option<i64>,
    Option<bool>,
    DateTime<Utc>,
);

/// Batch form of [`record_playback_progress`] for the smoothed background
/// writer. Only a session that is still playing the reported item may update
/// resume state, preventing a delayed heartbeat from undoing a synchronous
/// stop or applying to the next item in the same client session.
pub async fn record_playback_progress_batch(
    pool: &PgPool,
    updates: &[PlaybackProgressUpdate],
) -> AppResult<Vec<Uuid>> {
    if updates.is_empty() {
        return Ok(Vec::new());
    }

    let normalized: Vec<_> = updates
        .iter()
        .filter_map(
            |(session_id, user_id, item_id, position, runtime, completion, reported_at)| {
                normalized_playback_state(*position, *runtime, *completion).map(
                    |(position, played)| {
                        (
                            session_id,
                            *user_id,
                            *item_id,
                            position,
                            played,
                            *reported_at,
                        )
                    },
                )
            },
        )
        .collect();
    if normalized.is_empty() {
        return Ok(Vec::new());
    }

    let mut tx = pool.begin().await?;
    let all_item_ids: Vec<i64> = normalized
        .iter()
        .map(|(_, _, item_id, ..)| *item_id)
        .collect();
    let key_map = resolve_version_data_keys_locked(&mut tx, &all_item_ids).await?;
    if key_map.is_empty() {
        tx.commit().await?;
        return Ok(Vec::new());
    }

    let mut session_ids = Vec::with_capacity(normalized.len());
    let mut user_ids = Vec::with_capacity(normalized.len());
    let mut item_ids = Vec::with_capacity(normalized.len());
    let mut data_keys = Vec::with_capacity(normalized.len());
    let mut positions = Vec::with_capacity(normalized.len());
    let mut played = Vec::with_capacity(normalized.len());
    let mut reported_at = Vec::with_capacity(normalized.len());

    for (session_id, user_id, item_id, position_ticks, is_played, ts) in normalized {
        let Some(data_key) = key_map.get(&item_id) else {
            continue;
        };
        session_ids.push(session_id.clone());
        user_ids.push(user_id);
        item_ids.push(item_id);
        data_keys.push(data_key.clone());
        positions.push(position_ticks);
        played.push(is_played);
        reported_at.push(ts);
    }
    if session_ids.is_empty() {
        tx.commit().await?;
        return Ok(Vec::new());
    }

    let affected_users = sqlx::query_scalar::<_, Uuid>(
        r#"WITH incoming AS (
                SELECT *
                FROM UNNEST($1::text[], $2::uuid[], $3::bigint[], $4::text[], $5::bigint[], $6::boolean[], $7::timestamptz[])
                    AS update(session_id, user_id, item_id, data_key, position_ticks, played, reported_at)
            ), valid AS (
                SELECT DISTINCT ON (update.user_id, update.data_key)
                       update.user_id,
                       update.data_key,
                       update.position_ticks,
                       update.played,
                       update.reported_at
                FROM incoming AS update
                JOIN sessions AS session
                  ON session.id = update.session_id
                 AND session.user_id = update.user_id
                 AND session.now_playing_item_id = update.item_id
                ORDER BY update.user_id, update.data_key,
                         update.reported_at DESC, update.session_id
            ), ordered AS (
                SELECT user_id, data_key, position_ticks, played, reported_at
                FROM valid
                ORDER BY user_id, data_key COLLATE "C"
            ), persisted AS (
                INSERT INTO user_item_data (
                    user_id, data_key, playback_position_ticks, played,
                    last_played_date, playback_position_updated_at, hide_from_resume
                )
                SELECT user_id, data_key, position_ticks, played, reported_at, reported_at, FALSE
                FROM ordered
                ON CONFLICT (user_id, data_key) DO UPDATE SET
                    playback_position_ticks = EXCLUDED.playback_position_ticks,
                    played = EXCLUDED.played,
                    last_played_date = COALESCE(user_item_data.last_played_date, EXCLUDED.last_played_date),
                    playback_position_updated_at = EXCLUDED.playback_position_updated_at,
                    hide_from_resume = FALSE
                WHERE user_item_data.playback_position_updated_at IS NULL
                   OR EXCLUDED.playback_position_updated_at >= user_item_data.playback_position_updated_at
                RETURNING user_id
            )
            SELECT DISTINCT user_id FROM persisted"#,
    )
    .bind(session_ids)
    .bind(user_ids)
    .bind(item_ids)
    .bind(data_keys)
    .bind(positions)
    .bind(played)
    .bind(reported_at)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(affected_users)
}

const TICKS_PER_SECOND: i64 = 10_000_000;
const MIN_RESUME_DURATION_SECONDS: i64 = 120;
// A percentage-based threshold makes the required position grow with the
// episode length.  In practice it discards useful positions on long episodes
// (for example, 38 seconds is below 2% of a 48-minute episode).  Keep only a
// small absolute guard against accidental opens instead.
const MIN_RESUME_POSITION_SECONDS: i64 = 10;
// Emby retains a resume point at exactly 90% and marks completion only after
// crossing the configured boundary.
const MAX_RESUME_PERCENT: i128 = 90;

fn normalized_playback_state(
    position_ticks: i64,
    run_time_ticks: Option<i64>,
    played_to_completion: Option<bool>,
) -> Option<(i64, bool)> {
    if played_to_completion == Some(true) {
        return Some((0, true));
    }
    if position_ticks <= 0 {
        return None;
    }
    let Some(runtime) = run_time_ticks.filter(|runtime| *runtime > 0) else {
        return Some((position_ticks, false));
    };
    let percentage_numerator = i128::from(position_ticks) * 100;
    let runtime = i128::from(runtime);
    if percentage_numerator > runtime * MAX_RESUME_PERCENT {
        return Some((0, true));
    }
    if position_ticks <= MIN_RESUME_POSITION_SECONDS * TICKS_PER_SECOND {
        return None;
    }
    // Emby's minimum-duration option controls whether a short item can keep a
    // resume position. Completion still wins above; unknown runtimes retain
    // the explicit client position.
    if runtime < i128::from(MIN_RESUME_DURATION_SECONDS * TICKS_PER_SECOND) {
        return None;
    }
    Some((position_ticks, false))
}

/// Evaluates whether a playback report should be considered played to
/// completion using the same threshold rules applied when persisting user data.
pub fn is_played_to_completion(
    position_ticks: i64,
    run_time_ticks: Option<i64>,
    played_to_completion: Option<bool>,
) -> bool {
    normalized_playback_state(position_ticks, run_time_ticks, played_to_completion)
        .is_some_and(|(_, completed)| completed)
}

/// Records the side effects Emby applies when the legacy
/// `/Users/{UserId}/PlayingItems/{Id}` endpoint begins a play.  It is not the
/// same operation as marking an item played: it preserves both the existing
/// resume position and `Played` flag while incrementing the play count.
/// A late start may still count towards an active watch, but cannot change
/// newer playback state or count towards history already cleared by a reset.
pub async fn record_playback_started(
    pool: &PgPool,
    user_id: Uuid,
    item_id: i64,
    started_at: DateTime<Utc>,
) -> AppResult<()> {
    let mut tx = pool.begin().await?;
    let Some(data_key) = resolve_single_version_data_key_locked(&mut tx, item_id).await? else {
        tx.commit().await?;
        return Ok(());
    };
    sqlx::query(
        r#"INSERT INTO user_item_data (
                user_id, data_key, playback_position_ticks, played, play_count,
                last_played_date, playback_position_updated_at, hide_from_resume
           ) VALUES ($1, $2, 0, FALSE, 1, $3, $3, FALSE)
           ON CONFLICT (user_id, data_key) DO UPDATE SET
               play_count = user_item_data.play_count + 1,
               last_played_date = CASE
                   WHEN user_item_data.playback_position_updated_at > $3 THEN user_item_data.last_played_date
                   ELSE GREATEST(user_item_data.last_played_date, $3)
               END,
               playback_position_updated_at = GREATEST(user_item_data.playback_position_updated_at, $3),
               hide_from_resume = CASE
                   WHEN user_item_data.playback_position_updated_at > $3 THEN user_item_data.hide_from_resume
                   ELSE FALSE
               END
           WHERE user_item_data.playback_position_updated_at IS NULL
              OR $3 >= user_item_data.playback_position_updated_at
              OR user_item_data.last_played_date IS NOT NULL"#,
    )
    .bind(user_id)
    .bind(&data_key)
    .bind(started_at)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

pub async fn mark_played(
    pool: &PgPool,
    user_id: Uuid,
    item_id: i64,
    played_date: DateTime<Utc>,
) -> AppResult<()> {
    mark_played_many(pool, user_id, &[item_id], played_date).await
}

pub async fn mark_played_many(
    pool: &PgPool,
    user_id: Uuid,
    item_ids: &[i64],
    played_date: DateTime<Utc>,
) -> AppResult<()> {
    if item_ids.is_empty() {
        return Ok(());
    }
    let mut tx = pool.begin().await?;
    let key_map = resolve_version_data_keys_locked(&mut tx, item_ids).await?;
    let mut keys: Vec<String> = key_map.into_values().collect();
    keys.sort();
    keys.dedup();
    if keys.is_empty() {
        tx.commit().await?;
        return Ok(());
    }
    // Insert in ascending `data_key` order so Tier 3 row locks strictly match
    // `merge_content_keys_in_tx`'s `(user_id, data_key)` lock order.
    sqlx::query(
        r#"INSERT INTO user_item_data (
                user_id, data_key, playback_position_ticks, played, play_count,
                last_played_date, playback_position_updated_at, hide_from_resume
           )
           SELECT $1, data_key, 0, TRUE, 1, $3, NOW(), FALSE
           FROM UNNEST($2::text[]) AS data_key
           ORDER BY data_key COLLATE "C"
           ON CONFLICT (user_id, data_key) DO UPDATE SET
               played = TRUE,
               playback_position_ticks = 0,
               play_count = GREATEST(user_item_data.play_count, 1),
               last_played_date = $3,
               playback_position_updated_at = NOW(),
               hide_from_resume = FALSE"#,
    )
    .bind(user_id)
    .bind(&keys)
    .bind(played_date)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

pub async fn mark_unplayed(pool: &PgPool, user_id: Uuid, item_id: i64) -> AppResult<()> {
    mark_unplayed_many(pool, user_id, &[item_id]).await
}

pub async fn mark_unplayed_many(pool: &PgPool, user_id: Uuid, item_ids: &[i64]) -> AppResult<()> {
    if item_ids.is_empty() {
        return Ok(());
    }
    let mut tx = pool.begin().await?;
    let key_map = resolve_version_data_keys_locked(&mut tx, item_ids).await?;
    let mut keys: Vec<String> = key_map.into_values().collect();
    keys.sort();
    keys.dedup();
    if keys.is_empty() {
        tx.commit().await?;
        return Ok(());
    }
    sqlx::query(
        r#"INSERT INTO user_item_data (
                user_id, data_key, played, playback_position_ticks,
                playback_position_updated_at, hide_from_resume
           )
           SELECT $1, data_key, FALSE, 0, NOW(), FALSE
           FROM UNNEST($2::text[]) AS data_key
           ORDER BY data_key COLLATE "C"
           ON CONFLICT (user_id, data_key) DO UPDATE SET
               played = FALSE,
               playback_position_ticks = 0,
               play_count = 0,
               last_played_date = NULL,
               playback_position_updated_at = NOW(),
               hide_from_resume = FALSE"#,
    )
    .bind(user_id)
    .bind(&keys)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

pub async fn set_favorite(
    pool: &PgPool,
    user_id: Uuid,
    item_id: i64,
    is_favorite: bool,
) -> AppResult<()> {
    let mut tx = pool.begin().await?;
    let Some(data_key) = resolve_single_version_data_key_locked(&mut tx, item_id).await? else {
        tx.commit().await?;
        return Ok(());
    };
    sqlx::query(
        r#"INSERT INTO user_item_data (user_id, data_key, is_favorite)
           VALUES ($1, $2, $3)
           ON CONFLICT (user_id, data_key) DO UPDATE SET is_favorite = $3"#,
    )
    .bind(user_id)
    .bind(&data_key)
    .bind(is_favorite)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Stores Emby's internal resume-list visibility flag without changing any
/// playback fields exposed through `UserItemDataDto`.
pub async fn set_hide_from_resume(
    pool: &PgPool,
    user_id: Uuid,
    item_id: i64,
    hide: bool,
) -> AppResult<()> {
    let mut tx = pool.begin().await?;
    let Some(data_key) = resolve_single_version_data_key_locked(&mut tx, item_id).await? else {
        tx.commit().await?;
        return Ok(());
    };
    sqlx::query(
        r#"INSERT INTO user_item_data (user_id, data_key, hide_from_resume)
           VALUES ($1, $2, $3)
           ON CONFLICT (user_id, data_key) DO UPDATE SET hide_from_resume = $3"#,
    )
    .bind(user_id)
    .bind(&data_key)
    .bind(hide)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Reads one page of resumable items after applying the user's library,
/// parental-rating, and tag visibility policy in PostgreSQL.
///
/// Selects at most ONE deterministic visible entity per `user_item_data.data_key`
/// so a title existing in multiple visible libraries (e.g. 1080p + 4K libraries)
/// never occupies duplicate Continue Watching slots.
#[allow(clippy::too_many_arguments)]
pub async fn get_resume_item_page(
    pool: &PgPool,
    user_id: Uuid,
    library_ids: &[i64],
    parent_id: Option<i64>,
    include_item_types: Option<&[String]>,
    parental_rating_limit: Option<i32>,
    policy_tags: Option<&[String]>,
    policy_inclusive: bool,
    start_index: i64,
    limit: i64,
) -> AppResult<Vec<crate::models::MediaItemRow>> {
    if library_ids.is_empty() || limit <= 0 {
        return Ok(Vec::new());
    }

    let normalized_tags = crate::repo::normalize_policy_tags(policy_tags);
    let policy_filter = crate::repo::policy_filter_sql(
        "candidate",
        "$5",
        "$6",
        "$7",
        normalized_tags.is_some(),
        policy_inclusive,
    );
    let sql = format!(
        r#"SELECT {}
           FROM user_item_data data
           JOIN LATERAL (
               SELECT candidate.id AS entity_id,
                      candidate.primary_version_id AS version_id
                 FROM media_entities candidate
                WHERE candidate.user_data_key = data.data_key
                  AND candidate.primary_version_id IS NOT NULL
                  AND candidate.library_id = ANY($2)
                  AND ($3::BIGINT IS NULL OR candidate.library_id = $3 OR candidate.parent_id = $3 OR candidate.series_id = $3 OR candidate.season_id = $3)
                  AND ($4::TEXT[] IS NULL OR LOWER(candidate.type) = ANY($4))
                  AND {policy_filter}
                ORDER BY candidate.date_created ASC, candidate.id ASC
                LIMIT 1
           ) resolved ON TRUE
           JOIN media_entities media_items ON media_items.id = resolved.entity_id
           JOIN media_versions version ON version.id = resolved.version_id
           WHERE data.user_id = $1
             AND data.playback_position_ticks > 0
             AND data.played = FALSE
             AND data.last_played_date IS NOT NULL
             AND data.hide_from_resume = FALSE
           ORDER BY data.last_played_date DESC NULLS LAST, version.id ASC
           OFFSET $8 LIMIT $9"#,
        crate::repo::items::media_item_select_cols(),
    );
    let rows = sqlx::query_as::<_, crate::models::MediaItemRow>(sqlx::AssertSqlSafe(sql))
        .bind(user_id)
        .bind(library_ids.to_vec())
        .bind(parent_id)
        .bind(include_item_types)
        .bind(parental_rating_limit)
        .bind(normalized_tags)
        .bind(policy_inclusive)
        .bind(start_index.max(0))
        .bind(limit)
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

/// Counts the exact same deduplicated visible resume scope as [`get_resume_item_page`].
#[allow(clippy::too_many_arguments)]
pub async fn count_resume_items(
    pool: &PgPool,
    user_id: Uuid,
    library_ids: &[i64],
    parent_id: Option<i64>,
    include_item_types: Option<&[String]>,
    parental_rating_limit: Option<i32>,
    policy_tags: Option<&[String]>,
    policy_inclusive: bool,
) -> AppResult<i64> {
    if library_ids.is_empty() {
        return Ok(0);
    }

    let normalized_tags = crate::repo::normalize_policy_tags(policy_tags);
    let policy_filter = crate::repo::policy_filter_sql(
        "candidate",
        "$5",
        "$6",
        "$7",
        normalized_tags.is_some(),
        policy_inclusive,
    );
    let sql = format!(
        r#"SELECT COUNT(*)
           FROM user_item_data data
           WHERE data.user_id = $1
             AND data.playback_position_ticks > 0
             AND data.played = FALSE
             AND data.last_played_date IS NOT NULL
             AND data.hide_from_resume = FALSE
             AND EXISTS (
                 SELECT 1
                   FROM media_entities candidate
                  WHERE candidate.user_data_key = data.data_key
                    AND candidate.primary_version_id IS NOT NULL
                    AND candidate.library_id = ANY($2)
                    AND ($3::BIGINT IS NULL OR candidate.library_id = $3 OR candidate.parent_id = $3 OR candidate.series_id = $3 OR candidate.season_id = $3)
                    AND ($4::TEXT[] IS NULL OR LOWER(candidate.type) = ANY($4))
                    AND {policy_filter}
             )"#,
    );
    let total = sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(sql))
        .bind(user_id)
        .bind(library_ids.to_vec())
        .bind(parent_id)
        .bind(include_item_types)
        .bind(parental_rating_limit)
        .bind(normalized_tags)
        .bind(policy_inclusive)
        .fetch_one(pool)
        .await?;
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::{
        WatchStateSnapshot, is_explicit_reset, merge_watch_snapshot, normalized_playback_state,
    };

    const RUNTIME: i64 = 10_000_000_000;

    #[test]
    fn explicit_reset_requires_zero_count_and_no_watch_or_resume() {
        assert!(is_explicit_reset(false, Some(0), 0));
        assert!(!is_explicit_reset(false, None, 0));
        assert!(!is_explicit_reset(false, Some(1), 0));
        assert!(!is_explicit_reset(true, Some(0), 0));
        assert!(!is_explicit_reset(false, Some(0), 1));
    }

    #[test]
    fn undated_watch_beats_favorite_only_in_either_order() {
        let favorite = WatchStateSnapshot {
            played: false,
            play_count: 0,
            playback_position_ticks: 0,
            is_favorite: true,
            last_played_date: None,
            rating: None,
            hide_from_resume: None,
        };
        let watched = WatchStateSnapshot {
            played: true,
            play_count: 3,
            is_favorite: false,
            ..favorite.clone()
        };
        for (mut first, second) in [(favorite.clone(), watched.clone()), (watched, favorite)] {
            merge_watch_snapshot(&mut first, second);
            assert!(first.played && first.is_favorite);
            assert_eq!(first.play_count, 3);
            assert_eq!(first.last_played_date, None);
        }
    }

    #[test]
    fn playback_resume_thresholds_use_an_absolute_minimum_position() {
        assert_eq!(
            normalized_playback_state(RUNTIME / 100, Some(RUNTIME), None),
            None
        );
        assert_eq!(
            normalized_playback_state(RUNTIME * 2 / 100, Some(RUNTIME), None),
            Some((RUNTIME * 2 / 100, false))
        );
        assert_eq!(
            normalized_playback_state(RUNTIME / 10, Some(RUNTIME), None),
            Some((RUNTIME / 10, false))
        );
        assert_eq!(
            normalized_playback_state(RUNTIME * 90 / 100, Some(RUNTIME), None),
            Some((RUNTIME * 90 / 100, false))
        );
        assert_eq!(
            normalized_playback_state(RUNTIME * 95 / 100, Some(RUNTIME), None),
            Some((0, true))
        );
        assert_eq!(
            normalized_playback_state(RUNTIME * 2 / 100 + 1, Some(RUNTIME), None),
            Some((RUNTIME * 2 / 100 + 1, false))
        );

        let forty_eight_minutes = 48 * 60 * 10_000_000;
        let thirty_eight_seconds = 38 * 10_000_000;
        assert_eq!(
            normalized_playback_state(thirty_eight_seconds, Some(forty_eight_minutes), None),
            Some((thirty_eight_seconds, false))
        );
    }

    #[test]
    fn playback_completion_flag_and_unknown_runtime_are_supported() {
        assert_eq!(
            normalized_playback_state(1, Some(RUNTIME), Some(true)),
            Some((0, true))
        );
        assert_eq!(normalized_playback_state(50, None, None), Some((50, false)));
    }

    #[test]
    fn short_videos_do_not_create_resume_positions() {
        let short_runtime = 60 * 10_000_000;
        assert_eq!(
            normalized_playback_state(short_runtime / 2, Some(short_runtime), None),
            None
        );
    }
}
