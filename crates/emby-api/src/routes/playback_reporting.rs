//! Emby-compatible Playback Reporting (`/user_usage_stats/*`) and Linlang
//! admin statistics (`/Linlang/PlaybackStats/*`) REST routes.
//!
//! All routes require administrator privileges (`auth.is_admin`). Standard
//! `/user_usage_stats/*` routes intentionally accept administrator API keys so
//! third-party dashboards (Homepage, monitoring widgets, etc.) work out of the
//! box. All route paths are registered as full static string literals so
//! `build.rs` / `NormalizeEmbyPath` automatically handles `/emby` prefix and
//! case-insensitive matching.

use axum::{
    Json, Router,
    extract::{Extension, Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{delete, get, post},
};
use chrono::{DateTime, Duration as ChronoDuration, NaiveDate, NaiveTime, Utc};
use emby_core::{
    error::{AppError, AppResult},
    playback_reporting::PlaybackReportingConfig,
};
use emby_db::repo::playback_reporting::{
    AssetBucketRow, BreakdownDimension, BreakdownRow, DailyTotalRow, MediaRankingRow,
    PlaybackHistoryFilter, PlaybackStatsFilter, UserActivitySummaryRow, clamp_tz_offset_mins,
    normalize_user_id_raw, uuid_to_raw,
};
use emby_dto::admin::{
    LibraryAssetBucket, LibraryAssetSummary, PlaybackBreakdownItem, PlaybackDailyPoint,
    PlaybackHistoryEntry, PlaybackHistoryPage, PlaybackHistoryQuery, PlaybackMediaRank,
    PlaybackStatsCleanupRequest, PlaybackStatsCleanupResult, PlaybackStatsSettings,
    PlaybackStatsSummary, PlaybackStatsSummaryQuery, PlaybackStatsTotals, PlaybackStatsUserOption,
    PlaybackUserRank, UpdatePlaybackStatsSettingsPayload,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use uuid::Uuid;

use crate::middleware::auth::AuthenticatedUser;
use crate::state::ApiState;

pub fn router() -> Router<ApiState> {
    Router::new()
        // ── Standard Emby PlaybackReporting REST endpoints ──────────
        .route("/user_usage_stats/PlayActivity", get(emby_play_activity))
        .route("/user_usage_stats/HourlyReport", get(emby_hourly_report))
        .route(
            "/user_usage_stats/{breakdown_type}/BreakdownReport",
            get(emby_breakdown_report),
        )
        .route(
            "/user_usage_stats/MoviesReport",
            get(|s, a, q| emby_top_media_report(s, a, q, true)),
        )
        .route(
            "/user_usage_stats/TvShowsReport",
            get(|s, a, q| emby_top_media_report(s, a, q, false)),
        )
        .route("/user_usage_stats/user_activity", get(emby_user_activity))
        .route("/user_usage_stats/UserPlaylist", get(emby_user_playlist))
        .route(
            "/user_usage_stats/{user_id}/{date}/GetItems",
            get(emby_user_day_items),
        )
        .route("/user_usage_stats/user_list", get(emby_user_list))
        .route(
            "/user_usage_stats/user_manage/{action}/{id}",
            get(emby_user_manage),
        )
        .route(
            "/user_usage_stats/type_filter_list",
            get(emby_type_filter_list),
        )
        .route("/user_usage_stats/session_list", get(emby_session_list))
        // ── Linlang Admin UI Playback Statistics endpoints ──────────
        .route("/Linlang/PlaybackStats/Summary", get(admin_summary))
        .route("/Linlang/PlaybackStats/History", get(admin_history))
        .route(
            "/Linlang/PlaybackStats/History/{id}",
            delete(admin_delete_history_item),
        )
        .route(
            "/Linlang/PlaybackStats/Settings",
            get(admin_get_settings).post(admin_update_settings),
        )
        .route("/Linlang/PlaybackStats/Cleanup", post(admin_cleanup))
}

fn require_admin(auth: &AuthenticatedUser) -> AppResult<()> {
    if !auth.is_admin {
        return Err(AppError::Forbidden("Admin access required".into()));
    }
    Ok(())
}

fn parse_csv_types(raw: Option<&str>) -> Vec<String> {
    raw.unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .collect()
}

fn parse_naive_date(raw: Option<&str>, fallback: NaiveDate) -> AppResult<NaiveDate> {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(fallback);
    };
    NaiveDate::parse_from_str(s, "%Y-%m-%d")
        .map_err(|_| AppError::ValidationError(format!("Invalid date '{s}', expected YYYY-MM-DD")))
}

fn date_range_error() -> AppError {
    AppError::ValidationError("Playback date range is out of bounds".into())
}

/// Converts an inclusive local date range `[from_date, to_date]` with timezone
/// offset `tz_offset_mins` into a half-open UTC range `[start_utc, end_utc)`.
fn local_date_range_to_utc(
    from_date: NaiveDate,
    to_date: NaiveDate,
    tz_offset_mins: i32,
) -> AppResult<(DateTime<Utc>, DateTime<Utc>)> {
    let offset = ChronoDuration::minutes(i64::from(clamp_tz_offset_mins(tz_offset_mins)));
    let midnight_utc = |date: NaiveDate| {
        date.and_time(NaiveTime::MIN)
            .and_utc()
            .checked_sub_signed(offset)
            .ok_or_else(date_range_error)
    };
    let end_exclusive = to_date.succ_opt().ok_or_else(date_range_error)?;
    Ok((midnight_utc(from_date)?, midnight_utc(end_exclusive)?))
}

fn server_local_tz_offset_mins() -> i32 {
    clamp_tz_offset_mins(chrono::Local::now().offset().local_minus_utc() / 60)
}

fn today_in_offset(tz_offset_mins: i32) -> NaiveDate {
    let offset = ChronoDuration::minutes(i64::from(clamp_tz_offset_mins(tz_offset_mins)));
    (Utc::now() + offset).date_naive()
}

/// Resolves Emby `PlaybackReporting` window (`days`, `end_date`) in the server's
/// local timezone into `(from_date, to_date, start_utc, end_utc, tz_offset_mins)`.
///
/// Upstream Emby `PlaybackReporting` uses `end - (days - 1)` for `PlayActivity`'s
/// date axis (`include_extra_day = false`), while `ActivityRepository` report
/// queries (`HourlyReport`, `BreakdownReport`, `MoviesReport`, `TvShowsReport`,
/// `user_activity`, `UserPlaylist`) use `end - days` inclusive (`include_extra_day = true`).
type EmbyWindow = (NaiveDate, NaiveDate, DateTime<Utc>, DateTime<Utc>, i32);

fn resolve_emby_window(
    days: Option<i32>,
    end_date: Option<&str>,
    include_extra_day: bool,
) -> AppResult<EmbyWindow> {
    let tz = server_local_tz_offset_mins();
    let days = days.unwrap_or(28).clamp(1, 3650);
    let end = parse_naive_date(end_date, today_in_offset(tz))?;
    let span = if include_extra_day { days } else { days - 1 };
    let start = end
        .checked_sub_signed(ChronoDuration::days(i64::from(span)))
        .ok_or_else(date_range_error)?;
    let (start_utc, end_utc) = local_date_range_to_utc(start, end, tz)?;
    Ok((start, end, start_utc, end_utc, tz))
}

fn format_emby_duration_summary(total_secs: i64, empty_label: &str) -> String {
    let secs = total_secs.max(0);
    let total_days = secs / 86_400;
    let years = total_days / 365;
    let rem_days = total_days % 365;
    let weeks = rem_days / 7;
    let days = rem_days % 7;
    let hours = (secs % 86_400) / 3600;
    let mins = (secs % 3600) / 60;

    let mut out = String::new();
    if years > 0 {
        out.push_str(&format!("{years}y "));
    }
    if weeks > 0 {
        out.push_str(&format!("{weeks}w "));
    }
    if days > 0 {
        out.push_str(&format!("{days}d "));
    }
    if hours > 0 {
        out.push_str(&format!("{hours}h "));
    }
    if mins > 0 {
        out.push_str(&format!("{mins}m "));
    }
    if out.is_empty() {
        empty_label.to_string()
    } else {
        out
    }
}

async fn load_user_lookup(
    state: &ApiState,
) -> AppResult<(HashMap<String, String>, HashMap<String, String>)> {
    let users = emby_db::repo::users::get_all(&state.db).await?;
    let user_ids: Vec<Uuid> = users.iter().map(|u| u.id).collect();
    let images = emby_db::repo::images::list_user_primary_images(&state.db, &user_ids).await?;
    let mut name_map = HashMap::with_capacity(users.len());
    for u in users {
        name_map.insert(uuid_to_raw(u.id), u.name);
    }
    let mut image_tag_map = HashMap::with_capacity(images.len());
    for img in images {
        image_tag_map.insert(uuid_to_raw(img.user_id), img.tag);
    }
    Ok((name_map, image_tag_map))
}

// ── Standard Emby `/user_usage_stats/*` Handlers ────────────────

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct EmbyPlayActivityQuery {
    #[serde(alias = "Days")]
    days: Option<i32>,
    #[serde(alias = "EndDate", alias = "endDate")]
    end_date: Option<String>,
    #[serde(alias = "Filter")]
    filter: Option<String>,
    #[serde(alias = "DataType", alias = "dataType")]
    data_type: Option<String>,
}

#[allow(clippy::too_many_arguments)]
async fn build_emby_stats_filter(
    state: &ApiState,
    days: Option<i32>,
    end_date: Option<&str>,
    include_extra_day: bool,
    user_id: Option<&str>,
    filter_csv: Option<&str>,
    apply_min_duration: bool,
    exclude_ignored_users: bool,
) -> AppResult<(NaiveDate, NaiveDate, PlaybackStatsFilter)> {
    let (from_date, to_date, start_utc, end_utc, tz) =
        resolve_emby_window(days, end_date, include_extra_day)?;
    let min_duration_secs = if apply_min_duration {
        state
            .playback_reporting
            .get_config()
            .await
            .effective_min_duration_secs()
    } else {
        0
    };
    Ok((
        from_date,
        to_date,
        PlaybackStatsFilter {
            start_utc: Some(start_utc),
            end_utc: Some(end_utc),
            tz_offset_mins: tz,
            user_id_raw: user_id.map(normalize_user_id_raw).filter(|s| !s.is_empty()),
            item_types: parse_csv_types(filter_csv),
            min_duration_secs,
            exclude_ignored_users,
        },
    ))
}

async fn emby_play_activity(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(q): Query<EmbyPlayActivityQuery>,
) -> AppResult<impl IntoResponse> {
    require_admin(&auth)?;
    let (from_date, to_date, filter) = build_emby_stats_filter(
        &state,
        q.days,
        q.end_date.as_deref(),
        false,
        None,
        q.filter.as_deref(),
        true,
        true,
    )
    .await?;
    let count_mode = q
        .data_type
        .as_deref()
        .is_some_and(|v| v.eq_ignore_ascii_case("count"));

    let rows =
        emby_db::repo::playback_reporting::query_daily_user_usage(&state.db, &filter, count_mode)
            .await?;
    let (user_names, _) = load_user_lookup(&state).await?;

    let mut by_user: HashMap<String, HashMap<String, i64>> = HashMap::new();
    for r in rows {
        by_user
            .entry(r.user_id_raw)
            .or_default()
            .insert(r.day, r.value);
    }
    // Emby's PlaybackReporting always appends an empty `labels_user` entry so
    // chart consumers receive the full date axis even when there are no plays.
    by_user.insert("labels_user".into(), HashMap::new());

    let mut date_keys = Vec::new();
    let mut cursor = from_date;
    while cursor <= to_date {
        date_keys.push(cursor.format("%Y-%m-%d").to_string());
        cursor += ChronoDuration::days(1);
    }

    let mut result: Vec<(String, Value)> = Vec::with_capacity(by_user.len());
    for (uid, usage_map) in by_user {
        let mut full_usage = BTreeMap::new();
        for d in &date_keys {
            full_usage.insert(d.clone(), usage_map.get(d).copied().unwrap_or(0));
        }
        let user_name = if uid == "labels_user" {
            "labels_user".to_string()
        } else {
            user_names.get(&uid).cloned().unwrap_or_else(|| uid.clone())
        };
        let sort_key = user_name.to_ascii_lowercase();
        result.push((
            sort_key,
            json!({
                "user_id": uid,
                "user_name": user_name,
                "user_usage": full_usage,
            }),
        ));
    }
    result.sort_by(|a, b| a.0.cmp(&b.0));
    let payload: Vec<Value> = result.into_iter().map(|(_, v)| v).collect();
    Ok(Json(payload))
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct EmbyFilteredWindowQuery {
    #[serde(alias = "UserId", alias = "UserID", alias = "userId")]
    user_id: Option<String>,
    #[serde(alias = "Days")]
    days: Option<i32>,
    #[serde(alias = "EndDate", alias = "endDate")]
    end_date: Option<String>,
    #[serde(alias = "Filter")]
    filter: Option<String>,
}

async fn emby_hourly_report(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(q): Query<EmbyFilteredWindowQuery>,
) -> AppResult<impl IntoResponse> {
    require_admin(&auth)?;
    let (_, _, filter) = build_emby_stats_filter(
        &state,
        q.days,
        q.end_date.as_deref(),
        true,
        q.user_id.as_deref(),
        q.filter.as_deref(),
        true,
        true,
    )
    .await?;
    let report =
        emby_db::repo::playback_reporting::accumulate_hourly_heatmap(&state.db, &filter).await?;
    Ok(Json(report))
}

async fn emby_breakdown_report(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(breakdown_type): Path<String>,
    Query(q): Query<EmbyFilteredWindowQuery>,
) -> AppResult<impl IntoResponse> {
    require_admin(&auth)?;
    let dimension = BreakdownDimension::parse(&breakdown_type).ok_or_else(|| {
        AppError::ValidationError(format!(
            "Unsupported BreakdownType '{breakdown_type}'. Expected one of: ItemType, PlaybackMethod, ClientName, DeviceName, UserId"
        ))
    })?;
    let (_, _, filter) = build_emby_stats_filter(
        &state,
        q.days,
        q.end_date.as_deref(),
        true,
        q.user_id.as_deref(),
        q.filter.as_deref(),
        true,
        true,
    )
    .await?;
    let rows =
        emby_db::repo::playback_reporting::query_breakdown(&state.db, &filter, dimension).await?;
    let user_names = if dimension == BreakdownDimension::UserId {
        load_user_lookup(&state).await?.0
    } else {
        HashMap::new()
    };

    let payload: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            let label = if dimension == BreakdownDimension::UserId {
                user_names
                    .get(&r.label)
                    .cloned()
                    .unwrap_or_else(|| "unknown".into())
            } else {
                r.label
            };
            json!({
                "label": label,
                "count": r.count,
                "time": r.time_secs,
            })
        })
        .collect();
    Ok(Json(payload))
}

async fn emby_top_media_report(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(q): Query<EmbyFilteredWindowQuery>,
    is_movies: bool,
) -> AppResult<impl IntoResponse> {
    require_admin(&auth)?;
    let (_, _, filter) = build_emby_stats_filter(
        &state,
        q.days,
        q.end_date.as_deref(),
        true,
        q.user_id.as_deref(),
        None,
        true,
        true,
    )
    .await?;
    let rows = if is_movies {
        emby_db::repo::playback_reporting::query_top_movies(&state.db, &filter, None).await?
    } else {
        emby_db::repo::playback_reporting::query_top_tv_shows(&state.db, &filter, None).await?
    };
    let payload: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            json!({
                "label": r.label,
                "count": r.count,
                "time": r.time_secs,
            })
        })
        .collect();
    Ok(Json(payload))
}

async fn emby_user_activity(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(q): Query<EmbyFilteredWindowQuery>,
) -> AppResult<impl IntoResponse> {
    require_admin(&auth)?;
    // Reference `ActivityRepository.GetUserReport` excludes UserList and does
    // not apply IgnoreSmallerThan.
    let (_, _, filter) = build_emby_stats_filter(
        &state,
        q.days,
        q.end_date.as_deref(),
        true,
        None,
        None,
        false,
        true,
    )
    .await?;
    let rows =
        emby_db::repo::playback_reporting::query_user_activity_summary(&state.db, &filter).await?;
    let (user_names, image_tags) = load_user_lookup(&state).await?;
    let now = Utc::now();

    let payload: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            let user_name = user_names
                .get(&r.user_id_raw)
                .cloned()
                .unwrap_or(r.user_name);
            let has_image = image_tags.contains_key(&r.user_id_raw);
            let ago_secs = (now - r.latest_date).num_seconds().max(0);
            let last_seen = format_emby_duration_summary(ago_secs, "just now");
            let total_play_time = format_emby_duration_summary(r.total_time_secs, "< 1m");
            let item_id_num = r.latest_item_id.unwrap_or(0);
            json!({
                "latest_date": r.latest_date.to_rfc3339(),
                "user_id": r.user_id_raw,
                "total_count": r.total_count,
                "total_time": r.total_time_secs,
                "item_name": r.latest_item_name,
                "client_name": r.latest_device_name,
                "item_id": item_id_num,
                "user_name": user_name,
                "has_image": has_image,
                "last_seen": last_seen,
                "total_play_time": total_play_time,
            })
        })
        .collect();
    Ok(Json(payload))
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct EmbyUserPlaylistQuery {
    #[serde(alias = "UserId", alias = "UserID", alias = "userId")]
    user_id: Option<String>,
    #[serde(alias = "AggregateData", alias = "aggregateData")]
    aggregate_data: Option<bool>,
    #[serde(alias = "FilterName", alias = "filterName")]
    filter_name: Option<String>,
    #[serde(alias = "Days")]
    days: Option<i32>,
    #[serde(alias = "EndDate", alias = "endDate")]
    end_date: Option<String>,
    #[serde(alias = "Filter")]
    filter: Option<String>,
}

async fn emby_user_playlist(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(q): Query<EmbyUserPlaylistQuery>,
) -> AppResult<impl IntoResponse> {
    require_admin(&auth)?;
    let (_, _, filter) = build_emby_stats_filter(
        &state,
        q.days,
        q.end_date.as_deref(),
        true,
        q.user_id.as_deref(),
        q.filter.as_deref(),
        true,
        false,
    )
    .await?;
    let rows = emby_db::repo::playback_reporting::query_user_playlist(
        &state.db,
        &filter,
        q.filter_name.as_deref(),
        q.aggregate_data.unwrap_or(false),
    )
    .await?;
    let (user_names, image_tags) = load_user_lookup(&state).await?;

    let payload: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            let user_name = user_names
                .get(&r.user_id_raw)
                .cloned()
                .unwrap_or_else(|| "unknown".into());
            let has_image = image_tags.contains_key(&r.user_id_raw);
            let item_id_num = r.item_id.unwrap_or(0);
            json!({
                "date": r.play_date,
                "time": r.play_time,
                "user_id": r.user_id_raw,
                "item_name": r.item_name,
                "item_id": item_id_num,
                "item_type": r.item_type,
                "duration": r.duration_secs.to_string(),
                "remote_address": r.remote_address,
                "user_name": user_name,
                "user_has_image": has_image,
            })
        })
        .collect();
    Ok(Json(payload))
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct EmbyDayItemsQuery {
    #[serde(alias = "Filter")]
    filter: Option<String>,
}

async fn emby_user_day_items(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((user_id_raw, date_str)): Path<(String, String)>,
    Query(q): Query<EmbyDayItemsQuery>,
) -> AppResult<impl IntoResponse> {
    require_admin(&auth)?;
    let tz = server_local_tz_offset_mins();
    let day = parse_naive_date(Some(&date_str), today_in_offset(tz))?;
    let (start_utc, end_utc) = local_date_range_to_utc(day, day, tz)?;
    let normalized_uid = normalize_user_id_raw(&user_id_raw);
    if normalized_uid.is_empty() {
        return Err(AppError::ValidationError("Invalid user_id".into()));
    }
    let cfg = state.playback_reporting.get_config().await;
    let filter = PlaybackStatsFilter {
        start_utc: Some(start_utc),
        end_utc: Some(end_utc),
        tz_offset_mins: tz,
        user_id_raw: Some(normalized_uid.clone()),
        item_types: parse_csv_types(q.filter.as_deref()),
        min_duration_secs: cfg.effective_min_duration_secs(),
        exclude_ignored_users: false,
    };
    let rows = emby_db::repo::playback_reporting::query_user_day_items(&state.db, &filter).await?;
    let (user_names, image_tags) = load_user_lookup(&state).await?;
    let user_name = user_names
        .get(&normalized_uid)
        .cloned()
        .unwrap_or_else(|| "unknown".into());
    let has_image = image_tags.contains_key(&normalized_uid);

    let tz_delta = ChronoDuration::minutes(i64::from(tz));
    let activity: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            let local_started = r.started_at + tz_delta;
            json!({
                "Time": local_started.format("%H:%M").to_string(),
                "Id": r.item_id.map(|id| id.to_string()).unwrap_or_default(),
                "Name": r.item_name,
                "Type": r.item_type,
                "Client": r.client_name,
                "Method": r.playback_method,
                "Device": r.device_name,
                "Duration": r.net_duration_secs.to_string(),
                "RowId": r.id.to_string(),
                "RemoteAddress": r.remote_address,
            })
        })
        .collect();

    Ok(Json(json!({
        "has_image": has_image,
        "user_name": user_name,
        "user_id": user_id_raw,
        "activity": activity,
    })))
}

async fn emby_user_list(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
) -> AppResult<impl IntoResponse> {
    require_admin(&auth)?;
    let users = emby_db::repo::users::get_all(&state.db).await?;
    let ignored: HashSet<String> = emby_db::repo::playback_reporting::list_ignored_users(&state.db)
        .await?
        .into_iter()
        .collect();
    let payload: Vec<Value> = users
        .into_iter()
        .map(|u| {
            let id = uuid_to_raw(u.id);
            let in_list = ignored.contains(&id);
            json!({
                "name": u.name,
                "id": id,
                "in_list": in_list,
            })
        })
        .collect();
    Ok(Json(payload))
}

async fn emby_user_manage(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((action, id)): Path<(String, String)>,
) -> AppResult<impl IntoResponse> {
    require_admin(&auth)?;
    match action.trim().to_ascii_lowercase().as_str() {
        "add" => {
            emby_db::repo::playback_reporting::add_ignored_user(&state.db, &id).await?;
            Ok(Json(json!(1)))
        }
        "remove" => {
            emby_db::repo::playback_reporting::remove_ignored_user(&state.db, &id).await?;
            Ok(Json(json!(1)))
        }
        "remove_unknown" => {
            let removed =
                emby_db::repo::playback_reporting::delete_unknown_users(&state.db).await?;
            Ok(Json(json!(removed)))
        }
        other => Err(AppError::ValidationError(format!(
            "Unsupported action '{other}'. Expected add, remove, or remove_unknown"
        ))),
    }
}

async fn emby_type_filter_list(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
) -> AppResult<impl IntoResponse> {
    require_admin(&auth)?;
    let types = emby_db::repo::playback_reporting::query_type_filter_list(&state.db).await?;
    Ok(Json(types))
}

async fn emby_session_list(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
) -> AppResult<impl IntoResponse> {
    require_admin(&auth)?;
    let rows = state.active_sessions_snapshot().await?;
    let (user_names, image_tags) = load_user_lookup(&state).await?;
    let item_ids: Vec<i64> = rows
        .iter()
        .filter_map(|r| r.now_playing_item_id)
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let items_map: HashMap<i64, emby_db::models::MediaItemRow> = if item_ids.is_empty() {
        HashMap::new()
    } else {
        emby_db::repo::items::get_by_ids(&state.db, &item_ids)
            .await?
            .into_iter()
            .map(|i| (i.id, i))
            .collect()
    };
    let now = Utc::now();

    let payload: Vec<Value> = rows
        .into_iter()
        .map(|s| {
            let user_id_raw = s.user_id.map(uuid_to_raw);
            let user_name = user_id_raw
                .as_deref()
                .and_then(|id| user_names.get(id))
                .cloned()
                .unwrap_or_default();
            let image_tag = user_id_raw
                .as_deref()
                .and_then(|id| image_tags.get(id))
                .cloned();
            let now_playing = s
                .now_playing_item_id
                .and_then(|id| items_map.get(&id))
                .map(|item| {
                    json!({
                        "Id": item.id.to_string(),
                        "Name": item.name,
                        "Type": item.r#type,
                        "RunTimeTicks": item.run_time_ticks,
                    })
                });
            let elapsed = (now - s.last_activity_date).num_seconds().max(0);
            let days = elapsed / 86_400;
            let hours = (elapsed % 86_400) / 3600;
            let mins = (elapsed % 3600) / 60;
            let secs = elapsed % 60;
            let last_active = format!("{days:02}.{hours:02}:{mins:02}:{secs:02}");
            let app_icon = s
                .capabilities
                .get("IconUrl")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            let play_state = crate::routes::sessions::session_player_state(&s);
            let transcoding_info = Some(s.device_id.as_str())
                .filter(|d| !d.trim().is_empty())
                .and_then(|dev_id| {
                    let wanted_item = s.now_playing_item_id.map(|id| id.to_string());
                    state
                        .transcode_manager
                        .active_tasks
                        .iter()
                        .find(|entry| {
                            let task = entry.value();
                            task.device_id == dev_id
                                && wanted_item
                                    .as_deref()
                                    .is_none_or(|wanted| task.item_id == wanted)
                        })
                        .map(|entry| {
                            let task = entry.value();
                            json!({
                                "IsVideoDirect": task.is_remux_only,
                                "IsAudioDirect": task.is_remux_only,
                                "TranscodeReasons": [],
                            })
                        })
                })
                .unwrap_or(Value::Null);
            json!({
                "TranscodingInfo": transcoding_info,
                "PlayState": play_state,
                "NowPlayingItem": now_playing,
                "device_name": s.device_name.unwrap_or_default(),
                "client_name": s.client_name.unwrap_or_default(),
                "app_icon": app_icon,
                "app_version": s.app_version.or(s.client_version).unwrap_or_default(),
                "has_user": s.user_id.is_some(),
                "user_id": user_id_raw.unwrap_or_default(),
                "user_name": user_name,
                "has_image": image_tag,
                "remote_address": s.remote_end_point.unwrap_or_default(),
                "last_active": last_active,
            })
        })
        .collect();
    Ok(Json(payload))
}

// ── Linlang Admin UI `/Linlang/PlaybackStats/*` Handlers ────────

type AdminDateBounds = (
    Option<NaiveDate>,
    Option<NaiveDate>,
    Option<DateTime<Utc>>,
    Option<DateTime<Utc>>,
);

fn build_admin_date_bounds(days: Option<i32>, tz_offset_mins: i32) -> AppResult<AdminDateBounds> {
    let d = days.unwrap_or(30);
    if d <= 0 {
        return Ok((None, None, None, None));
    }
    let clamped = d.clamp(1, 3650);
    let to_date = today_in_offset(tz_offset_mins);
    let from_date = to_date - ChronoDuration::days(i64::from(clamped - 1));
    let (start_utc, end_utc) = local_date_range_to_utc(from_date, to_date, tz_offset_mins)?;
    Ok((
        Some(from_date),
        Some(to_date),
        Some(start_utc),
        Some(end_utc),
    ))
}

fn daily_trend(
    rows: Vec<DailyTotalRow>,
    from_date: Option<NaiveDate>,
    to_date: Option<NaiveDate>,
) -> Vec<PlaybackDailyPoint> {
    let (Some(mut day), Some(end)) = (from_date, to_date) else {
        return rows
            .into_iter()
            .map(|row| PlaybackDailyPoint {
                date: row.day,
                play_count: row.play_count,
                duration_secs: row.total_duration_secs,
            })
            .collect();
    };

    // Zero-fill missing days only for a finite window.
    let totals: HashMap<_, _> = rows
        .into_iter()
        .map(|row| (row.day, (row.play_count, row.total_duration_secs)))
        .collect();
    let mut points = Vec::new();
    while day <= end {
        let date = day.format("%Y-%m-%d").to_string();
        let (play_count, duration_secs) = totals.get(&date).copied().unwrap_or_default();
        points.push(PlaybackDailyPoint {
            date,
            play_count,
            duration_secs,
        });
        day += ChronoDuration::days(1);
    }
    points
}

async fn available_users(state: &ApiState) -> AppResult<Vec<PlaybackStatsUserOption>> {
    let users = emby_db::repo::users::get_all(&state.db).await?;
    Ok(users
        .into_iter()
        .map(|user| PlaybackStatsUserOption {
            id: uuid_to_raw(user.id),
            name: user.name,
        })
        .collect())
}

fn top_users(mut rows: Vec<UserActivitySummaryRow>) -> Vec<PlaybackUserRank> {
    rows.sort_by_key(|row| std::cmp::Reverse(row.total_time_secs));
    rows.into_iter()
        .take(10)
        .map(|row| PlaybackUserRank {
            user_id: row.user_id_raw,
            user_name: row.user_name,
            play_count: row.total_count,
            duration_secs: row.total_time_secs,
            last_played_at: row.latest_date,
            last_item_name: row.latest_item_name,
        })
        .collect()
}

fn breakdown(rows: Vec<BreakdownRow>) -> Vec<PlaybackBreakdownItem> {
    rows.into_iter()
        .take(10)
        .map(|row| PlaybackBreakdownItem {
            label: row.label,
            count: row.count,
            duration_secs: row.time_secs,
        })
        .collect()
}

fn media_ranking(rows: Vec<MediaRankingRow>) -> Vec<PlaybackMediaRank> {
    rows.into_iter()
        .map(|row| PlaybackMediaRank {
            label: row.label,
            item_id: row.item_id.map(|id| id.to_string()).unwrap_or_default(),
            count: row.count,
            duration_secs: row.time_secs,
        })
        .collect()
}

fn asset_bucket(row: AssetBucketRow) -> LibraryAssetBucket {
    LibraryAssetBucket {
        label: row.label,
        count: row.count,
    }
}

async fn admin_summary(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(q): Query<PlaybackStatsSummaryQuery>,
) -> AppResult<Json<PlaybackStatsSummary>> {
    require_admin(&auth)?;
    let tz = clamp_tz_offset_mins(q.tz_offset_minutes.unwrap_or(0));
    let (from_date, to_date, start_utc, end_utc) = build_admin_date_bounds(q.days, tz)?;
    let cfg = state.playback_reporting.get_config().await;
    let item_types = parse_csv_types(q.item_type.as_deref());
    let filter = PlaybackStatsFilter {
        start_utc,
        end_utc,
        tz_offset_mins: tz,
        user_id_raw: q
            .user_id
            .as_deref()
            .map(normalize_user_id_raw)
            .filter(|s| !s.is_empty()),
        item_types: item_types.clone(),
        min_duration_secs: cfg.effective_min_duration_secs(),
        exclude_ignored_users: true,
    };

    let (
        totals,
        daily_raw,
        hourly_heatmap,
        top_movies,
        top_shows,
        user_rows,
        by_client,
        by_device,
        by_method,
        by_item_type,
        library_assets,
        available_types,
    ) = tokio::try_join!(
        emby_db::repo::playback_reporting::query_overview_totals(&state.db, &filter),
        emby_db::repo::playback_reporting::query_daily_totals(&state.db, &filter),
        emby_db::repo::playback_reporting::accumulate_hourly_heatmap(&state.db, &filter),
        emby_db::repo::playback_reporting::query_top_movies(&state.db, &filter, Some(10)),
        emby_db::repo::playback_reporting::query_top_tv_shows(&state.db, &filter, Some(10)),
        emby_db::repo::playback_reporting::query_user_activity_summary_with_limit(
            &state.db,
            &filter,
            Some(10),
        ),
        emby_db::repo::playback_reporting::query_breakdown_with_limit(
            &state.db,
            &filter,
            BreakdownDimension::ClientName,
            Some(10),
        ),
        emby_db::repo::playback_reporting::query_breakdown_with_limit(
            &state.db,
            &filter,
            BreakdownDimension::DeviceName,
            Some(10),
        ),
        emby_db::repo::playback_reporting::query_breakdown_with_limit(
            &state.db,
            &filter,
            BreakdownDimension::PlaybackMethod,
            Some(10),
        ),
        emby_db::repo::playback_reporting::query_breakdown_with_limit(
            &state.db,
            &filter,
            BreakdownDimension::ItemType,
            Some(10),
        ),
        state
            .playback_reporting
            .get_or_query_library_assets(&state.db),
        emby_db::repo::playback_reporting::query_type_filter_list(&state.db),
    )?;

    let daily_trend = daily_trend(daily_raw, from_date, to_date);
    let users = available_users(&state).await?;

    // Hide Movie/Episode ranking sections only when user explicitly filtered
    // exclusively to an incompatible media type.
    let show_movies =
        item_types.is_empty() || item_types.iter().any(|t| t.eq_ignore_ascii_case("Movie"));
    let show_episodes =
        item_types.is_empty() || item_types.iter().any(|t| t.eq_ignore_ascii_case("Episode"));

    Ok(Json(PlaybackStatsSummary {
        enabled: cfg.enabled,
        totals: PlaybackStatsTotals {
            total_plays: totals.total_plays,
            total_duration_secs: totals.total_duration_secs,
            active_users: totals.active_users,
            direct_play_count: totals.direct_play_count,
            direct_stream_count: totals.direct_stream_count,
            transcode_count: totals.transcode_count,
            other_method_count: totals.other_method_count,
        },
        daily_trend,
        hourly_heatmap,
        top_movies: if show_movies {
            media_ranking(top_movies)
        } else {
            Vec::new()
        },
        top_shows: if show_episodes {
            media_ranking(top_shows)
        } else {
            Vec::new()
        },
        top_users: top_users(user_rows),
        by_client: breakdown(by_client),
        by_device: breakdown(by_device),
        by_method: breakdown(by_method),
        by_item_type: breakdown(by_item_type),
        library_assets: LibraryAssetSummary {
            movie_count: library_assets.movie_count,
            series_count: library_assets.series_count,
            episode_count: library_assets.episode_count,
            total_runtime_ticks: library_assets.total_runtime_ticks,
            local_storage_bytes: library_assets.local_storage_bytes,
            by_resolution: library_assets
                .by_resolution
                .into_iter()
                .map(asset_bucket)
                .collect(),
            by_video_codec: library_assets
                .by_video_codec
                .into_iter()
                .map(asset_bucket)
                .collect(),
        },
        users,
        item_types: available_types,
    }))
}

async fn admin_history(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(q): Query<PlaybackHistoryQuery>,
) -> AppResult<Json<PlaybackHistoryPage>> {
    require_admin(&auth)?;
    let tz = clamp_tz_offset_mins(q.tz_offset_minutes.unwrap_or(0));
    let (_, _, start_utc, end_utc) = build_admin_date_bounds(q.days, tz)?;
    let cfg = state.playback_reporting.get_config().await;
    let filter = PlaybackHistoryFilter {
        stats: PlaybackStatsFilter {
            start_utc,
            end_utc,
            tz_offset_mins: tz,
            user_id_raw: q
                .user_id
                .as_deref()
                .map(normalize_user_id_raw)
                .filter(|s| !s.is_empty()),
            item_types: parse_csv_types(q.item_type.as_deref()),
            min_duration_secs: cfg.effective_min_duration_secs(),
            exclude_ignored_users: false,
        },
        search: q.search,
        client_name: q.client,
        device_name: q.device,
        remote_address: q.remote_address,
        start_index: q.start_index.unwrap_or(0).max(0),
        limit: q.limit.unwrap_or(30).clamp(1, 200),
    };
    let (rows, total) =
        emby_db::repo::playback_reporting::query_history_page(&state.db, &filter).await?;
    let items = rows
        .into_iter()
        .map(|row| PlaybackHistoryEntry {
            id: row.id,
            started_at: row.started_at,
            user_id: row.user_id_raw,
            user_name: row.user_name,
            item_id: row.item_id.map(|id| id.to_string()).unwrap_or_default(),
            item_type: row.item_type,
            item_name: row.item_name,
            series_name: row.series_name,
            playback_method: row.playback_method,
            client_name: row.client_name,
            device_name: row.device_name,
            remote_address: row.remote_address,
            play_duration_secs: row.play_duration_secs,
            pause_duration_secs: row.pause_duration_secs,
            net_duration_secs: row.net_duration_secs,
        })
        .collect();
    Ok(Json(PlaybackHistoryPage {
        items,
        total_record_count: total,
    }))
}

async fn admin_delete_history_item(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<i64>,
) -> AppResult<impl IntoResponse> {
    require_admin(&auth)?;
    let deleted = emby_db::repo::playback_reporting::delete_activity(&state.db, id).await?;
    if !deleted {
        return Err(AppError::NotFound(format!(
            "Playback activity record {id} not found"
        )));
    }
    Ok(StatusCode::NO_CONTENT)
}

fn settings_view(
    cfg: PlaybackReportingConfig,
    ignored_user_ids: Vec<String>,
    available_users: Option<Vec<PlaybackStatsUserOption>>,
) -> PlaybackStatsSettings {
    PlaybackStatsSettings {
        enabled: cfg.enabled,
        retention_days: cfg.retention_days,
        ignore_short_plays: cfg.ignore_short_plays,
        min_duration_secs: cfg.min_duration_secs,
        ignored_user_ids,
        available_users,
    }
}

async fn admin_get_settings(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
) -> AppResult<Json<PlaybackStatsSettings>> {
    require_admin(&auth)?;
    let cfg = state.playback_reporting.get_config().await;
    let ignored_user_ids = emby_db::repo::playback_reporting::list_ignored_users(&state.db).await?;
    let users = available_users(&state).await?;
    Ok(Json(settings_view(cfg, ignored_user_ids, Some(users))))
}

async fn admin_update_settings(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Json(body): Json<UpdatePlaybackStatsSettingsPayload>,
) -> AppResult<Json<PlaybackStatsSettings>> {
    require_admin(&auth)?;
    let next = PlaybackReportingConfig {
        enabled: body.enabled,
        retention_days: body.retention_days,
        ignore_short_plays: body.ignore_short_plays,
        min_duration_secs: body.min_duration_secs,
    };
    let saved = state
        .playback_reporting
        .save_settings(
            &state.db,
            next,
            body.ignored_user_ids.as_deref(),
            state.inner.playback_reporting_queue.as_ref(),
        )
        .await?;
    let ignored_user_ids = emby_db::repo::playback_reporting::list_ignored_users(&state.db).await?;
    Ok(Json(settings_view(saved, ignored_user_ids, None)))
}

async fn admin_cleanup(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Json(body): Json<PlaybackStatsCleanupRequest>,
) -> AppResult<Json<PlaybackStatsCleanupResult>> {
    require_admin(&auth)?;
    let deleted = match body.mode.trim().to_ascii_lowercase().as_str() {
        "expired" => {
            let cfg = state.playback_reporting.get_config().await;
            if cfg.retention_days <= 0 {
                0
            } else {
                let cutoff = Utc::now() - ChronoDuration::days(i64::from(cfg.retention_days));
                emby_db::repo::playback_reporting::delete_older_than_batched(
                    &state.db, cutoff, 1_000, None,
                )
                .await?
            }
        }
        "unknown_users" => {
            emby_db::repo::playback_reporting::delete_unknown_users(&state.db).await?
        }
        other => {
            return Err(AppError::ValidationError(format!(
                "Unsupported cleanup mode '{other}'. Expected 'expired' or 'unknown_users'"
            )));
        }
    };
    Ok(Json(PlaybackStatsCleanupResult {
        deleted_count: deleted,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn admin_trend_fills_only_bounded_windows() -> Result<(), Box<dyn std::error::Error>> {
        let rows = vec![DailyTotalRow {
            day: "2024-03-01".into(),
            play_count: 2,
            total_duration_secs: 180,
        }];
        let from = "2024-02-29".parse::<NaiveDate>()?;
        let to = "2024-03-01".parse::<NaiveDate>()?;
        let point = json!({"Date": "2024-03-01", "PlayCount": 2, "DurationSecs": 180});
        assert_eq!(
            serde_json::to_value(daily_trend(rows.clone(), Some(from), Some(to)))?,
            json!([{"Date": "2024-02-29", "PlayCount": 0, "DurationSecs": 0}, point])
        );
        assert_eq!(
            serde_json::to_value(daily_trend(rows, None, None))?,
            json!([point])
        );
        Ok(())
    }

    #[test]
    fn admin_settings_distinguish_no_users_from_omitted_users() -> serde_json::Result<()> {
        let cfg = PlaybackReportingConfig::default();
        let get = serde_json::to_value(settings_view(cfg.clone(), vec![], Some(vec![])))?;
        let post = serde_json::to_value(settings_view(cfg, vec![], None))?;
        assert_eq!(get["AvailableUsers"], json!([]));
        assert!(post.get("AvailableUsers").is_none());
        assert_eq!(post["IgnoredUserIds"], json!([]));
        Ok(())
    }

    #[test]
    fn local_day_uses_next_midnight_as_exclusive_end() -> AppResult<()> {
        let day = parse_naive_date(Some("2024-02-29"), NaiveDate::MIN)?;
        let (start, end) = local_date_range_to_utc(day, day, 480)?;
        assert_eq!(start.to_rfc3339(), "2024-02-28T16:00:00+00:00");
        assert_eq!(end.to_rfc3339(), "2024-02-29T16:00:00+00:00");
        Ok(())
    }

    #[test]
    fn local_date_range_rejects_unrepresentable_utc_bounds() {
        for (day, offset) in [(NaiveDate::MAX, 0), (NaiveDate::MIN, 60)] {
            assert!(matches!(
                local_date_range_to_utc(day, day, offset),
                Err(AppError::ValidationError(_))
            ));
        }
    }
}
