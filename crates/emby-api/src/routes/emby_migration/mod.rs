//! Administrator-driven migration from another Emby server.
//!
//! The preview endpoint exposes selectable libraries and users. The import
//! endpoint creates a persistent background job. Media files are scanned by
//! Linlang's one serialized scanner before source metadata, stream
//! information, chapters, people, and artwork are applied.

use std::{
    collections::{HashMap, HashSet},
    convert::Infallible,
    path::Path,
    sync::{Arc, LazyLock, Weak},
    time::{Duration, Instant},
};

use async_stream::stream;
use axum::{
    Json, Router,
    extract::{Extension, Path as AxumPath, State},
    http::{StatusCode, header},
    routing::{delete, post},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use bytes::Bytes;
use chrono::{DateTime, Utc};
use futures_util::StreamExt;
use reqwest::{Client, Url};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::{Mutex, Semaphore};
use uuid::Uuid;

use emby_core::error::{AppError, AppResult};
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
pub(super) const PERSON_ITEM_BATCH_SIZE: usize = 25;
pub(super) const IMPORT_IMAGE_CONCURRENCY: usize = 4;
pub(super) const MAX_SOURCE_IMAGE_BYTES: usize = 64 * 1024 * 1024;
pub(super) const PREVIEW_IMAGE_SIZE: u32 = 96;
pub(super) const MAX_PREVIEW_IMAGE_BYTES: usize = 512 * 1024;
pub(super) const SOURCE_ITEM_FIELDS: &str = "Path,ParentId,SeriesId,SeriesName,SeasonName,ProviderIds,Overview,Taglines,OriginalTitle,SortName,ForcedSortName,PremiereDate,EndDate,ProductionYear,ProductionLocations,CommunityRating,CriticRating,OfficialRating,Status,AirDays,AirTime,RunTimeTicks,IndexNumber,ParentIndexNumber,People,Genres,Studios,Tags,ExternalUrls,RemoteTrailers,LockedFields,MediaSources,MediaStreams,Chapters,Width,Height,Size,Container,ImageTags,BackdropImageTags";
pub(super) const SOURCE_PERSON_FIELDS: &str =
    "ProviderIds,Overview,ExternalUrls,ImageTags,DateCreated,PremiereDate,ProductionLocations";
pub(super) const SOURCE_COLLECTION_FIELDS: &str =
    "ProviderIds,Overview,LockedFields,ImageTags,BackdropImageTags";
pub(super) const SOURCE_COLLECTION_MEMBER_FIELDS: &str = "Path,ProviderIds";

mod artwork_people;
mod client;
mod engine;
mod mapping;

#[cfg(test)]
mod tests;

use artwork_people::*;
use client::*;
use engine::*;
use mapping::*;

pub fn router() -> Router<ApiState> {
    Router::new()
        .route("/Linlang/Import/Emby/Preview", post(preview))
        .route("/Linlang/Import/Emby", post(import).get(list_jobs))
        .route("/Linlang/Import/Emby/{id}", delete(delete_job))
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
    pub(super) library_ids: Vec<String>,
    #[serde(default)]
    pub(super) user_ids: Vec<String>,
    #[serde(default)]
    pub(super) import_all_libraries: bool,
    #[serde(default)]
    pub(super) import_all_users: bool,
    #[serde(default)]
    pub(super) path_mappings: Vec<PathMapping>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
pub(super) struct PathMapping {
    pub(super) from: String,
    pub(super) to: String,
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
    pub(super) error: Option<String>,
}

impl MigrationProgress {
    pub(super) fn line(&self) -> Bytes {
        let mut encoded = serde_json::to_vec(self).unwrap_or_else(|_| {
            br#"{"Phase":"error","Message":"Cannot encode import progress","Done":true}"#.to_vec()
        });
        encoded.push(b'\n');
        Bytes::from(encoded)
    }

    pub(super) fn fail(&mut self, message: impl Into<String>) {
        let message = message.into();
        self.phase = "error".into();
        self.message = message.clone();
        self.error = Some(message);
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

pub(super) async fn preview(
    State(_state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Json(request): Json<SourceConnectionRequest>,
) -> AppResult<Json<MigrationPreview>> {
    require_admin(&auth)?;
    let source = SourceEmby::new(&request.server_url, &request.api_key)?;
    Ok(Json(source.preview_with_images().await?))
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
    if !request.import_all_libraries
        && !request.import_all_users
        && request.library_ids.is_empty()
        && request.user_ids.is_empty()
    {
        return Err(AppError::ValidationError(
            "Select at least one library or user".into(),
        ));
    }
    let source = SourceEmby::new(&request.server_url, &request.api_key)?;
    let mappings = validate_path_mappings(request.path_mappings.clone())?;
    let permit = state.try_begin_emby_migration()?;
    let scope = match (
        request.import_all_libraries || !request.library_ids.is_empty(),
        request.import_all_users || !request.user_ids.is_empty(),
    ) {
        (true, true) => "LibrariesAndUsers",
        (true, false) => "Libraries",
        (false, true) => "Users",
        (false, false) => unreachable!("selection was validated above"),
    };
    let job = import_jobs::create(&state.db, scope, source.base_url.as_str()).await?;
    let job_id = job.id;
    let supervisor_state = state.clone();
    tokio::spawn(async move {
        let handle = tokio::spawn(run_import_job(
            state, source, request, mappings, permit, job_id,
        ));
        if let Err(join_err) = handle.await {
            let reason = if join_err.is_panic() {
                "后台导入任务发生异常中止"
            } else {
                "后台导入任务被取消"
            };
            tracing::error!(%job_id, %join_err, "Emby import worker terminated abnormally");
            if let Err(update_error) =
                import_jobs::mark_failed(&supervisor_state.db, job_id, reason).await
            {
                tracing::error!(%job_id, %update_error, "Cannot mark panicked Emby import job as failed");
            }
            supervisor_state.broadcast_admin_ws(emby_core::state::WsMessage {
                message_type: "EmbyMigrationProgress".into(),
                data: json!({
                    "JobId": job_id,
                    "State": "Failed",
                    "Done": true,
                    "Error": reason,
                }),
                message_id: Uuid::new_v4().to_string(),
            });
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
            "Completed or failed Emby import job not found".into(),
        ));
    }
    Ok(StatusCode::NO_CONTENT)
}

pub(super) fn require_admin(auth: &AuthenticatedUser) -> AppResult<()> {
    if auth.is_admin {
        Ok(())
    } else {
        Err(AppError::Forbidden("Admin access required".into()))
    }
}
