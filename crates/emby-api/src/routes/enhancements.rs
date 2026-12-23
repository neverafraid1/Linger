//! Linlang Media Enhancements ("媒体增强") API — global concurrency & STRM policy
//! plus centralized per-library feature toggles.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use axum::{
    Json, Router,
    extract::{Extension, State},
    routing::{get, post},
};
use emby_core::{
    error::{AppError, AppResult},
    library_options::effective_library_options,
    state::{ENHANCEMENTS_SETTING_KEY, EnhancementConfig},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::middleware::auth::AuthenticatedUser;
use crate::resource_ids::parse_media_id;
use crate::state::ApiState;

pub fn router() -> Router<ApiState> {
    Router::new()
        .route(
            "/Linlang/Enhancements",
            get(get_enhancements).post(update_enhancements),
        )
        .route(
            "/Linlang/Enhancements/RebuildSearchIndex",
            post(rebuild_search_index),
        )
        .route(
            "/Linlang/Enhancements/CatchUpRefresh",
            post(trigger_catch_up_refresh),
        )
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct LibraryEnhancementEntry {
    pub id: String,
    pub name: String,
    pub collection_type: String,
    pub extract_media_info: bool,
    pub refresh_metadata: bool,
    pub marker_detection: bool,
    pub marker_detection_on_scan: bool,
    pub chapter_image_extraction: bool,
    pub chapter_image_extraction_on_scan: bool,
    pub thumbnail_interval_seconds: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct EnhancementsPayload {
    pub global: EnhancementConfig,
    pub libraries: Vec<LibraryEnhancementEntry>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct UpdateEnhancementsRequest {
    global: Option<EnhancementConfig>,
    libraries: Option<Vec<LibraryEnhancementPatch>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct LibraryEnhancementPatch {
    #[serde(deserialize_with = "deserialize_id_string")]
    id: String,
    extract_media_info: Option<bool>,
    refresh_metadata: Option<bool>,
    marker_detection: Option<bool>,
    marker_detection_on_scan: Option<bool>,
    chapter_image_extraction: Option<bool>,
    chapter_image_extraction_on_scan: Option<bool>,
    thumbnail_interval_seconds: Option<i64>,
}

fn deserialize_id_string<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    match Value::deserialize(deserializer)? {
        Value::String(s) => Ok(s),
        Value::Number(n) => Ok(n.to_string()),
        other => Err(serde::de::Error::custom(format!(
            "expected string or numeric library ID, got {other}"
        ))),
    }
}

fn build_library_entry(lib: &emby_db::models::LibraryRow) -> LibraryEnhancementEntry {
    let opts = effective_library_options(&lib.options, &lib.r#type);
    let get_bool =
        |key: &str, default: bool| opts.get(key).and_then(Value::as_bool).unwrap_or(default);
    let interval = opts
        .get("ThumbnailImagesIntervalSeconds")
        .and_then(Value::as_i64)
        .unwrap_or(10);
    LibraryEnhancementEntry {
        id: lib.id.to_string(),
        name: lib.name.clone(),
        collection_type: lib.r#type.clone(),
        extract_media_info: get_bool("LinlangExtractMediaInfoDuringLibraryScan", false),
        refresh_metadata: get_bool("LinlangRefreshMetadataDuringLibraryScan", true),
        marker_detection: get_bool("EnableMarkerDetection", false),
        marker_detection_on_scan: get_bool("EnableMarkerDetectionDuringLibraryScan", false),
        chapter_image_extraction: get_bool("EnableChapterImageExtraction", false),
        chapter_image_extraction_on_scan: get_bool("ExtractChapterImagesDuringLibraryScan", false),
        thumbnail_interval_seconds: if interval == 10 { 10 } else { -1 },
    }
}

async fn load_enhancements_payload(state: &ApiState) -> AppResult<EnhancementsPayload> {
    let global = state.runtime_config.read().await.enhancements.clone();
    let libs = emby_db::repo::libraries::get_all(&state.db).await?;
    let libraries = libs.iter().map(build_library_entry).collect();
    Ok(EnhancementsPayload { global, libraries })
}

async fn get_enhancements(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
) -> AppResult<Json<EnhancementsPayload>> {
    if !auth.is_admin {
        return Err(AppError::Forbidden("Admin access required".into()));
    }
    Ok(Json(load_enhancements_payload(&state).await?))
}

async fn update_enhancements(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Json(body): Json<UpdateEnhancementsRequest>,
) -> AppResult<Json<EnhancementsPayload>> {
    if !auth.is_admin {
        return Err(AppError::Forbidden("Admin access required".into()));
    }

    // Resolve library IDs up front before opening the transaction so missing
    // target libraries fail cleanly and no cache lookup sits inside a DB tx.
    let mut resolved_patches: Vec<(i64, LibraryEnhancementPatch)> = Vec::new();
    if let Some(patches) = body.libraries {
        for patch in patches {
            let Some(lib_id) = parse_media_id(&patch.id) else {
                return Err(AppError::NotFound(format!(
                    "Library {} not found",
                    patch.id
                )));
            };
            resolved_patches.push((lib_id, patch));
        }
    }

    let global_update = match body.global {
        Some(global) => {
            let sanitized = global.sanitized();
            let serialized = serde_json::to_string(&sanitized).map_err(|e| {
                AppError::InternalError(format!("Failed to serialize enhancements: {e}"))
            })?;
            Some((sanitized, serialized))
        }
        None => None,
    };

    // Persist global enhancement config, catch-up trigger sync, and all patched
    // libraries atomically inside one PostgreSQL transaction. Only update
    // in-memory runtime config, dynamic concurrency gates, and caches after
    // the transaction commits.
    let mut tx = state.db.begin().await?;
    if let Some((ref sanitized, ref serialized)) = global_update {
        emby_db::repo::settings::set_tx(&mut tx, ENHANCEMENTS_SETTING_KEY, serialized).await?;
        emby_db::repo::tasks::sync_catch_up_default_trigger_tx(
            &mut tx,
            sanitized.enable_episode_catch_up,
        )
        .await?;
    }

    let mut libraries_changed = false;
    for (lib_id, patch) in resolved_patches {
        let updated = emby_db::repo::libraries::update_locked_with_tx(&mut tx, lib_id, |row| {
            // Read effective defaults only for dependent-flag checks, and write
            // back ONLY `row.options` + explicitly patched keys so libraries
            // that inherit global defaults (e.g. PreferredMetadataLanguage) do
            // not get unrelated defaults permanently baked into `libraries.options`.
            let effective = effective_library_options(&row.options, &row.r#type);
            let mut opts = if row.options.is_object() {
                row.options.clone()
            } else {
                json!({})
            };
            let Some(obj) = opts.as_object_mut() else {
                return Ok(None);
            };
            if let Some(v) = patch.extract_media_info {
                obj.insert("LinlangExtractMediaInfoDuringLibraryScan".into(), json!(v));
            }
            if let Some(v) = patch.refresh_metadata {
                obj.insert("LinlangRefreshMetadataDuringLibraryScan".into(), json!(v));
            }
            if let Some(v) = patch.marker_detection {
                obj.insert("EnableMarkerDetection".into(), json!(v));
                if !v {
                    obj.insert(
                        "EnableMarkerDetectionDuringLibraryScan".into(),
                        json!(false),
                    );
                }
            }
            if let Some(v) = patch.marker_detection_on_scan {
                let marker_enabled = obj
                    .get("EnableMarkerDetection")
                    .or_else(|| effective.get("EnableMarkerDetection"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                obj.insert(
                    "EnableMarkerDetectionDuringLibraryScan".into(),
                    json!(marker_enabled && v),
                );
            }
            if let Some(v) = patch.chapter_image_extraction {
                obj.insert("EnableChapterImageExtraction".into(), json!(v));
                if !v {
                    obj.insert("ExtractChapterImagesDuringLibraryScan".into(), json!(false));
                }
            }
            if let Some(v) = patch.chapter_image_extraction_on_scan {
                let chapter_enabled = obj
                    .get("EnableChapterImageExtraction")
                    .or_else(|| effective.get("EnableChapterImageExtraction"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                obj.insert(
                    "ExtractChapterImagesDuringLibraryScan".into(),
                    json!(chapter_enabled && v),
                );
            }
            if let Some(interval) = patch.thumbnail_interval_seconds {
                let normalized = if interval == 10 { 10 } else { -1 };
                obj.insert("ThumbnailImagesIntervalSeconds".into(), json!(normalized));
            }
            Ok(Some((None, Some(opts))))
        })
        .await?;
        match updated {
            Some(true) => libraries_changed = true,
            Some(false) => {}
            None => {
                return Err(AppError::NotFound(format!("Library {lib_id} not found")));
            }
        }
    }
    tx.commit().await?;

    let global_changed = if let Some((sanitized, _)) = global_update {
        state.sync_enhancement_gates(&sanitized);
        state.runtime_config.write().await.enhancements = sanitized;
        state.notify_scheduled_tasks();
        true
    } else {
        false
    };

    if libraries_changed {
        state.library_watchers_notify.notify_one();
    }
    if libraries_changed || global_changed {
        state.invalidate_media_read_cache().await;
    }

    Ok(Json(load_enhancements_payload(&state).await?))
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "PascalCase")]
struct BackgroundTriggerResponse {
    started: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
}

struct AtomicFlagResetGuard(Arc<AtomicBool>);

impl Drop for AtomicFlagResetGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Kick off a non-blocking background full rebuild of Chinese search & pinyin
/// sort keys. Protected by a process-wide atomic flag so repeated clicks never
/// stampede PostgreSQL or hit reverse-proxy HTTP timeouts on 100k+ libraries.
async fn rebuild_search_index(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
) -> AppResult<Json<BackgroundTriggerResponse>> {
    if !auth.is_admin {
        return Err(AppError::Forbidden("Admin access required".into()));
    }
    if state
        .search_index_rebuild_running
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return Ok(Json(BackgroundTriggerResponse {
            started: false,
            reason: Some("AlreadyRunning".into()),
        }));
    }

    let flag = Arc::clone(&state.search_index_rebuild_running);
    let inner = state.inner.clone();
    tokio::spawn(async move {
        let _guard = AtomicFlagResetGuard(flag);
        match emby_db::repo::search_index::backfill_search_indexes(&inner.db, true).await {
            Ok(stats) => {
                if stats.entities_updated > 0
                    || stats.people_updated > 0
                    || stats.collections_updated > 0
                {
                    inner.invalidate_media_read_cache().await;
                }
                tracing::info!(
                    entities = stats.entities_updated,
                    people = stats.people_updated,
                    collections = stats.collections_updated,
                    "Completed manual Chinese search and pinyin sort index rebuild"
                );
            }
            Err(error) => {
                tracing::warn!(%error, "Manual Chinese search index rebuild failed");
            }
        }
    });

    Ok(Json(BackgroundTriggerResponse {
        started: true,
        reason: None,
    }))
}

async fn trigger_catch_up_refresh(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
) -> AppResult<Json<BackgroundTriggerResponse>> {
    if !auth.is_admin {
        return Err(AppError::Forbidden("Admin access required".into()));
    }
    match emby_db::repo::tasks::dispatch_by_id(
        &state.inner,
        emby_db::repo::tasks::REFRESH_RECENT_EPISODES_TASK_ID,
    )
    .await?
    {
        emby_db::repo::tasks::StartTaskResult::Started => Ok(Json(BackgroundTriggerResponse {
            started: true,
            reason: None,
        })),
        emby_db::repo::tasks::StartTaskResult::NotIdle => Ok(Json(BackgroundTriggerResponse {
            started: false,
            reason: Some("AlreadyRunning".into()),
        })),
        emby_db::repo::tasks::StartTaskResult::NotFound => Err(AppError::InternalError(
            "Catch-up scheduled task registration missing".into(),
        )),
    }
}
