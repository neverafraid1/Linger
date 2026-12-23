//! Administrator-driven migration from another Emby server.
//!
//! The preview endpoint exposes selectable libraries and users. The import
//! endpoint creates a persistent background job that streams source Emby items
//! directly into Linlang after verifying physical file presence on disk (no
//! pre-scan), then imports artwork, collections, users, watch state, playlists,
//! and Playback Reporting history.

use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::{Arc, LazyLock, Weak},
    time::{Duration, Instant},
};

use axum::{
    Json, Router,
    extract::{Extension, Path as AxumPath, State},
    http::{StatusCode, header},
    routing::{delete, post},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use chrono::{DateTime, Utc};
use futures_util::StreamExt;
use reqwest::{Client, Url};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::{Mutex, Semaphore};
use uuid::Uuid;

use emby_core::error::{AppError, AppResult};
use emby_core::jobs::CancelReason;
use emby_db::repo::{
    collections, import_jobs,
    items::{self, MediaItemUpdate},
    people::{self, PersonStub},
};

use crate::{
    middleware::auth::AuthenticatedUser,
    routes::{images, library, system, users},
    state::ApiState,
};

pub(super) const SOURCE_PAGE_SIZE: usize = 250;
pub(super) const PERSON_BATCH_SIZE: usize = 100;
pub(super) const PERSON_ITEM_BATCH_SIZE: usize = 50;
pub(super) const IMPORT_IMAGE_CONCURRENCY: usize = 8;
pub(super) const ARTWORK_PIPELINE_BUFFER: usize = 32;
pub(super) const MAX_SOURCE_IMAGE_BYTES: usize = 64 * 1024 * 1024;
pub(super) const PREVIEW_IMAGE_SIZE: u32 = 96;
pub(super) const MAX_PREVIEW_IMAGE_BYTES: usize = 512 * 1024;
pub(super) const SOURCE_ITEM_FIELDS: &str = "Path,ParentId,SeriesId,SeriesName,SeasonName,ProviderIds,Overview,Taglines,OriginalTitle,SortName,ForcedSortName,DateCreated,PremiereDate,EndDate,ProductionYear,ProductionLocations,CommunityRating,CriticRating,OfficialRating,Status,AirDays,AirTime,RunTimeTicks,IndexNumber,ParentIndexNumber,People,Genres,Studios,Tags,ExternalUrls,RemoteTrailers,LockedFields,MediaSources,MediaStreams,Chapters,Width,Height,Size,Container,ImageTags,BackdropImageTags";
pub(super) const SOURCE_PERSON_FIELDS: &str =
    "ProviderIds,Overview,ExternalUrls,ImageTags,DateCreated,PremiereDate,ProductionLocations";
pub(super) const SOURCE_COLLECTION_FIELDS: &str =
    "ProviderIds,Overview,LockedFields,ImageTags,BackdropImageTags";
pub(super) const SOURCE_COLLECTION_MEMBER_FIELDS: &str =
    "Path,ProviderIds,SeriesId,ParentIndexNumber,IndexNumber";

mod artwork_people;
mod client;
mod engine;
mod mapping;
mod resolver;
mod user_sync;

#[cfg(test)]
mod tests;

use artwork_people::*;
use client::*;
use engine::*;
use mapping::*;
use resolver::*;
use user_sync::*;

type ImportCancellation = tokio::sync::watch::Receiver<Option<CancelReason>>;

pub fn router() -> Router<ApiState> {
    Router::new()
        .route("/Linlang/Import/Emby/Preview", post(preview))
        .route("/Linlang/Import/Emby", post(import).get(list_jobs))
        .route("/Linlang/Import/Emby/{id}", delete(delete_job))
        .route("/Linlang/Import/Emby/{id}/Cancel", post(cancel_job))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(super) struct SourceConnectionRequest {
    pub(super) server_url: String,
    pub(super) api_key: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(super) struct MigrationRequest {
    pub(super) server_url: String,
    pub(super) api_key: String,
    #[serde(default)]
    pub(super) expected_server_id: Option<String>,
    #[serde(default)]
    pub(super) library_ids: Vec<String>,
    #[serde(default)]
    pub(super) user_ids: Vec<String>,
    #[serde(default)]
    pub(super) import_all_libraries: bool,
    #[serde(default)]
    pub(super) import_all_users: bool,
    #[serde(default)]
    pub(super) path_mappings: Vec<PathMapping>,
    #[serde(default)]
    pub(super) user_mappings: Vec<UserMapping>,
    #[serde(default)]
    pub(super) import_user_data: bool,
    #[serde(default)]
    pub(super) import_playlists: bool,
    #[serde(default)]
    pub(super) replace_existing_playlists: bool,
    #[serde(default)]
    pub(super) import_playback_history: bool,
    #[serde(default)]
    pub(super) playback_history_days: Option<i32>,
    #[serde(default)]
    pub(super) source_tz_offset_minutes: Option<i32>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
pub(super) struct UserMapping {
    pub(super) source_user_id: String,
    pub(super) target_user_id: Option<Uuid>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
pub(super) struct PathMapping {
    pub(super) from: String,
    pub(super) to: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "PascalCase")]
pub(super) struct TargetUserSummary {
    pub(super) id: Uuid,
    pub(super) name: String,
    pub(super) is_administrator: bool,
    pub(super) is_disabled: bool,
    pub(super) source_server_id: Option<String>,
    pub(super) source_user_id: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "PascalCase")]
pub(super) struct SourceLibrary {
    pub(super) id: String,
    pub(super) guid: Option<String>,
    pub(super) item_id: String,
    pub(super) primary_image_item_id: Option<String>,
    pub(super) primary_image_tag: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) primary_image_data_url: Option<String>,
    pub(super) name: String,
    pub(super) collection_type: String,
    pub(super) locations: Vec<String>,
    #[serde(default)]
    pub(super) missing_locations: Vec<String>,
    pub(super) library_options: Value,
    pub(super) supported: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "PascalCase")]
pub(super) struct SourceUser {
    pub(super) id: String,
    pub(super) name: String,
    pub(super) has_password: bool,
    pub(super) primary_image_tag: Option<String>,
    pub(super) policy: Value,
    pub(super) configuration: Value,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "PascalCase")]
pub(super) struct MigrationPreview {
    pub(super) server_name: String,
    pub(super) server_version: String,
    pub(super) server_id: String,
    pub(super) libraries: Vec<SourceLibrary>,
    pub(super) users: Vec<SourceUser>,
    pub(super) existing_users: Vec<TargetUserSummary>,
    pub(super) playback_reporting_available: bool,
    pub(super) current_playback_retention_days: i32,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(rename_all = "PascalCase")]
pub(super) struct ModuleSummary {
    pub(super) imported: usize,
    pub(super) linked: usize,
    pub(super) deferred: usize,
    pub(super) skipped: usize,
    pub(super) failed: usize,
}

impl ModuleSummary {
    pub(super) fn merge_from(&mut self, other: &Self) {
        self.imported += other.imported;
        self.linked += other.linked;
        self.deferred += other.deferred;
        self.skipped += other.skipped;
        self.failed += other.failed;
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(rename_all = "PascalCase")]
pub(super) struct MigrationSummary {
    pub(super) libraries: ModuleSummary,
    pub(super) collections: ModuleSummary,
    pub(super) users: ModuleSummary,
    pub(super) user_data: ModuleSummary,
    pub(super) playlists: ModuleSummary,
    pub(super) playback_history: ModuleSummary,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(rename_all = "PascalCase")]
pub(super) struct MigrationProgress {
    pub(super) phase: String,
    pub(super) current_name: Option<String>,
    pub(super) current_type: Option<String>,
    pub(super) processed: usize,
    pub(super) total: usize,
    pub(super) imported: usize,
    pub(super) skipped: usize,
    pub(super) failed: usize,
    pub(super) message: String,
    pub(super) done: bool,
    #[serde(default)]
    pub(super) cancelled: bool,
    pub(super) error: Option<String>,
    #[serde(default)]
    pub(super) summary: MigrationSummary,
}

impl MigrationProgress {
    pub(super) fn enter_phase(
        &mut self,
        phase: &str,
        current_name: Option<&str>,
        current_type: Option<&str>,
        message: impl Into<String>,
    ) {
        self.phase = phase.into();
        self.current_name = current_name.map(str::to_owned);
        self.current_type = current_type.map(str::to_owned);
        self.message = message.into();
    }

    pub(super) fn fail(&mut self, message: impl Into<String>) {
        let message = message.into();
        self.phase = "error".into();
        self.message = message.clone();
        self.error = Some(message);
        self.cancelled = false;
        self.done = true;
    }

    pub(super) fn cancel(&mut self, reason: CancelReason) {
        self.phase = "cancelled".into();
        self.current_name = None;
        self.current_type = None;
        (self.message, self.error) = match reason {
            CancelReason::UserRequested => ("已手动停止导入任务".into(), None),
            CancelReason::ServerShutdown => (
                "服务关闭导致导入中断".into(),
                Some(format!("{}: Linlang shutting down", reason.code())),
            ),
        };
        self.cancelled = true;
        self.done = true;
    }
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
pub(super) struct ImportAccepted {
    pub(super) id: Uuid,
    pub(super) state: &'static str,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
pub(super) struct ImportJobDetails {
    #[serde(flatten)]
    pub(super) job: import_jobs::EmbyImportJobRow,
    pub(super) libraries: Vec<import_jobs::EmbyImportJobLibraryRow>,
}

pub(super) fn reject_self_source_server(
    source_server_id: &str,
    own_server_id: &str,
) -> AppResult<()> {
    if source_server_id.eq_ignore_ascii_case(own_server_id) {
        return Err(AppError::ValidationError(
            "不能将当前 Linlang 实例自身作为迁移源，请填写源 Emby 服务器地址".into(),
        ));
    }
    Ok(())
}

pub(super) async fn populate_missing_locations(libraries: &mut [SourceLibrary]) {
    for library in libraries {
        library.missing_locations.clear();
        if !library.supported {
            continue;
        }
        let mut seen = HashSet::new();
        for location in &library.locations {
            let trimmed = location.trim();
            if trimmed.is_empty() || !seen.insert(trimmed.to_owned()) {
                continue;
            }
            let is_dir = tokio::fs::metadata(trimmed)
                .await
                .is_ok_and(|meta| meta.is_dir());
            if !is_dir {
                library.missing_locations.push(trimmed.to_owned());
            }
        }
    }
}

pub(super) async fn preview(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Json(request): Json<SourceConnectionRequest>,
) -> AppResult<Json<MigrationPreview>> {
    require_admin(&auth)?;
    let source = SourceEmby::new(&request.server_url, &request.api_key)?;
    let mut preview = source.preview_with_images().await?;
    reject_self_source_server(&preview.server_id, &state.inner.config.server_id)?;
    populate_missing_locations(&mut preview.libraries).await;
    let existing_users = emby_db::repo::users::list_migration_targets(&state.db)
        .await?
        .into_iter()
        .map(|u| TargetUserSummary {
            id: u.id,
            name: u.name,
            is_administrator: u
                .policy
                .get("IsAdministrator")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            is_disabled: u.is_disabled,
            source_server_id: u.source_server_id,
            source_user_id: u.source_user_id,
        })
        .collect();
    preview.existing_users = existing_users;
    preview.current_playback_retention_days =
        state.playback_reporting.get_config().await.retention_days;
    Ok(Json(preview))
}

fn preview_image_data_url(image: DownloadedImage) -> Option<String> {
    if image.bytes.is_empty() || image.bytes.len() > MAX_PREVIEW_IMAGE_BYTES {
        return None;
    }
    let content_type = match image.content_type.as_deref() {
        Some("image/png") => "image/png",
        Some("image/webp") => "image/webp",
        Some("image/gif") => "image/gif",
        Some("image/avif") => "image/avif",
        _ => "image/jpeg",
    };
    Some(format!(
        "data:{content_type};base64,{}",
        STANDARD.encode(image.bytes)
    ))
}

pub(super) async fn import(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Json(request): Json<MigrationRequest>,
) -> AppResult<(StatusCode, Json<ImportAccepted>)> {
    require_admin(&auth)?;
    let has_libraries = request.import_all_libraries || !request.library_ids.is_empty();
    let has_users = request.import_all_users || !request.user_ids.is_empty();
    let has_user_modules =
        request.import_user_data || request.import_playlists || request.import_playback_history;
    if !has_libraries && !has_users {
        return Err(AppError::ValidationError(
            "Select at least one library or user".into(),
        ));
    }
    if has_user_modules && !has_users {
        return Err(AppError::ValidationError(
            "Select at least one user when importing user data, playlists, or playback history"
                .into(),
        ));
    }
    if let Some(days) = request.playback_history_days
        && !(0..=3650).contains(&days)
    {
        return Err(AppError::ValidationError(
            "PlaybackHistoryDays must be between 0 and 3650".into(),
        ));
    }
    if let Some(tz) = request.source_tz_offset_minutes
        && !(-720..=840).contains(&tz)
    {
        return Err(AppError::ValidationError(
            "SourceTzOffsetMinutes must be between -720 and 840".into(),
        ));
    }

    // Synchronous user-mapping validation BEFORE creating the background job.
    let selected_user_set: HashSet<&str> = request.user_ids.iter().map(String::as_str).collect();
    let mut seen_source_users = HashSet::new();
    let mut seen_target_users = HashSet::new();
    let mut target_user_ids_to_verify = Vec::new();
    for mapping in &request.user_mappings {
        let src = mapping.source_user_id.trim();
        if src.is_empty() {
            return Err(AppError::ValidationError(
                "UserMappings.SourceUserId must not be empty".into(),
            ));
        }
        if !seen_source_users.insert(src.to_owned()) {
            return Err(AppError::ValidationError(format!(
                "Duplicate UserMappings entry for source user {src}"
            )));
        }
        if !request.import_all_users && !selected_user_set.contains(src) {
            return Err(AppError::ValidationError(format!(
                "UserMappings references unselected source user {src}"
            )));
        }
        if let Some(target_id) = mapping.target_user_id {
            if !seen_target_users.insert(target_id) {
                return Err(AppError::ValidationError(
                    "Multiple source users cannot map to the same Linlang target user".into(),
                ));
            }
            target_user_ids_to_verify.push(target_id);
        }
    }
    if !target_user_ids_to_verify.is_empty() {
        let existing_names =
            emby_db::repo::users::get_names_by_ids(&state.db, &target_user_ids_to_verify).await?;
        let existing_ids: HashSet<Uuid> = existing_names.into_iter().map(|(id, _)| id).collect();
        for target_id in target_user_ids_to_verify {
            if !existing_ids.contains(&target_id) {
                return Err(AppError::ValidationError(format!(
                    "Mapped Linlang target user {target_id} does not exist"
                )));
            }
        }
    }
    if let Some(expected_srv) = request
        .expected_server_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        && !request.import_all_users
        && !request.user_ids.is_empty()
    {
        let mapping_by_source: HashMap<String, Option<Uuid>> = request
            .user_mappings
            .iter()
            .map(|m| (m.source_user_id.trim().to_owned(), m.target_user_id))
            .collect();
        validate_effective_user_targets(
            &state.db,
            expected_srv,
            &request.user_ids,
            &mapping_by_source,
        )
        .await?;
    }

    let source = SourceEmby::new(&request.server_url, &request.api_key)?;
    let mappings = validate_path_mappings(request.path_mappings.clone())?;
    let permit = state.try_begin_emby_migration()?;
    let scope = match (has_libraries, has_users, has_user_modules) {
        (true, true, true) => "Full",
        (true, true, false) => "LibrariesAndUsers",
        (true, false, _) => "Libraries",
        (false, true, true) => "UsersAndData",
        (false, true, false) => "Users",
        (false, false, _) => unreachable!("selection was validated above"),
    };
    let job_id = Uuid::new_v4();
    let active_job = state.inner.track_active_job();
    let (cancel_rx, cancel_guard) = state
        .inner
        .register_job_cancellation(format!("import:{job_id}"));
    import_jobs::create_with_id(&state.db, job_id, scope, source.base_url.as_str()).await?;
    let supervisor_state = state.clone();
    tokio::spawn(async move {
        let _active_job = active_job;
        let _cancel_guard = cancel_guard;
        let _permit = permit;
        let handle = tokio::spawn(run_import_job(
            state, source, request, mappings, job_id, cancel_rx,
        ));
        if let Err(join_err) = handle.await {
            let reason = if join_err.is_panic() {
                "后台导入任务发生异常中止"
            } else {
                "后台导入任务被取消"
            };
            tracing::error!(%job_id, %join_err, "Emby import worker terminated abnormally");
            fail_job_and_broadcast(&supervisor_state, job_id, reason).await;
        }
    });
    Ok((
        StatusCode::ACCEPTED,
        Json(ImportAccepted {
            id: job_id,
            state: "Queued",
        }),
    ))
}

pub(super) async fn cancel_job(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    AxumPath(job_id): AxumPath<Uuid>,
) -> AppResult<(StatusCode, Json<ImportAccepted>)> {
    require_admin(&auth)?;
    if state
        .inner
        .cancel_job(&format!("import:{job_id}"), CancelReason::UserRequested)
    {
        return Ok((
            StatusCode::ACCEPTED,
            Json(ImportAccepted {
                id: job_id,
                state: "Cancelling",
            }),
        ));
    }
    let cancelled = import_jobs::mark_cancelled(&state.db, job_id, "已手动停止导入任务").await?;
    if !cancelled {
        return Err(AppError::NotFound(
            "Running or queued Emby import job not found".into(),
        ));
    }
    state.broadcast_admin_ws(emby_core::state::WsMessage {
        message_type: "EmbyMigrationProgress".into(),
        data: json!({
            "JobId": job_id,
            "State": "Cancelled",
            "Phase": "cancelled",
            "CurrentName": null,
            "CurrentType": null,
            "Message": "已手动停止导入任务",
            "Done": true,
            "Error": null,
        }),
        message_id: Uuid::new_v4().to_string(),
    });
    Ok((
        StatusCode::ACCEPTED,
        Json(ImportAccepted {
            id: job_id,
            state: "Cancelled",
        }),
    ))
}

pub(super) async fn list_jobs(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
) -> AppResult<Json<Vec<ImportJobDetails>>> {
    require_admin(&auth)?;
    let jobs = import_jobs::list(&state.db).await?;
    let job_ids: Vec<_> = jobs.iter().map(|job| job.id).collect();
    let mut libraries_by_job = HashMap::<Uuid, Vec<_>>::new();
    for library in import_jobs::list_libraries(&state.db, &job_ids).await? {
        libraries_by_job
            .entry(library.job_id)
            .or_default()
            .push(library);
    }
    Ok(Json(
        jobs.into_iter()
            .map(|job| ImportJobDetails {
                libraries: libraries_by_job.remove(&job.id).unwrap_or_default(),
                job,
            })
            .collect(),
    ))
}

pub(super) async fn delete_job(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    AxumPath(job_id): AxumPath<Uuid>,
) -> AppResult<StatusCode> {
    require_admin(&auth)?;
    let deleted = emby_db::repo::import_jobs::delete_finished(&state.db, job_id).await?;
    if !deleted {
        return Err(AppError::NotFound(
            "Finished Emby import job not found".into(),
        ));
    }
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn validate_effective_user_targets(
    pool: &emby_db::PgPool,
    source_server_id: &str,
    selected_source_user_ids: &[String],
    user_mapping_by_source: &HashMap<String, Option<Uuid>>,
) -> AppResult<()> {
    let mut unmapped_source_ids = Vec::new();
    for src_id in selected_source_user_ids {
        let explicit = user_mapping_by_source.get(src_id).copied().flatten();
        if explicit.is_none() {
            unmapped_source_ids.push(src_id.clone());
        }
    }
    let auto_resumed = emby_db::repo::users::find_ids_by_source_identities(
        pool,
        source_server_id,
        &unmapped_source_ids,
    )
    .await?;

    let mut seen_targets: HashMap<Uuid, String> = HashMap::new();
    for src_id in selected_source_user_ids {
        let effective = user_mapping_by_source
            .get(src_id)
            .copied()
            .flatten()
            .or_else(|| auto_resumed.get(src_id).copied());
        if let Some(target_id) = effective
            && let Some(prev_src) = seen_targets.insert(target_id, src_id.clone())
            && prev_src != *src_id
        {
            return Err(AppError::ValidationError(format!(
                "Multiple source users ({prev_src} and {src_id}) resolve to the same Linlang target user {target_id}"
            )));
        }
    }
    Ok(())
}

pub(super) fn require_admin(auth: &AuthenticatedUser) -> AppResult<()> {
    if auth.is_admin {
        Ok(())
    } else {
        Err(AppError::Forbidden("Admin access required".into()))
    }
}
