//! Direct-link redirects, administrator configuration and resolver diagnostics.

use std::net::{IpAddr, SocketAddr};

use axum::{
    Json, Router,
    body::Body,
    extract::{ConnectInfo, Extension, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use emby_app::direct_link::{
    CONFIG_UNAVAILABLE, DirectLinkContext, DirectLinkLoadFailure, DirectLinkRequestType,
    DirectLinkResolution, ResolvedDirectLink,
};
pub use emby_app::direct_link::{DIRECT_LINK_SETTING_KEY, DirectLinkConfig};
use emby_core::error::{AppError, AppResult};
use emby_db::models::MediaItemRow;
use emby_db::repo::{settings, users::get_name_by_id};
use emby_dto::admin::{
    DirectLinkCacheClearResult, DirectLinkConfigView, DirectLinkLogEntry, DirectLinkNetworkPolicy,
    DirectLinkTestRequest, DirectLinkTestResult, UpdateDirectLinkConfigPayload,
};

use crate::middleware::auth::{AuthenticatedUser, header_value};
use crate::resource_ids::parse_media_id;
use crate::routes::access::{
    require_admin, resolve_client_ip, resolve_client_network, resolve_client_network_checked,
};
use crate::state::ApiState;

const NETWORK_UNAVAILABLE: &str = "Unable to verify client network for direct-link policy";
const CONTEXT_UNAVAILABLE: &str = "Unable to resolve direct-link context";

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

// Retry under the same lock as updates. A delayed read must never replace a newer save.
async fn reload_if_failed_locked(
    state: &ApiState,
    read: impl Future<Output = AppResult<Option<String>>>,
) -> Result<(), DirectLinkLoadFailure> {
    if state.direct_link.load_failure().is_none() {
        return Ok(());
    }
    match read.await {
        Ok(raw) => state
            .direct_link
            .apply_persisted(raw.as_deref())
            .map_err(|_| DirectLinkLoadFailure::MalformedJson),
        Err(_) => {
            let failure = DirectLinkLoadFailure::DatabaseUnavailable;
            state.direct_link.mark_load_failed(failure);
            Err(failure)
        }
    }
}

async fn ensure_config_loaded(
    state: &ApiState,
    read: impl Future<Output = AppResult<Option<String>>>,
) -> AppResult<()> {
    if state.direct_link.load_failure().is_some() {
        let _guard = state.direct_link_config_update_lock.lock().await;
        reload_if_failed_locked(state, read)
            .await
            .map_err(config_unavailable)?;
    }
    Ok(())
}

fn config_unavailable(failure: DirectLinkLoadFailure) -> AppError {
    tracing::error!(?failure, "{CONFIG_UNAVAILABLE}");
    AppError::ServiceUnavailable(CONFIG_UNAVAILABLE.into())
}

async fn get_config(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
) -> AppResult<Json<DirectLinkConfigView>> {
    require_admin(&auth)?;
    ensure_config_loaded(&state, settings::get(&state.db, DIRECT_LINK_SETTING_KEY)).await?;
    Ok(Json(state.direct_link.config_view()))
}

async fn update_config(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Json(patch): Json<UpdateDirectLinkConfigPayload>,
) -> AppResult<Json<DirectLinkConfigView>> {
    require_admin(&auth)?;
    let _update_guard = state.direct_link_config_update_lock.lock().await;
    let loaded =
        reload_if_failed_locked(&state, settings::get(&state.db, DIRECT_LINK_SETTING_KEY)).await;
    let next = merge_config_update(&state, loaded, patch)?;
    let serialized = serde_json::to_string(&next).map_err(|error| {
        AppError::InternalError(format!("Failed to serialize direct-link config: {error}"))
    })?;
    settings::set(&state.db, DIRECT_LINK_SETTING_KEY, &serialized).await?;
    state.direct_link.apply_config(next);
    Ok(Json(state.direct_link.config_view()))
}

fn merge_config_update(
    state: &ApiState,
    loaded: Result<(), DirectLinkLoadFailure>,
    patch: UpdateDirectLinkConfigPayload,
) -> AppResult<DirectLinkConfig> {
    let replacement = patch.enabled == Some(false)
        || patch
            .resolver_url
            .as_deref()
            .is_some_and(|url| !url.trim().is_empty());
    let current = match loaded {
        Ok(()) => state.direct_link.config(),
        // Never merge a partial credential edit into an unreadable configuration.
        Err(DirectLinkLoadFailure::MalformedJson) if replacement => DirectLinkConfig::default(),
        Err(failure) => return Err(config_unavailable(failure)),
    };
    let next = current.merge_update(patch)?;
    if next.library_ids.iter().any(|&id| id <= 0) {
        return Err(AppError::ValidationError("Invalid library ID".into()));
    }
    Ok(next)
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
    ensure_config_loaded(&state, settings::get(&state.db, DIRECT_LINK_SETTING_KEY)).await?;
    let request_type = parse_request_type(req.request_type.as_deref())?;
    let (path, item) = test_source(&state, &req).await?;
    let request = DirectLinkRequest {
        request_type,
        headers: &headers,
        connect_info,
        play_session_id: None,
    };
    let network = resolve_client_network(&state, &headers, request.peer_ip()).await;
    let mut ctx = build_context(&auth, item.as_ref(), &path, &request, network);
    ctx.username = lookup_username(&state, &auth)
        .await?
        .ok_or_else(missing_user)?;
    Ok(Json(state.direct_link.test_resolve(ctx).await))
}

pub(crate) struct DirectLinkRequest<'a> {
    pub request_type: DirectLinkRequestType,
    pub headers: &'a HeaderMap,
    pub connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    pub play_session_id: Option<&'a str>,
}

impl DirectLinkRequest<'_> {
    fn peer_ip(&self) -> Option<IpAddr> {
        self.connect_info
            .as_ref()
            .map(|Extension(ConnectInfo(addr))| addr.ip())
    }
}

async fn lookup_username(state: &ApiState, auth: &AuthenticatedUser) -> AppResult<Option<String>> {
    if auth.user_id.is_nil() {
        // Server-wide admin API keys have no associated user row.
        Ok(Some("API Key".into()))
    } else if let Some(name) = auth
        .user_name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
    {
        Ok(Some(name.to_owned()))
    } else {
        get_name_by_id(&state.db, auth.user_id).await
    }
}

fn missing_user() -> AppError {
    AppError::Unauthorized("User no longer exists".into())
}

fn build_context(
    auth: &AuthenticatedUser,
    item: Option<&MediaItemRow>,
    path: &str,
    request: &DirectLinkRequest<'_>,
    (client_ip, is_lan): (Option<IpAddr>, bool),
) -> DirectLinkContext {
    DirectLinkContext {
        request_type: request.request_type,
        item_id: item.map(|row| row.id),
        item_name: item.map(|row| row.name.clone()),
        library_id: item.map(|row| row.library_id),
        user_id: auth.user_id,
        username: String::new(),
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
    }
}

/// Call only after authorizing access to the selected media source and operation.
pub(crate) async fn try_direct_link_redirect(
    state: &ApiState,
    auth: &AuthenticatedUser,
    item: &MediaItemRow,
    path: &str,
    request: DirectLinkRequest<'_>,
) -> Option<Response> {
    let read = settings::get(&state.db, DIRECT_LINK_SETTING_KEY);
    redirect_with_setting(state, auth, item, path, request, read).await
}

async fn redirect_with_setting(
    state: &ApiState,
    auth: &AuthenticatedUser,
    item: &MediaItemRow,
    path: &str,
    request: DirectLinkRequest<'_>,
    read: impl Future<Output = AppResult<Option<String>>>,
) -> Option<Response> {
    let context = |network| build_context(auth, Some(item), path, &request, network);
    if ensure_config_loaded(state, read).await.is_err() {
        return preparation_error(state, context((None, false)), false, CONFIG_UNAVAILABLE);
    }
    let config = state.direct_link.config();
    let download = request.request_type == DirectLinkRequestType::Download;
    // Exclude unrelated libraries, paths and operations before classifying the network.
    if !config.matches_scope(Some(item.library_id), path, false, download) {
        return None;
    }
    let peer = request.peer_ip();
    let wan_only = config.network_policy == DirectLinkNetworkPolicy::WanOnly;
    let network = match resolve_client_network_checked(state, request.headers, peer).await {
        Ok((_, true)) if wan_only => return None,
        Ok(network) => network,
        Err(_) => {
            let ip = resolve_client_ip(request.headers, peer, false).map(|ip| ip.to_canonical());
            if wan_only {
                return preparation_error(
                    state,
                    context((ip, false)),
                    config.allow_fallback,
                    NETWORK_UNAVAILABLE,
                );
            }
            (ip, false)
        }
    };
    resolve_in_scope(
        state,
        context(network),
        lookup_username(state, auth).await,
        config.allow_fallback,
    )
    .await
}

async fn resolve_in_scope(
    state: &ApiState,
    mut ctx: DirectLinkContext,
    username: AppResult<Option<String>>,
    allow_fallback: bool,
) -> Option<Response> {
    match username {
        Ok(Some(name)) => {
            ctx.username = name;
            resolution_response(state.direct_link.resolve(ctx).await, allow_fallback)
        }
        Ok(None) => Some(missing_user().into_response()),
        Err(_) => preparation_error(state, ctx, allow_fallback, CONTEXT_UNAVAILABLE),
    }
}

fn preparation_error(
    state: &ApiState,
    ctx: DirectLinkContext,
    allow_fallback: bool,
    message: &'static str,
) -> Option<Response> {
    let resolution = state.direct_link.record_error(ctx, allow_fallback, message);
    resolution_response(resolution, allow_fallback)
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
    use std::{collections::HashMap, sync::Arc};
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
        let routes = router()
            .with_state(state.clone())
            .layer(Extension(test_user(is_admin)));
        Ok((routes, state))
    }

    fn test_user(is_admin: bool) -> AuthenticatedUser {
        AuthenticatedUser {
            user_id: Uuid::new_v4(),
            user_name: None,
            is_admin,
            is_api_key: false,
            device_id: "test".into(),
            client_name: None,
            token: String::new(),
            session_id: String::new(),
        }
    }

    fn test_item(library_id: i64) -> MediaItemRow {
        MediaItemRow {
            id: 1,
            entity_id: 1,
            presentation_id: 1,
            guid: None,
            etag: None,
            name: "Example".into(),
            original_title: None,
            sort_name: None,
            r#type: "Movie".into(),
            parent_id: None,
            series_id: None,
            season_id: None,
            index_number: None,
            parent_index_number: None,
            production_year: None,
            community_rating: None,
            official_rating: None,
            date_created: Default::default(),
            date_modified: None,
            premiere_date: None,
            end_date: None,
            run_time_ticks: None,
            is_folder: false,
            path: Some("/media/example.mkv".into()),
            library_id,
            overview: None,
            tagline: None,
            video_codec: None,
            audio_codec: None,
            width: None,
            height: None,
            average_frame_rate: None,
            container: None,
            size: None,
            media_source_run_time_ticks: None,
            media_sources: Value::Null,
            media_streams: Value::Null,
            provider_ids: Value::Null,
            image_tags: Value::Null,
            backdrop_image_tags: Value::Null,
            people: Value::Null,
            genres: Value::Null,
            studios: Value::Null,
            tags: Value::Null,
            chapters: Value::Null,
            external_urls: Value::Null,
            remote_trailers: Value::Null,
            locked_fields: Value::Null,
            extra_data: Value::Null,
            is_locked: false,
            tmdb_collection_id: None,
            tmdb_collection_name: None,
            strm_target: None,
            intro_start_ticks: None,
            intro_end_ticks: None,
            credits_start_ticks: None,
        }
    }

    fn stream_request(headers: &HeaderMap) -> DirectLinkRequest<'_> {
        DirectLinkRequest {
            request_type: DirectLinkRequestType::Stream,
            headers,
            connect_info: None,
            play_session_id: None,
        }
    }

    async fn assert_blocked(
        response: Option<Response>,
        message: &str,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let response = response.ok_or("unexpected server passthrough")?;
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        assert_eq!(response.headers()[header::CONTENT_TYPE], "text/plain");
        assert_eq!(to_bytes(response.into_body(), 4096).await?, message);
        Ok(())
    }

    async fn assert_policy_error(
        state: &ApiState,
        response: Option<Response>,
        allow_fallback: bool,
        message: &str,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let log = &state.direct_link.logs()[0];
        assert_eq!(log.error.as_deref(), Some(message));
        assert_eq!(log.client_ip.as_deref(), Some("192.168.1.50"));
        assert!(!log.is_lan);
        if allow_fallback {
            assert!(response.is_none());
            assert_eq!(log.outcome, "error");
        } else {
            assert_blocked(response, message).await?;
            assert_eq!(log.outcome, "fallback_blocked");
        }
        Ok(())
    }

    #[tokio::test]
    async fn wan_only_settings_failure_behind_proxy() -> Result<(), Box<dyn std::error::Error>> {
        let (_, state) = test_router(false).await?;
        let auth = test_user(false);
        let item = test_item(7);
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", "203.0.113.9".parse()?);
        let proxy = "[::ffff:192.168.1.50]:1234".parse::<SocketAddr>()?;
        for allow_fallback in [false, true] {
            state.direct_link.apply_config(DirectLinkConfig {
                enabled: true,
                network_policy: DirectLinkNetworkPolicy::WanOnly,
                allow_fallback,
                ..Default::default()
            });
            let request = DirectLinkRequest {
                connect_info: Some(Extension(ConnectInfo(proxy))),
                ..stream_request(&headers)
            };
            let result = try_direct_link_redirect(&state, &auth, &item, "/media/a", request).await;
            assert_policy_error(&state, result, allow_fallback, NETWORK_UNAVAILABLE).await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn redirect_checks_scope_before_user_lookup() -> Result<(), Box<dyn std::error::Error>> {
        let (_, state) = test_router(false).await?;
        let auth = test_user(false);
        let headers = HeaderMap::new();
        let path = "/media/example.mkv";
        let config = DirectLinkConfig {
            enabled: true,
            network_policy: DirectLinkNetworkPolicy::All,
            allow_fallback: false,
            library_ids: vec![7],
            path_prefixes: vec!["/media".into()],
            ..Default::default()
        };
        state.direct_link.apply_config(config.clone());
        for (library_id, path) in [(8, path), (7, "/media2/a.mkv")] {
            let item = test_item(library_id);
            let request = stream_request(&headers);
            let result = try_direct_link_redirect(&state, &auth, &item, path, request).await;
            assert!(result.is_none(), "library {library_id} {path}");
        }
        assert!(state.direct_link.logs().is_empty());

        let item = test_item(7);
        let peer = "[::ffff:192.168.1.50]:1234".parse::<SocketAddr>()?;
        for allow_fallback in [true, false] {
            state.direct_link.apply_config(DirectLinkConfig {
                allow_fallback,
                ..config.clone()
            });
            let request = DirectLinkRequest {
                connect_info: Some(Extension(ConnectInfo(peer))),
                ..stream_request(&headers)
            };
            let result = try_direct_link_redirect(&state, &auth, &item, path, request).await;
            assert_policy_error(&state, result, allow_fallback, CONTEXT_UNAVAILABLE).await?;

            let request = stream_request(&headers);
            let context = build_context(&auth, Some(&item), path, &request, (None, false));
            let response = resolve_in_scope(&state, context, Ok(None), allow_fallback)
                .await
                .ok_or("expected missing user rejection")?;
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
            let body = to_bytes(response.into_body(), 4096).await?;
            let error: Value = serde_json::from_slice(&body)?;
            assert_eq!(error["error_code"], "Unauthorized");
            assert_eq!(
                error["message"],
                AppError::Unauthorized("User no longer exists".into()).to_string()
            );
        }
        assert_eq!(state.direct_link.logs().len(), 2);
        Ok(())
    }

    #[tokio::test]
    async fn failed_policy_retries_before_playback() -> Result<(), Box<dyn std::error::Error>> {
        let (routes, state) = test_router(true).await?;
        let auth = AuthenticatedUser {
            user_id: Uuid::nil(),
            is_api_key: true,
            ..test_user(true)
        };
        let item = test_item(7);
        let headers = HeaderMap::new();
        let path = "https://media.example/a?opaque=source-secret";
        let unavailable = DirectLinkLoadFailure::DatabaseUnavailable;
        state.direct_link.mark_load_failed(unavailable);
        let request = stream_request(&headers);
        let response = try_direct_link_redirect(&state, &auth, &item, path, request).await;
        assert_blocked(response, CONFIG_UNAVAILABLE).await?;
        assert_eq!(state.direct_link.load_failure(), Some(unavailable));
        for method in [Method::GET, Method::POST] {
            let request = Request::builder()
                .method(method)
                .uri("/Linlang/DirectLink/Config")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"Enabled":false}"#))?;
            let response = routes.clone().oneshot(request).await?;
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        }

        // Only replace the setting read. The closed pool still exercises the All
        // policy's socket fallback, and the admin API key needs no user row.
        let retry = |raw| {
            let read = std::future::ready(Ok(raw));
            redirect_with_setting(&state, &auth, &item, path, stream_request(&headers), read)
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let strict = json!({
            "Enabled": true, "AllowFallback": false, "NetworkPolicy": "all",
            "ResolverUrl": format!("http://{}/resolve", listener.local_addr()?)
        });
        let target = "https://cdn.example/a";
        let resolver = Router::new().route(
            "/resolve",
            post(move || async move { Json(json!({"url": target})) }),
        );
        let task = tokio::spawn(async move { axum::serve(listener, resolver).await });
        let recovered = retry(Some(strict.to_string()))
            .await
            .ok_or("missing redirect")?;
        task.abort();
        assert_eq!(recovered.status(), StatusCode::FOUND);
        assert_eq!(recovered.headers()[header::LOCATION], target);
        assert_eq!(state.direct_link.load_failure(), None);
        assert!(!state.direct_link.config().allow_fallback);

        let malformed = DirectLinkLoadFailure::MalformedJson;
        state.direct_link.mark_load_failed(malformed);
        let response = retry(Some("{malformed-secret".into())).await;
        assert_blocked(response, CONFIG_UNAVAILABLE).await?;
        assert_eq!(state.direct_link.load_failure(), Some(malformed));
        let logs = state.direct_link.logs();
        assert_eq!(logs.len(), 3);
        assert!(!format!("{logs:?}").contains("secret"));
        for log in [&logs[0], &logs[2]] {
            assert_eq!(log.error.as_deref(), Some(CONFIG_UNAVAILABLE));
            assert_eq!(log.outcome, "fallback_blocked");
        }
        assert!(retry(None).await.is_none());
        assert_eq!(state.direct_link.load_failure(), None);
        assert!(!state.direct_link.config().enabled);
        Ok(())
    }

    #[tokio::test]
    async fn malformed_policy_requires_explicit_replacement() -> AppResult<()> {
        let (_, state) = test_router(true).await?;
        let failure = DirectLinkLoadFailure::MalformedJson;
        state.direct_link.mark_load_failed(failure);
        let merge = |patch| merge_config_update(&state, Err(failure), patch);
        let patch = UpdateDirectLinkConfigPayload {
            auth_token: Some("replacement".into()),
            ..Default::default()
        };
        assert!(matches!(
            merge(patch.clone()),
            Err(AppError::ServiceUnavailable(_))
        ));
        let fresh = UpdateDirectLinkConfigPayload {
            enabled: Some(true),
            resolver_url: Some("https://resolver.example/resolve".into()),
            expected_resolver_origin: Some(String::new()),
            ..patch
        };
        assert!(matches!(
            merge(UpdateDirectLinkConfigPayload {
                expected_resolver_origin: Some("https://old.example".into()),
                ..fresh.clone()
            }),
            Err(AppError::Conflict(_))
        ));
        assert!(merge(fresh)?.enabled);
        let disabled = merge(UpdateDirectLinkConfigPayload {
            enabled: Some(false),
            ..Default::default()
        })?;
        assert!(!disabled.enabled);
        assert_eq!(state.direct_link.load_failure(), Some(failure));
        Ok(())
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

    #[tokio::test]
    async fn cached_client_network_and_username_avoid_db_queries_on_direct_link_hot_path()
    -> Result<(), Box<dyn std::error::Error>> {
        // `test_router` uses a closed PgPool so any accidental DB query fails immediately.
        let (_, state) = test_router(false).await?;
        state.runtime_config.write().await.client_network =
            Some(emby_core::state::ClientNetworkConfig {
                is_behind_proxy: true,
                local_networks: vec!["10.99.0.0/16".into()],
            });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let resolver = Router::new().route(
            "/resolve",
            post(|| async { Json(json!({"url": "https://cdn.example/hot-path.mkv"})) }),
        );
        let task = tokio::spawn(async move { axum::serve(listener, resolver).await });
        state.direct_link.apply_config(DirectLinkConfig {
            enabled: true,
            allow_fallback: false,
            network_policy: DirectLinkNetworkPolicy::WanOnly,
            resolver_url: format!("http://{addr}/resolve"),
            ..Default::default()
        });

        let mut auth = test_user(false);
        auth.user_name = Some("cached-alice".into());
        let item = test_item(7);
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", "203.0.113.42".parse()?);
        let response = try_direct_link_redirect(
            &state,
            &auth,
            &item,
            "/media/example.mkv",
            stream_request(&headers),
        )
        .await
        .ok_or("expected 302 redirect without DB access")?;
        task.abort();
        assert_eq!(response.status(), StatusCode::FOUND);
        assert_eq!(
            response.headers()[header::LOCATION],
            "https://cdn.example/hot-path.mkv"
        );
        Ok(())
    }
}
