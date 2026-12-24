//! Direct-link redirects, administrator configuration and resolver diagnostics.

use std::net::SocketAddr;

use axum::{
    Json, Router,
    body::Body,
    extract::{ConnectInfo, Extension, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
pub use emby_app::direct_link::{DIRECT_LINK_SETTING_KEY, DirectLinkConfig};
use emby_app::direct_link::{
    DirectLinkContext, DirectLinkRequestType, DirectLinkResolution, ResolvedDirectLink,
};
use emby_core::error::{AppError, AppResult};
use emby_db::models::MediaItemRow;
use emby_dto::admin::{
    DirectLinkCacheClearResult, DirectLinkConfigView, DirectLinkLogEntry, DirectLinkTestRequest,
    DirectLinkTestResult, UpdateDirectLinkConfigPayload,
};

use crate::middleware::auth::{AuthenticatedUser, header_value};
use crate::resource_ids::parse_media_id;
use crate::routes::access::{require_admin, resolve_client_network};
use crate::state::ApiState;

pub fn router() -> Router<ApiState> {
    Router::new()
        .route(
            "/Linlang/DirectLink/Config",
            get(get_config).post(update_config),
        )
        .route("/Linlang/DirectLink/Test", post(test_resolve))
        .route("/Linlang/DirectLink/Logs", get(get_logs))
        .route("/Linlang/DirectLink/Cache/Clear", post(clear_cache))
}

async fn get_config(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
) -> AppResult<Json<DirectLinkConfigView>> {
    require_admin(&auth)?;
    Ok(Json(state.direct_link.config_view()))
}

async fn update_config(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Json(patch): Json<UpdateDirectLinkConfigPayload>,
) -> AppResult<Json<DirectLinkConfigView>> {
    require_admin(&auth)?;
    let _update_guard = state.direct_link_config_update_lock.lock().await;
    let next = state
        .direct_link
        .config()
        .merge_update(patch)
        .map_err(AppError::ValidationError)?;
    if next.library_ids.iter().any(|&id| id <= 0) {
        return Err(AppError::ValidationError("Invalid library ID".into()));
    }
    let serialized = serde_json::to_string(&next).map_err(|error| {
        AppError::InternalError(format!("Failed to serialize direct-link config: {error}"))
    })?;
    emby_db::repo::settings::set(&state.db, DIRECT_LINK_SETTING_KEY, &serialized).await?;
    state.direct_link.apply_config(next);
    Ok(Json(state.direct_link.config_view()))
}

fn parse_request_type(value: Option<&str>) -> AppResult<DirectLinkRequestType> {
    match value.unwrap_or_default() {
        "" | "stream" => Ok(DirectLinkRequestType::Stream),
        "download" => Ok(DirectLinkRequestType::Download),
        "test" => Ok(DirectLinkRequestType::Test),
        _ => Err(AppError::ValidationError("Invalid RequestType".into())),
    }
}

async fn test_source(
    state: &ApiState,
    req: &DirectLinkTestRequest,
) -> AppResult<(String, Option<MediaItemRow>)> {
    let Some(item_id) = req.item_id.as_deref() else {
        let path = req
            .path
            .as_deref()
            .map(str::trim)
            .filter(|path| !path.is_empty())
            .ok_or_else(|| AppError::ValidationError("ItemId or Path is required".into()))?;
        return Ok((path.to_owned(), None));
    };

    let id = parse_media_id(item_id)
        .ok_or_else(|| AppError::ValidationError("Invalid ItemId".into()))?;
    let row = emby_db::repo::items::get_by_id(&state.db, id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("Item {id} not found")))?;
    let path = row
        .play_path()
        .filter(|path| !path.trim().is_empty())
        .ok_or_else(|| AppError::ValidationError("Item has no playback path".into()))?;
    Ok((path.to_owned(), Some(row)))
}

async fn test_resolve(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    headers: HeaderMap,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    Json(req): Json<DirectLinkTestRequest>,
) -> AppResult<Json<DirectLinkTestResult>> {
    require_admin(&auth)?;
    let request_type = parse_request_type(req.request_type.as_deref())?;
    let (path, item) = test_source(&state, &req).await?;
    let request = DirectLinkRequest {
        request_type,
        headers: &headers,
        connect_info,
        play_session_id: None,
    };
    let ctx = build_context(&state, &auth, item.as_ref(), &path, request).await?;
    Ok(Json(state.direct_link.test_resolve(ctx).await))
}

pub(crate) struct DirectLinkRequest<'a> {
    pub request_type: DirectLinkRequestType,
    pub headers: &'a HeaderMap,
    pub connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    pub play_session_id: Option<&'a str>,
}

async fn build_context(
    state: &ApiState,
    auth: &AuthenticatedUser,
    item: Option<&MediaItemRow>,
    path: &str,
    request: DirectLinkRequest<'_>,
) -> AppResult<DirectLinkContext> {
    let peer_ip = request
        .connect_info
        .map(|Extension(ConnectInfo(addr))| addr.ip());
    let (client_ip, is_lan) = resolve_client_network(state, request.headers, peer_ip).await;
    let username = if auth.user_id.is_nil() {
        // Server-wide admin API keys have no associated user row.
        "API Key".to_owned()
    } else {
        emby_db::repo::users::get_name_by_id(&state.db, auth.user_id)
            .await?
            .ok_or_else(|| AppError::Unauthorized("User no longer exists".into()))?
    };
    Ok(DirectLinkContext {
        request_type: request.request_type,
        item_id: item.map(|row| row.id),
        item_name: item.map(|row| row.name.clone()),
        library_id: item.map(|row| row.library_id),
        user_id: auth.user_id,
        username,
        path: path.to_owned(),
        raw_path: item.and_then(|row| row.path.clone()),
        size: item.and_then(|row| row.size),
        container: item.and_then(|row| row.container.clone()),
        etag: item.and_then(|row| row.etag.clone()),
        client_ip,
        is_lan,
        user_agent: header_value(request.headers, &["User-Agent"]),
        device_id: auth.device_id.clone(),
        play_session_id: request.play_session_id.map(str::to_owned),
        range: header_value(request.headers, &["Range"]),
    })
}

/// Call only after authorizing access to the selected media source and operation.
pub(crate) async fn try_direct_link_redirect(
    state: &ApiState,
    auth: &AuthenticatedUser,
    item: &MediaItemRow,
    path: &str,
    request: DirectLinkRequest<'_>,
) -> Option<Response> {
    let DirectLinkConfig {
        enabled,
        enable_for_download,
        allow_fallback,
        ..
    } = state.direct_link.config();
    let download = request.request_type == DirectLinkRequestType::Download;
    if !enabled || (download && !enable_for_download) {
        return None;
    }
    let ctx = match build_context(state, auth, Some(item), path, request).await {
        Ok(ctx) => ctx,
        Err(error) => return Some(error.into_response()),
    };
    resolution_response(state.direct_link.resolve(ctx).await, allow_fallback)
}

fn resolution_response(resolution: DirectLinkResolution, allow_fallback: bool) -> Option<Response> {
    let (status, message) = match resolution {
        DirectLinkResolution::Redirect(resolved) => {
            let response = redirect_response(resolved);
            if response.is_some() || allow_fallback {
                return response;
            }
            (502, "Invalid direct-link response headers".into())
        }
        DirectLinkResolution::Rejected { status, message } => (status, message),
        DirectLinkResolution::Disabled
        | DirectLinkResolution::Skipped
        | DirectLinkResolution::Fallback => return None,
    };
    Some(
        (
            StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY),
            [(header::CONTENT_TYPE, "text/plain")],
            message,
        )
            .into_response(),
    )
}

fn redirect_response(resolved: ResolvedDirectLink) -> Option<Response> {
    let mut location = HeaderValue::from_str(&resolved.url).ok()?;
    location.set_sensitive(true);
    let mut response = Response::builder()
        .status(StatusCode::FOUND)
        .header(header::LOCATION, location)
        .header(header::CACHE_CONTROL, "private, no-store")
        .header(header::REFERRER_POLICY, "no-referrer")
        .body(Body::empty())
        .ok()?;
    for (name, value) in resolved.headers {
        let name = header::HeaderName::from_bytes(name.as_bytes()).ok()?;
        let mut value = HeaderValue::from_str(&value).ok()?;
        value.set_sensitive(true);
        if response
            .headers_mut()
            .try_insert(name, value)
            .ok()?
            .is_some()
        {
            return None;
        }
    }
    Some(response)
}

async fn get_logs(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
) -> AppResult<Json<Vec<DirectLinkLogEntry>>> {
    require_admin(&auth)?;
    Ok(Json(state.direct_link.logs()))
}

async fn clear_cache(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
) -> AppResult<Json<DirectLinkCacheClearResult>> {
    require_admin(&auth)?;
    Ok(Json(DirectLinkCacheClearResult {
        cleared_entries: state.direct_link.clear_cache(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::middleware::path_normalizer::canonicalize_emby_path;
    use axum::{
        body::to_bytes,
        http::{Method, Request},
    };
    use emby_core::{config::AppConfig, state::AppState};
    use emby_media::transcode::TranscodeManager;
    use serde_json::{Value, json};
    use std::{collections::HashMap, net::IpAddr, sync::Arc};
    use tower::ServiceExt;
    use uuid::Uuid;

    #[test]
    fn invalid_redirect_headers_respect_fallback_policy() -> Result<(), Box<dyn std::error::Error>>
    {
        for (url, name, value) in [
            ("https://cdn.example/file\r\n", "X-Test", "ok"),
            ("https://cdn.example/file", "bad name", "ok"),
            ("https://cdn.example/file", "X-Test", "bad\nvalue"),
            ("https://cdn.example/file", "Location", "override"),
        ] {
            let resolution = DirectLinkResolution::Redirect(ResolvedDirectLink {
                url: url.into(),
                headers: vec![(name.into(), value.into())],
            });
            assert!(resolution_response(resolution.clone(), true).is_none());
            let blocked = resolution_response(resolution, false).ok_or("expected rejection")?;
            assert_eq!(blocked.status(), StatusCode::BAD_GATEWAY);
            assert_eq!(blocked.headers()[header::CONTENT_TYPE], "text/plain");
            assert!(!blocked.headers().contains_key(header::LOCATION));
        }
        Ok(())
    }

    async fn test_router(is_admin: bool) -> AppResult<(Router, ApiState)> {
        let config = AppConfig {
            database_url: "postgres://localhost/unused".into(),
            database_max_connections: 1,
            redis_url: None,
            redis_key_prefix: "test".into(),
            server_host: "127.0.0.1".into(),
            server_port: 0,
            ffmpeg_path: "ffmpeg".into(),
            ffprobe_path: "ffprobe".into(),
            transcode_dir: std::env::temp_dir(),
            cache_dir: std::env::temp_dir(),
            config_dir: std::env::temp_dir(),
            data_dir: std::env::temp_dir(),
            server_id: "direct-link-test".into(),
            web_dir: None,
        };
        // A closed pool makes unexpected database access fail immediately.
        let pool = emby_db::PgPool::connect_lazy(&config.database_url)?;
        pool.close().await;
        let transcode =
            TranscodeManager::new(config.ffmpeg_path.clone(), config.transcode_dir.clone());
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let (app, _, _) = AppState::new(pool, config, tx, None);
        let state = ApiState::new(app, Arc::new(transcode));
        let auth = AuthenticatedUser {
            user_id: Uuid::new_v4(),
            is_admin,
            is_api_key: false,
            device_id: "test".into(),
            client_name: None,
            token: String::new(),
            session_id: String::new(),
        };
        let routes = router().with_state(state.clone()).layer(Extension(auth));
        Ok((routes, state))
    }

    #[tokio::test]
    async fn routes_are_indexed_and_admin_only() -> Result<(), Box<dyn std::error::Error>> {
        let (routes, _) = test_router(false).await?;
        for (method, path) in [
            (Method::GET, "/Linlang/DirectLink/Config"),
            (Method::POST, "/Linlang/DirectLink/Config"),
            (Method::POST, "/Linlang/DirectLink/Test"),
            (Method::GET, "/Linlang/DirectLink/Logs"),
            (Method::POST, "/Linlang/DirectLink/Cache/Clear"),
        ] {
            let lower = format!("{}/", path.to_ascii_lowercase());
            assert_eq!(canonicalize_emby_path(&lower), path);
            let request = Request::builder()
                .method(method)
                .uri(path)
                .header("content-type", "application/json")
                .body(Body::from("{}"))?;
            let response = routes.clone().oneshot(request).await?;
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
        }
        Ok(())
    }

    #[tokio::test]
    async fn invalid_input_fails_before_db_access() -> Result<(), Box<dyn std::error::Error>> {
        let (routes, _) = test_router(true).await?;
        for (endpoint, payload) in [
            ("Config", json!({"LibraryIds": ["bad"]})),
            ("Config", json!({"LibraryIds": [0]})),
            (
                "Config",
                json!({"Enabled": true, "ResolverUrl": "file:///bad"}),
            ),
            ("Test", json!({})),
            ("Test", json!({"Path": "   "})),
            ("Test", json!({"ItemId": "bad", "Path": "/media/video.mkv"})),
            ("Test", json!({"RequestType": "other", "ItemId": 42})),
        ] {
            let request = Request::post(format!("/Linlang/DirectLink/{endpoint}"))
                .header("content-type", "application/json")
                .body(Body::from(payload.to_string()))?;
            let response = routes.clone().oneshot(request).await?;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        }
        Ok(())
    }

    #[tokio::test]
    async fn failed_save_keeps_the_redacted_live_view() -> Result<(), Box<dyn std::error::Error>> {
        let (routes, state) = test_router(true).await?;
        state.direct_link.apply_config(DirectLinkConfig {
            resolver_url: "https://resolver.example/resolve?opaque=query-secret".into(),
            auth_token: "token-secret".into(),
            custom_headers: HashMap::from([("X-Extra".into(), "header-secret".into())]),
            ..Default::default()
        });
        let request = Request::post("/Linlang/DirectLink/Config")
            .header("content-type", "application/json")
            .body(Body::from(r#"{"ResolverUrl":"https://other.example/"}"#))?;
        let response = routes.clone().oneshot(request).await?;
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);

        let request = Request::get("/Linlang/DirectLink/Config").body(Body::empty())?;
        let response = routes.oneshot(request).await?;
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), 4096).await?;
        let view: Value = serde_json::from_slice(&body)?;
        assert_eq!(view["ResolverUrl"], "https://resolver.example/resolve");
        assert_eq!(view["HasAuthToken"], true);
        assert_eq!(view["HasCustomHeaders"], true);
        assert!(!view.to_string().contains("secret"));
        Ok(())
    }

    #[tokio::test]
    async fn ad_hoc_path_and_network_fallback() -> Result<(), Box<dyn std::error::Error>> {
        let (_, state) = test_router(true).await?;
        let req = DirectLinkTestRequest {
            path: Some("  /media/video.mkv  ".into()),
            ..Default::default()
        };
        let (path, item) = test_source(&state, &req).await?;
        assert_eq!(path, "/media/video.mkv");
        assert!(item.is_none());
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", "203.0.113.9".parse()?);
        let peer = Some("::ffff:192.168.1.50".parse()?);
        assert_eq!(
            resolve_client_network(&state, &headers, peer).await,
            (Some(IpAddr::from([192, 168, 1, 50])), true)
        );
        Ok(())
    }

    #[test]
    fn test_request_types_default_to_stream() -> AppResult<()> {
        for value in [None, Some(""), Some("stream")] {
            assert_eq!(parse_request_type(value)?, DirectLinkRequestType::Stream);
        }
        assert_eq!(
            parse_request_type(Some("download"))?,
            DirectLinkRequestType::Download
        );
        assert_eq!(
            parse_request_type(Some("test"))?,
            DirectLinkRequestType::Test
        );
        Ok(())
    }
}
