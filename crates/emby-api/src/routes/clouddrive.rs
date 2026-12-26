//! CloudDrive2 Emby-compatible `/CloudDrive/*` routes and Linlang admin
//! configuration/diagnostic endpoints.

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Extension, RawQuery, State},
    routing::{get, post},
};
use emby_clouddrive::{
    CLOUDDRIVE_SETTING_KEY, ChangeMonitorStatusDto, CloudAccountsDto, CloudDriveConfig,
    CloudDriveInfoDto, CloudDriveService, DirectPlaybackResultDto, NotifyFolderResultDto,
    PathMappingsDto, PrefetchStatusDto, ResolveResultDto,
};
use emby_core::{
    error::{AppError, AppResult},
    linlang_version,
};
use emby_dto::admin::{CloudDriveConfigView, CloudDriveTestResult, UpdateCloudDriveConfigPayload};
use serde_json::Value;

use crate::middleware::auth::AuthenticatedUser;
use crate::routes::access::require_admin;
use crate::state::ApiState;

const EMBY_SERVER_KIND: &str = "Emby";

pub fn router() -> Router<ApiState> {
    Router::new()
        // 8 official Emby-compatible CloudDrive2 plugin endpoints ([Authenticated])
        .route("/CloudDrive/Info", get(get_info))
        .route("/CloudDrive/PathMappings", get(get_path_mappings))
        .route("/CloudDrive/Clouds", get(get_clouds))
        .route("/CloudDrive/Resolve", get(resolve_path))
        .route("/CloudDrive/Status", get(get_status))
        .route("/CloudDrive/PrefetchStatus", get(get_prefetch_status))
        .route(
            "/CloudDrive/NotifyFolderChanged",
            post(notify_folder_changed),
        )
        .route("/CloudDrive/PlaybackDirect", post(playback_direct))
        // Linlang administrator configuration & connection test endpoints
        .route(
            "/Linlang/CloudDrive/Config",
            get(get_config).post(update_config),
        )
        .route("/Linlang/CloudDrive/Test", post(test_connection))
}

fn config_view(cfg: &CloudDriveConfig) -> CloudDriveConfigView {
    CloudDriveConfigView {
        cloud_drive_url: cfg.cloud_drive_url.clone(),
        has_api_token: !cfg.api_token.is_empty(),
        username: cfg.username.clone(),
        has_password: !cfg.password.is_empty(),
        enable_library_refresh: cfg.enable_library_refresh,
        enable_playback_prefetch: cfg.enable_playback_prefetch,
        prefetch_head_megabytes: cfg.prefetch_head_megabytes,
        path_prefix_overrides: cfg.path_prefix_overrides.clone(),
    }
}

/// Case-insensitive Emby query parameter extractor supporting form `+` decoding,
/// duplicate keys (`?Path=/a&path=/a`), and ServiceStack-style comma-doubled paths.
pub(crate) fn extract_query_param(raw_query: Option<&str>, key: &str) -> Option<String> {
    let joined = crate::query::parse_emby_string_query_parameter(raw_query, key)?;
    let normalized = dedup_comma_doubled(&joined);
    (!normalized.is_empty()).then(|| normalized.to_string())
}

fn dedup_comma_doubled(value: &str) -> &str {
    let trimmed = value.trim();
    if trimmed.len() >= 3 && trimmed.len() % 2 == 1 {
        let mid = trimmed.len() / 2;
        if trimmed.as_bytes()[mid] == b',' && trimmed[..mid] == trimmed[mid + 1..] {
            return &trimmed[..mid];
        }
    }
    trimmed
}

pub(crate) fn parse_bool_flag(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Some(true),
        "false" | "0" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// Merge an incoming admin config patch over the current config, preserving
/// stored secrets when omitted (unless the target service origin changed) and
/// validating non-empty URLs.
pub(crate) fn merge_config_update(
    current: &CloudDriveConfig,
    patch: UpdateCloudDriveConfigPayload,
) -> Result<CloudDriveConfig, String> {
    let mut next = current.clone();
    let mut origin_changed = false;
    if let Some(url) = patch.cloud_drive_url {
        next.cloud_drive_url = url;
        if current.is_configured() && next.url_origin() != current.url_origin() {
            origin_changed = true;
        }
    }
    if patch.clear_api_token == Some(true) {
        next.api_token.clear();
    } else if let Some(token) = patch.api_token {
        next.api_token = token;
    } else if origin_changed {
        next.api_token.clear();
    }
    if let Some(username) = patch.username {
        next.username = username;
    }
    if patch.clear_password == Some(true) {
        next.password.clear();
    } else if let Some(password) = patch.password {
        next.password = password;
    } else if origin_changed {
        next.password.clear();
    }
    if let Some(enable_refresh) = patch.enable_library_refresh {
        next.enable_library_refresh = enable_refresh;
    }
    if let Some(enable_prefetch) = patch.enable_playback_prefetch {
        next.enable_playback_prefetch = enable_prefetch;
    }
    if let Some(head_mb) = patch.prefetch_head_megabytes {
        next.prefetch_head_megabytes = head_mb;
    }
    if let Some(overrides) = patch.path_prefix_overrides {
        next.path_prefix_overrides = overrides;
    }

    let next = next.sanitized();
    if next.is_configured() {
        let _ = next.normalized_url()?;
    }
    Ok(next)
}

fn parse_optional_json(body: &Bytes) -> Option<Value> {
    if body.is_empty() {
        return None;
    }
    serde_json::from_slice::<Value>(body).ok()
}

fn json_string_ci(value: &Value, key: &str) -> Option<String> {
    value.as_object()?.iter().find_map(|(k, v)| {
        k.eq_ignore_ascii_case(key)
            .then(|| v.as_str().map(str::to_string))
            .flatten()
    })
}

fn json_bool_ci(value: &Value, key: &str) -> Option<bool> {
    value.as_object()?.iter().find_map(|(k, v)| {
        if !k.eq_ignore_ascii_case(key) {
            return None;
        }
        v.as_bool().or_else(|| v.as_str().and_then(parse_bool_flag))
    })
}

async fn get_info(
    State(state): State<ApiState>,
    Extension(_auth): Extension<AuthenticatedUser>,
) -> Json<CloudDriveInfoDto> {
    Json(
        state
            .clouddrive
            .get_info(linlang_version(), EMBY_SERVER_KIND)
            .await,
    )
}

async fn get_path_mappings(
    State(state): State<ApiState>,
    Extension(_auth): Extension<AuthenticatedUser>,
) -> Json<PathMappingsDto> {
    Json(state.clouddrive.get_path_mappings().await)
}

async fn get_clouds(
    State(state): State<ApiState>,
    Extension(_auth): Extension<AuthenticatedUser>,
) -> Json<CloudAccountsDto> {
    Json(state.clouddrive.get_cloud_accounts().await)
}

async fn resolve_path(
    State(state): State<ApiState>,
    Extension(_auth): Extension<AuthenticatedUser>,
    RawQuery(raw_query): RawQuery,
) -> Json<ResolveResultDto> {
    let path = extract_query_param(raw_query.as_deref(), "path").unwrap_or_default();
    Json(state.clouddrive.resolve_path(&path).await)
}

fn redact_monitor_status(
    mut status: ChangeMonitorStatusDto,
    is_admin: bool,
) -> ChangeMonitorStatusDto {
    if !is_admin {
        status.recent.clear();
        status.last_error = None;
    }
    status
}

fn redact_prefetch_status(mut status: PrefetchStatusDto, is_admin: bool) -> PrefetchStatusDto {
    if !is_admin {
        status.recent.clear();
        status.last_error = None;
    }
    status
}

async fn get_status(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
) -> Json<ChangeMonitorStatusDto> {
    Json(redact_monitor_status(
        state.clouddrive.monitor_status(),
        auth.is_admin,
    ))
}

async fn get_prefetch_status(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
) -> Json<PrefetchStatusDto> {
    Json(redact_prefetch_status(
        state.clouddrive.prefetch_status(),
        auth.is_admin,
    ))
}

async fn notify_folder_changed(
    State(state): State<ApiState>,
    Extension(_auth): Extension<AuthenticatedUser>,
    RawQuery(raw_query): RawQuery,
    body: Bytes,
) -> Json<NotifyFolderResultDto> {
    let json_body = parse_optional_json(&body);
    let path = extract_query_param(raw_query.as_deref(), "path")
        .or_else(|| json_body.as_ref().and_then(|v| json_string_ci(v, "path")))
        .unwrap_or_default();
    Json(state.clouddrive.notify_folder_changed(&path).await)
}

async fn playback_direct(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    RawQuery(raw_query): RawQuery,
    body: Bytes,
) -> Json<DirectPlaybackResultDto> {
    let json_body = parse_optional_json(&body);
    let path = extract_query_param(raw_query.as_deref(), "path")
        .or_else(|| json_body.as_ref().and_then(|v| json_string_ci(v, "path")))
        .unwrap_or_default();
    let direct = extract_query_param(raw_query.as_deref(), "direct")
        .as_deref()
        .and_then(parse_bool_flag)
        .or_else(|| json_body.as_ref().and_then(|v| json_bool_ci(v, "direct")))
        .unwrap_or(true);
    Json(
        state
            .clouddrive
            .mark_direct(&auth.session_id, &path, direct)
            .await,
    )
}

async fn get_config(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
) -> AppResult<Json<CloudDriveConfigView>> {
    require_admin(&auth)?;
    let cfg = state.clouddrive.config();
    Ok(Json(config_view(&cfg)))
}

async fn update_config(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Json(patch): Json<UpdateCloudDriveConfigPayload>,
) -> AppResult<Json<CloudDriveConfigView>> {
    require_admin(&auth)?;
    let _update_guard = state.clouddrive.config_update_lock().lock().await;
    let current = state.clouddrive.config();
    let next = merge_config_update(&current, patch).map_err(AppError::ValidationError)?;
    let serialized = serde_json::to_string(&next).map_err(|error| {
        AppError::InternalError(format!("Failed to serialize CloudDrive config: {error}"))
    })?;
    emby_db::repo::settings::set(&state.db, CLOUDDRIVE_SETTING_KEY, &serialized).await?;
    state.clouddrive.reconfigure(next.clone());
    Ok(Json(config_view(&next)))
}

fn test_config_draft(current: CloudDriveConfig, body: &[u8]) -> AppResult<CloudDriveConfig> {
    if body.is_empty() {
        return Ok(current);
    }
    let patch: UpdateCloudDriveConfigPayload = serde_json::from_slice(body).map_err(|error| {
        // This endpoint exposes Serde's expected struct name in the JSON validation error.
        let detail = error.to_string();
        let location = format!(" at line {} column {}", error.line(), error.column());
        let expected = format!("expected struct UpdateCloudDriveConfigPayload{location}");
        let message = match detail.strip_suffix(&expected) {
            Some(prefix) => {
                format!("{prefix}expected struct UpdateCloudDriveConfigRequest{location}")
            }
            None => detail,
        };
        AppError::ValidationError(format!("Invalid request body: {message}"))
    })?;
    merge_config_update(&current, patch).map_err(AppError::ValidationError)
}

async fn test_connection(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    body: Bytes,
) -> AppResult<Json<CloudDriveTestResult>> {
    require_admin(&auth)?;
    let draft = test_config_draft(state.clouddrive.config(), &body)?;
    Ok(Json(CloudDriveService::test_connection(draft).await))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::middleware::path_normalizer::canonicalize_emby_path;

    #[test]
    fn connection_test_distinguishes_empty_body_patch_and_invalid_json() -> AppResult<()> {
        let current = CloudDriveConfig {
            prefetch_head_megabytes: 0,
            ..Default::default()
        };
        assert_eq!(test_config_draft(current.clone(), b"")?, current);
        let draft = test_config_draft(current.clone(), br#"{"PrefetchHeadMegabytes":12}"#)?;
        assert_eq!(draft.prefetch_head_megabytes, 12);
        assert!(matches!(
            test_config_draft(current, b"null"),
            Err(AppError::ValidationError(message))
                if message.contains("expected struct UpdateCloudDriveConfigRequest")
        ));
        Ok(())
    }

    #[test]
    fn extract_query_param_handles_case_duplicates_and_comma_doubling() {
        assert_eq!(
            extract_query_param(Some("Path=%2Fmedia%2Fa.mkv&path=%2Fmedia%2Fa.mkv"), "path"),
            Some("/media/a.mkv".into())
        );
        assert_eq!(
            extract_query_param(Some("path=%2Fmedia%2Fa.mkv,%2Fmedia%2Fa.mkv"), "path"),
            Some("/media/a.mkv".into())
        );
        assert_eq!(
            extract_query_param(Some("Path=%2Fmedia%2FMovie%2C%202024.mkv"), "path"),
            Some("/media/Movie, 2024.mkv".into())
        );
        // Form query encoding: `+` decodes to space while `%2B` preserves literal `+`.
        assert_eq!(
            extract_query_param(Some("path=%2Fmedia%2FThe+Matrix+10%2B.mkv"), "path"),
            Some("/media/The Matrix 10+.mkv".into())
        );
        assert_eq!(
            extract_query_param(Some("direct=false"), "direct"),
            Some("false".into())
        );
        assert_eq!(parse_bool_flag("false"), Some(false));
        assert_eq!(parse_bool_flag("1"), Some(true));
    }

    #[test]
    fn merge_config_update_clears_old_secrets_when_service_origin_changes() {
        let current = CloudDriveConfig {
            cloud_drive_url: "http://127.0.0.1:19798".into(),
            api_token: "old-host-token".into(),
            username: "alice".into(),
            password: "old-host-password".into(),
            ..Default::default()
        };

        let switched = merge_config_update(
            &current,
            UpdateCloudDriveConfigPayload {
                cloud_drive_url: Some("http://192.168.1.99:19798".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(
            switched.api_token.is_empty(),
            "old token must not leak to a different CD2 host"
        );
        assert!(
            switched.password.is_empty(),
            "old password must not leak to a different CD2 host"
        );

        let switched_with_new = merge_config_update(
            &current,
            UpdateCloudDriveConfigPayload {
                cloud_drive_url: Some("http://192.168.1.99:19798".into()),
                api_token: Some("new-host-token".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(switched_with_new.api_token, "new-host-token");
        assert!(switched_with_new.password.is_empty());

        // URL with embedded credentials or query string must be rejected.
        assert!(
            merge_config_update(
                &current,
                UpdateCloudDriveConfigPayload {
                    cloud_drive_url: Some("http://user:pass@127.0.0.1:19798".into()),
                    ..Default::default()
                },
            )
            .is_err()
        );
    }

    #[test]
    fn merge_config_update_preserves_secrets_when_omitted_and_clears_when_requested() {
        let current = CloudDriveConfig {
            cloud_drive_url: "http://127.0.0.1:19798".into(),
            api_token: "saved-token".into(),
            username: "alice".into(),
            password: "saved-password".into(),
            enable_library_refresh: true,
            enable_playback_prefetch: true,
            prefetch_head_megabytes: 16,
            path_prefix_overrides: "/CloudNAS=>/media".into(),
        };

        // Omitting secrets preserves them
        let merged = merge_config_update(
            &current,
            UpdateCloudDriveConfigPayload {
                prefetch_head_megabytes: Some(32),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(merged.api_token, "saved-token");
        assert_eq!(merged.password, "saved-password");
        assert_eq!(merged.prefetch_head_megabytes, 32);

        // Explicit clear removes them
        let cleared = merge_config_update(
            &current,
            UpdateCloudDriveConfigPayload {
                clear_api_token: Some(true),
                password: Some(String::new()),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(cleared.api_token.is_empty());
        assert!(cleared.password.is_empty());

        // Invalid URL scheme rejected
        let bad = merge_config_update(
            &current,
            UpdateCloudDriveConfigPayload {
                cloud_drive_url: Some("ftp://127.0.0.1:19798".into()),
                ..Default::default()
            },
        );
        assert!(bad.is_err());
    }

    #[test]
    fn path_normalizer_canonicalizes_clouddrive_routes() {
        assert_eq!(
            canonicalize_emby_path("/clouddrive/info"),
            "/CloudDrive/Info"
        );
        assert_eq!(
            canonicalize_emby_path("/emby/clouddrive/resolve/"),
            "/emby/CloudDrive/Resolve"
        );
        assert_eq!(
            canonicalize_emby_path("/mediabrowser/CloudDrive/NotifyFolderChanged"),
            "/emby/CloudDrive/NotifyFolderChanged"
        );
    }

    #[test]
    fn non_admin_status_responses_redact_global_file_paths_and_errors() {
        let monitor = ChangeMonitorStatusDto {
            enabled: true,
            running: true,
            connected: false,
            changes_received: 5,
            paths_reported: 3,
            last_change_utc: Some("2026-01-01T00:00:00Z".into()),
            last_error: Some("gRPC Unavailable: internal host 10.0.0.5:19798".into()),
            recent: vec!["12:00:00  Create /115/PrivateVault/Secret.mkv".into()],
        };
        let redacted_monitor = redact_monitor_status(monitor.clone(), false);
        assert!(redacted_monitor.recent.is_empty());
        assert!(redacted_monitor.last_error.is_none());
        assert_eq!(redacted_monitor.changes_received, 5);
        assert_eq!(redact_monitor_status(monitor.clone(), true), monitor);

        let prefetch = PrefetchStatusDto {
            enabled: true,
            running: true,
            head_megabytes: 16,
            starts: 2,
            next_file_hints: 1,
            readers_closed: 1,
            direct_skips: 0,
            direct_paths: 1,
            last_error: Some("Prefetch failed on /115/PrivateVault/Secret.mkv".into()),
            recent: vec!["12:00:01  direct /media/PrivateVault/Secret.mkv".into()],
        };
        let redacted_prefetch = redact_prefetch_status(prefetch.clone(), false);
        assert!(redacted_prefetch.recent.is_empty());
        assert!(redacted_prefetch.last_error.is_none());
        assert_eq!(redacted_prefetch.starts, 2);
        assert_eq!(redact_prefetch_status(prefetch.clone(), true), prefetch);
    }
}
