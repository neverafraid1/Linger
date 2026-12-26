//! Authentication middleware for Emby API.
//!
//! Supports two authentication methods:
//! 1. `X-Emby-Authorization` header:
//!    `MediaBrowser Client="...", Device="...", DeviceId="...", Version="...", Token="..."`
//! 2. `api_key` query parameter
//!
//! Public endpoints (no auth required) are whitelisted.

use axum::{
    Json,
    body::Body,
    extract::State,
    http::{HeaderMap, Request, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};
use emby_core::{
    error::{AppError, AppResult},
    state::AppState,
};
use serde_json::{Value, json};
use tracing::debug;
use uuid::Uuid;

/// Information about the authenticated user, injected into request extensions.
#[derive(Debug, Clone)]
pub struct AuthenticatedUser {
    pub user_id: uuid::Uuid,
    pub user_name: Option<String>,
    pub is_admin: bool,
    pub is_api_key: bool,
    pub device_id: String,
    pub client_name: Option<String>,
    pub token: String,
    pub session_id: String,
}

/// Parsed Emby authorization header fields.
#[derive(Debug, Default)]
pub(crate) struct EmbyAuthHeader {
    pub(crate) token: Option<String>,
    pub(crate) device_id: Option<String>,
    pub(crate) client: Option<String>,
    pub(crate) device: Option<String>,
    pub(crate) version: Option<String>,
}

/// Endpoints that don't require authentication.
const PUBLIC_PATHS: &[&str] = &[
    "/System/Info/Public",
    "/System/Ping",
    "/Users/AuthenticateByName",
    "/Users/Public",
    "/Users/ForgotPassword",
    "/Users/ForgotPassword/Pin",
    "/Setup/Status",
    "/Setup/InitialAdmin",
    "/openapi",
    "/openapi.json",
    "/swagger",
    "/swagger.json",
    "/Branding/Configuration",
    "/Branding/Css",
    "/Branding/Css.css",
];

/// Path prefixes that are always public (static files, web UI).
const PUBLIC_PREFIXES: &[&str] = &[
    "/web/", // Web UI 静态文件（JS/CSS/HTML）及 /web 重定向
    "/",     // 根路径重定向
];

/// API handlers that live below `/web/` but are not static assets.
///
/// Emby's own WebAppService places these alongside the web bundle. They still
/// require user authentication, so they must be checked before the static-web
/// prefix allowlist below.
const AUTHENTICATED_WEB_API_PATHS: &[&str] = &[
    "/web/ConfigurationPage",
    "/web/ConfigurationPages",
    "/web/strings",
    "/web/stringset",
];

/// Strip an optional leading `/emby` or `/mediabrowser` prefix without allocating.
fn strip_emby_prefix(path: &str) -> &str {
    for prefix in ["/emby", "/mediabrowser"] {
        if path.len() >= prefix.len()
            && path.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
        {
            let rest = &path[prefix.len()..];
            if rest.is_empty() || rest.starts_with('/') {
                return rest;
            }
        }
    }
    path
}

fn is_public_user_authenticate_path(stripped: &str) -> bool {
    let mut segments = stripped.trim_start_matches('/').split('/');
    let Some(first) = segments.next() else {
        return false;
    };
    let Some(user_id) = segments.next() else {
        return false;
    };
    let Some(action) = segments.next() else {
        return false;
    };
    segments.next().is_none()
        && first.eq_ignore_ascii_case("Users")
        && !user_id.is_empty()
        && action.eq_ignore_ascii_case("Authenticate")
}

/// Check if a request path is a public endpoint.
fn is_public(path: &str) -> bool {
    let stripped = strip_emby_prefix(path);
    if AUTHENTICATED_WEB_API_PATHS
        .iter()
        .any(|candidate| stripped.eq_ignore_ascii_case(candidate))
    {
        return false;
    }

    // 精确匹配公开端点（零堆分配）
    if PUBLIC_PATHS
        .iter()
        .any(|p| stripped.eq_ignore_ascii_case(p))
        || is_public_user_authenticate_path(stripped)
    {
        return true;
    }
    // 前缀匹配（Web UI 静态资源）
    PUBLIC_PREFIXES.iter().any(|prefix| {
        if *prefix == "/" {
            path == "/"
        } else {
            path.starts_with(prefix) || path.eq_ignore_ascii_case(prefix.trim_end_matches('/'))
        }
    })
}

fn is_image_request_without_auth_allowed(req: &Request<Body>) -> bool {
    let method = req.method();
    if method != axum::http::Method::GET && method != axum::http::Method::HEAD {
        return false;
    }

    let path = strip_emby_prefix(req.uri().path());

    (path.starts_with("/Items/")
        || path.starts_with("/Genres/")
        || path.starts_with("/Studios/")
        || path.starts_with("/Persons/"))
        && path.contains("/Images/")
}

/// Parse the `X-Emby-Authorization` header value.
///
/// Format: `MediaBrowser Client="Emby Web", Device="Chrome", DeviceId="abc", Version="4.7", Token="xyz"`
pub(crate) fn parse_emby_auth_header(value: &str) -> EmbyAuthHeader {
    let mut auth = EmbyAuthHeader::default();

    // Strip "MediaBrowser " prefix
    let body = value
        .trim_start_matches("MediaBrowser ")
        .trim_start_matches("Emby ");

    for part in split_auth_fields(body) {
        let part = part.trim();
        if let Some((key, val)) = part.split_once('=') {
            let key = key.trim();
            let slot = if key.eq_ignore_ascii_case("token") {
                &mut auth.token
            } else if key.eq_ignore_ascii_case("deviceid") {
                &mut auth.device_id
            } else if key.eq_ignore_ascii_case("client") {
                &mut auth.client
            } else if key.eq_ignore_ascii_case("device") {
                &mut auth.device
            } else if key.eq_ignore_ascii_case("version") {
                &mut auth.version
            } else {
                continue;
            };
            *slot = Some(val.trim().trim_matches('"').to_owned());
        }
    }

    auth
}

fn split_auth_fields(value: &str) -> impl Iterator<Item = &str> {
    let mut quoted = false;
    value.split(move |ch| {
        if ch == '"' {
            quoted = !quoted;
        }
        ch == ',' && !quoted
    })
}

pub(crate) fn parse_emby_auth_headers(headers: &HeaderMap) -> EmbyAuthHeader {
    headers
        .get("X-Emby-Authorization")
        .or_else(|| headers.get("Authorization"))
        .and_then(|v| v.to_str().ok())
        .map(parse_emby_auth_header)
        .unwrap_or_default()
}

pub(crate) fn header_value(headers: &HeaderMap, names: &[&str]) -> Option<String> {
    names.iter().find_map(|name| {
        headers
            .get(*name)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string)
    })
}

#[derive(Debug, Clone)]
struct RequestDeviceInfo {
    device_id: String,
    client_name: Option<String>,
    device_name: Option<String>,
    version: Option<String>,
    remote_end_point: Option<String>,
    has_client_identity: bool,
    has_client_endpoint: bool,
}

fn fnv1a64(seed: u64, input: &[u8]) -> u64 {
    let mut hash = seed;
    for byte in input {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100_0000_01b3);
    }
    hash
}

fn api_key_session_id(token: &str, device_id: &str) -> String {
    let input = format!("linlang-api-key-session:{token}:{device_id}");
    let first = fnv1a64(0xcbf2_9ce4_8422_2325, input.as_bytes());
    let second = fnv1a64(0xaf63_bd4c_8601_b7df, input.as_bytes());
    format!("{first:016x}{second:016x}")
}

/// Extract token from request (header or query param).
#[cfg(test)]
fn extract_token(req: &Request<Body>) -> Option<String> {
    request_token(req, &Default::default())
}

type ParsedHeader = std::sync::OnceLock<EmbyAuthHeader>;

fn request_token(req: &Request<Body>, header: &ParsedHeader) -> Option<String> {
    // 0. Many Emby clients use lightweight token headers for image/media requests.
    for header_name in ["X-Emby-Token", "X-MediaBrowser-Token"] {
        if let Some(token) = req
            .headers()
            .get(header_name)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            return Some(token.to_string());
        }
    }

    // 1. Try X-Emby-Authorization header
    let parsed = header.get_or_init(|| parse_emby_auth_headers(req.headers()));
    if let Some(token) = parsed.token.as_ref().filter(|token| !token.is_empty()) {
        return Some(token.clone());
    }

    // 2. Try query parameters used by browsers and several third-party clients.
    if let Some(query) = req.uri().query() {
        for pair in query.split('&') {
            if let Some((k, v)) = pair.split_once('=')
                && matches!(
                    k.to_ascii_lowercase().as_str(),
                    "api_key"
                        | "apikey"
                        | "token"
                        | "access_token"
                        | "accesstoken"
                        | "x-emby-token"
                        | "x-mediabrowser-token"
                )
                && !v.is_empty()
            {
                let decoded = urlencoding::decode(v)
                    .map(|value| value.into_owned())
                    .unwrap_or_else(|_| v.to_string());
                return Some(decoded);
            }
        }
    }

    None
}

/// Fast-path extraction of a caller's reported `DeviceId` without parsing IP
/// forwarding headers or allocating full device metadata.
#[cfg(test)]
fn extract_request_device_id(req: &Request<Body>) -> Option<String> {
    request_device_id(req.headers(), &Default::default())
}

fn request_device_id(headers: &HeaderMap, header: &ParsedHeader) -> Option<String> {
    header
        .get_or_init(|| parse_emby_auth_headers(headers))
        .device_id
        .clone()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| header_value(headers, &["X-Emby-Device-Id", "X-MediaBrowser-Device-Id"]))
}

/// Extract device info from Emby auth headers and lightweight client headers.
#[cfg(test)]
fn extract_device_info(req: &Request<Body>, is_behind_proxy: bool) -> RequestDeviceInfo {
    extract_device_info_with_networks(
        req,
        is_behind_proxy,
        &[],
        parse_emby_auth_headers(req.headers()),
    )
}

fn extract_device_info_with_networks(
    req: &Request<Body>,
    is_behind_proxy: bool,
    local_networks: &[String],
    parsed: EmbyAuthHeader,
) -> RequestDeviceInfo {
    let headers = req.headers();
    let header_device_id = header_value(headers, &["X-Emby-Device-Id", "X-MediaBrowser-Device-Id"]);
    let header_client = header_value(headers, &["X-Emby-Client", "X-MediaBrowser-Client"]);
    let header_device_name = header_value(
        headers,
        &["X-Emby-Device-Name", "X-MediaBrowser-Device-Name"],
    );
    let header_version = header_value(
        headers,
        &["X-Emby-Client-Version", "X-MediaBrowser-Client-Version"],
    );
    let peer_ip = req
        .extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|ci| ci.0.ip());
    let remote_end_point = crate::routes::access::resolve_client_ip_with_networks(
        headers,
        peer_ip,
        is_behind_proxy,
        local_networks,
    )
    .map(|ip| ip.to_canonical().to_string());
    let has_client_identity = parsed.device_id.is_some()
        || parsed.client.is_some()
        || parsed.device.is_some()
        || parsed.version.is_some()
        || header_device_id.is_some()
        || header_client.is_some()
        || header_device_name.is_some()
        || header_version.is_some();
    let has_client_endpoint = remote_end_point.is_some();
    RequestDeviceInfo {
        device_id: parsed
            .device_id
            .filter(|v| !v.trim().is_empty())
            .or(header_device_id)
            .unwrap_or_else(|| "unknown".into()),
        client_name: parsed.client.or(header_client),
        device_name: parsed.device.or(header_device_name),
        version: parsed.version.or(header_version),
        remote_end_point,
        has_client_identity,
        has_client_endpoint,
    }
}

pub(crate) async fn device_is_disabled(state: &AppState, device_id: &str) -> AppResult<bool> {
    if device_id == "unknown" {
        return Ok(false);
    }
    if let Some(disabled) = state.cached_device_disabled(device_id).await {
        return Ok(disabled);
    }
    let epoch = state.auth_cache_epoch();
    let disabled = emby_db::repo::devices::is_disabled(&state.db, device_id).await?;
    state
        .cache_device_disabled_if_current(device_id.to_string(), disabled, epoch)
        .await;
    Ok(disabled)
}

fn disabled_device_response() -> Response {
    (
        StatusCode::FORBIDDEN,
        Json(json!({
            "error_code": "Forbidden",
            "message": "This device has been disabled."
        })),
    )
        .into_response()
}

fn disabled_user_response() -> Response {
    (
        StatusCode::FORBIDDEN,
        Json(json!({
            "error_code": "Forbidden",
            "message": "User account is disabled."
        })),
    )
        .into_response()
}

pub(crate) fn user_is_disabled(user: &emby_db::models::UserRow) -> bool {
    user.is_disabled
        || user
            .policy
            .get("IsDisabled")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
}

pub(crate) const DEVICE_ACCESS_DENIED_MESSAGE: &str = "You've not been granted access to connect from this device. Please ask your server administrator to grant you the appropriate access.";

pub(crate) fn user_policy_allows_device(policy: &Value, device_id: &str) -> bool {
    if policy
        .get("EnableAllDevices")
        .and_then(Value::as_bool)
        .unwrap_or(true)
    {
        return true;
    }

    policy
        .get("EnabledDevices")
        .and_then(Value::as_array)
        .is_some_and(|devices| {
            devices
                .iter()
                .filter_map(Value::as_str)
                .any(|enabled| enabled == device_id)
        })
}

fn invalid_or_expired_access_token_response() -> Response {
    AppError::PlainText {
        status: StatusCode::UNAUTHORIZED,
        message: "Access token is invalid or expired.".into(),
    }
    .into_response()
}

async fn upsert_device_info(
    state: &AppState,
    user_id: Uuid,
    user_name: Option<&str>,
    device: &RequestDeviceInfo,
) -> AppResult<()> {
    if device.device_id == "unknown" {
        return Ok(());
    }
    let user_id = (!user_id.is_nil()).then_some(user_id);
    let options = match device.remote_end_point.as_deref() {
        Some(ip) => json!({ "IpAddress": ip }),
        None => json!({}),
    };
    emby_db::repo::devices::upsert_session_device(
        &state.db,
        &device.device_id,
        device.device_name.as_deref(),
        device.client_name.as_deref(),
        device.version.as_deref(),
        user_id,
        user_name,
        &options,
        device.has_client_identity,
        device.has_client_endpoint,
    )
    .await?;
    Ok(())
}

/// Axum middleware function for authentication.
pub async fn auth_middleware(
    State(state): State<AppState>,
    mut req: Request<Body>,
    next: Next,
) -> Response {
    let path = req.uri().path().to_string();

    // Skip auth for public endpoints
    if is_public(&path) {
        debug!("Public endpoint, skipping auth: {path}");
        return next.run(req).await;
    }

    // Extract token
    let parsed = ParsedHeader::new();
    let token = match request_token(&req, &parsed) {
        Some(t) => t,
        None => {
            if is_image_request_without_auth_allowed(&req) {
                req.extensions_mut().insert(AuthenticatedUser {
                    user_id: uuid::Uuid::nil(),
                    user_name: None,
                    is_admin: false,
                    is_api_key: false,
                    device_id: "anonymous-image-request".into(),
                    client_name: Some("ImageRequest".into()),
                    token: String::new(),
                    session_id: String::new(),
                });
                return next.run(req).await;
            }
            return invalid_or_expired_access_token_response();
        }
    };

    tracing::debug!(%path, "auth_middleware: authenticating request");

    // Look up session in cache first (fast path).
    // Multiple automation tools may share one API key with distinct `DeviceId`
    // headers; look up the per-(token, device_id) API-key cache whenever the
    // primary token slot holds a different device so steady-state multi-device
    // API key traffic hits memory without thrashing PostgreSQL.
    let cached = match state.cached_session(&token).await {
        Some(s) if s.is_api_key => {
            let req_device_id =
                request_device_id(req.headers(), &parsed).unwrap_or_else(|| "unknown".into());
            if req_device_id == s.device_id {
                Some(s)
            } else {
                state.cached_api_key_session(&token, &req_device_id).await
            }
        }
        None => {
            let req_device_id =
                request_device_id(req.headers(), &parsed).unwrap_or_else(|| "unknown".into());
            state.cached_api_key_session(&token, &req_device_id).await
        }
        other => other,
    };

    if let Some(s) = cached {
        let session_id = s.session_id;
        let user_id = s.user_id;
        let cached_user_name = s.user_name;
        let is_admin = s.is_admin;
        let is_api_key = s.is_api_key;
        let device_id = s.device_id;
        let cached_client = s.client_name;

        match device_is_disabled(&state, &device_id).await {
            Ok(true) => return disabled_device_response(),
            Err(error) => return error.into_response(),
            Ok(false) => {}
        }

        // A session is inserted only after its user and device policy have
        // been checked. User policy changes evict all of that user's cached
        // sessions, so the steady-state playback path needs no user query.
        req.extensions_mut().insert(AuthenticatedUser {
            user_id,
            user_name: cached_user_name,
            is_admin,
            is_api_key,
            device_id: device_id.clone(),
            client_name: cached_client,
            token: token.clone(),
            session_id: session_id.clone(),
        });

        // The device was registered when the session entered the cache. Keep
        // segment requests read/write-free and batch only session activity.
        // Segment and image requests can arrive far faster than the 30-second
        // activity flush. A full bounded queue only drops a duplicate touch;
        // it must never backpressure media delivery or grow without bound.
        if !is_api_key || device_id != "unknown" {
            let _ = state.activity_tx.try_send(session_id);
        }

        return next.run(req).await;
    }

    let auth_epoch = state.auth_cache_epoch();
    let parsed = parsed
        .into_inner()
        .unwrap_or_else(|| parse_emby_auth_headers(req.headers()));
    match emby_db::repo::api_keys::get_by_key(&state.db, &token).await {
        Ok(Some(key)) => {
            authenticate_api_key(&state, req, next, token, key, auth_epoch, parsed).await
        }
        Ok(None) => authenticate_stored_session(&state, req, next, token, auth_epoch, parsed).await,
        Err(error) => error.into_response(),
    }
}

async fn authenticate_api_key(
    state: &AppState,
    mut req: Request<Body>,
    next: Next,
    token: String,
    api_key: emby_db::models::ApiKeyRow,
    auth_epoch: u64,
    parsed: EmbyAuthHeader,
) -> Response {
    // API key auth — treat as admin if no user_id
    let user_id = api_key.user_id.unwrap_or(uuid::Uuid::nil());
    let user_row = if user_id.is_nil() {
        None
    } else {
        match emby_db::repo::users::get_by_id(&state.db, user_id).await {
            Ok(Some(user)) => Some(user),
            Ok(None) => {
                return (
                    StatusCode::UNAUTHORIZED,
                    Json(json!({
                        "error_code": "Unauthorized",
                        "message": "The API key user no longer exists."
                    })),
                )
                    .into_response();
            }
            Err(error) => return error.into_response(),
        }
    };
    if user_row.as_ref().is_some_and(user_is_disabled) {
        return disabled_user_response();
    }
    let is_admin = user_id.is_nil()
        || user_row
            .as_ref()
            .map(|u| {
                u.policy
                    .get("IsAdministrator")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false)
            })
            .unwrap_or(false);
    let (is_behind_proxy, local_networks) =
        crate::routes::access::client_network_settings_for_app_state(state)
            .await
            .unwrap_or((false, Vec::new()));
    let mut request_device =
        extract_device_info_with_networks(&req, is_behind_proxy, &local_networks, parsed);
    let raw_req_device_id = request_device.device_id.clone();
    if request_device.device_id == "unknown"
        && let Some(reported_device_id) = api_key.reported_device_id.as_deref()
    {
        request_device.device_id = reported_device_id.to_string();
    }
    if request_device.client_name.is_none() {
        request_device.client_name = Some(api_key.name.clone());
    }
    if request_device.device_name.is_none() {
        request_device.device_name = api_key.device_name.clone();
    }
    if request_device.version.is_none() {
        request_device.version = Some(api_key.app_version.clone());
    }
    if request_device.remote_end_point.is_none() && !api_key.ip_address.is_empty() {
        request_device.remote_end_point = Some(api_key.ip_address.clone());
    }
    match device_is_disabled(state, &request_device.device_id).await {
        Ok(true) => return disabled_device_response(),
        Err(error) => return error.into_response(),
        Ok(false) => {}
    }
    if user_row
        .as_ref()
        .is_some_and(|user| !user_policy_allows_device(&user.policy, &request_device.device_id))
    {
        return invalid_or_expired_access_token_response();
    }
    let user_name = user_row.as_ref().map(|row| row.name.as_str());
    if let Err(error) = upsert_device_info(state, user_id, user_name, &request_device).await {
        return error.into_response();
    }
    let session_id = api_key_session_id(&token, &request_device.device_id);
    if request_device.device_id != "unknown"
        && let Err(error) = emby_db::repo::sessions::insert(
            &state.db,
            &session_id,
            (!user_id.is_nil()).then_some(user_id),
            &request_device.device_id,
            request_device.device_name.as_deref(),
            request_device.client_name.as_deref(),
            request_device.version.as_deref(),
            request_device.version.as_deref(),
            request_device.remote_end_point.as_deref(),
            &json!({}),
        )
        .await
    {
        return error.into_response();
    }
    if let Err(error) = emby_db::repo::api_keys::touch_last_used(&state.db, &token).await {
        return error.into_response();
    }

    let user_name_owned = user_name.map(str::to_owned);
    let session_cache = emby_core::state::SessionCache {
        session_id: session_id.clone(),
        user_id,
        user_name: user_name_owned.clone(),
        device_id: request_device.device_id.clone(),
        is_admin,
        is_api_key: true,
        client_name: request_device.client_name.clone(),
        device_name: request_device.device_name.clone(),
    };
    state
        .cache_session_if_current(&token, session_cache.clone(), auth_epoch)
        .await;
    state
        .cache_api_key_session_if_current(
            &token,
            &request_device.device_id,
            session_cache.clone(),
            auth_epoch,
        )
        .await;
    if raw_req_device_id != request_device.device_id {
        state
            .cache_api_key_session_if_current(&token, &raw_req_device_id, session_cache, auth_epoch)
            .await;
    }

    req.extensions_mut().insert(AuthenticatedUser {
        user_id,
        user_name: user_name_owned,
        is_admin,
        is_api_key: true,
        device_id: request_device.device_id,
        client_name: request_device.client_name,
        token,
        session_id,
    });

    next.run(req).await
}

async fn authenticate_stored_session(
    state: &AppState,
    mut req: Request<Body>,
    next: Next,
    token: String,
    auth_epoch: u64,
    parsed: EmbyAuthHeader,
) -> Response {
    let session_row = match emby_db::repo::sessions::get_by_token(&state.db, &token).await {
        Ok(Some(session)) if session.is_active => session,
        Ok(_) => return invalid_or_expired_access_token_response(),
        Err(error) => return error.into_response(),
    };
    let _ = state.activity_tx.try_send(session_row.id.clone());

    // Load user to get admin status and device owner metadata.
    let session_user_id = session_row.user_id.unwrap_or_else(uuid::Uuid::nil);
    let user_row = match session_row.user_id {
        Some(user_id) => match emby_db::repo::users::get_by_id(&state.db, user_id).await {
            Ok(Some(user)) => Some(user),
            Ok(None) => {
                return (
                    StatusCode::UNAUTHORIZED,
                    Json(json!({
                        "error_code": "Unauthorized",
                        "message": "The session user no longer exists."
                    })),
                )
                    .into_response();
            }
            Err(error) => return error.into_response(),
        },
        None => None,
    };
    if user_row.as_ref().is_some_and(user_is_disabled) {
        return disabled_user_response();
    }
    if user_row
        .as_ref()
        .is_some_and(|user| !user_policy_allows_device(&user.policy, &session_row.device_id))
    {
        return invalid_or_expired_access_token_response();
    }
    match device_is_disabled(state, &session_row.device_id).await {
        Ok(true) => return disabled_device_response(),
        Err(error) => return error.into_response(),
        Ok(false) => {}
    }
    let is_admin = user_row
        .as_ref()
        .map(|u| {
            u.policy
                .get("IsAdministrator")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
        })
        .unwrap_or(false);

    let user_name_owned = user_row.as_ref().map(|row| row.name.clone());
    // Cache the session
    state
        .cache_session_if_current(
            &token,
            emby_core::state::SessionCache {
                session_id: session_row.id.clone(),
                user_id: session_user_id,
                user_name: user_name_owned.clone(),
                device_id: session_row.device_id.clone(),
                is_admin,
                is_api_key: false,
                client_name: session_row.client_name.clone(),
                device_name: session_row.device_name.clone(),
            },
            auth_epoch,
        )
        .await;

    let (is_behind_proxy, local_networks) =
        crate::routes::access::client_network_settings_for_app_state(state)
            .await
            .unwrap_or((false, Vec::new()));
    let mut request_device =
        extract_device_info_with_networks(&req, is_behind_proxy, &local_networks, parsed);
    request_device.device_id = session_row.device_id.clone();
    if request_device.client_name.is_none() {
        request_device.client_name = session_row.client_name.clone();
    }
    if request_device.device_name.is_none() {
        request_device.device_name = session_row.device_name.clone();
    }
    if request_device.version.is_none() {
        request_device.version = session_row
            .app_version
            .clone()
            .or_else(|| session_row.client_version.clone());
    }
    if request_device.remote_end_point.is_none() {
        request_device.remote_end_point = session_row.remote_end_point.clone();
    }
    if let Err(error) = upsert_device_info(
        state,
        session_user_id,
        user_row.as_ref().map(|row| row.name.as_str()),
        &request_device,
    )
    .await
    {
        return error.into_response();
    }
    req.extensions_mut().insert(AuthenticatedUser {
        user_id: session_user_id,
        user_name: user_name_owned,
        is_admin,
        is_api_key: false,
        device_id: session_row.device_id,
        client_name: session_row.client_name.or(request_device.client_name),
        token,
        session_id: session_row.id,
    });

    next.run(req).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_standard_emby_header() {
        let header = r#"MediaBrowser Client="Emby Web", Device="Chrome", DeviceId="abc123", Version="4.7.0", Token="mytoken""#;
        let parsed = parse_emby_auth_header(header);
        assert_eq!(parsed.token.as_deref(), Some("mytoken"));
        assert_eq!(parsed.device_id.as_deref(), Some("abc123"));
        assert_eq!(parsed.client.as_deref(), Some("Emby Web"));
    }

    #[test]
    fn parse_header_preserves_commas_inside_quoted_values() {
        let header = r#"MediaBrowser Client="Test Client", Device="Phone, Living Room", DeviceId="abc123", Token="token""#;
        let parsed = parse_emby_auth_header(header);
        assert_eq!(parsed.device.as_deref(), Some("Phone, Living Room"));
        assert_eq!(parsed.device_id.as_deref(), Some("abc123"));
        assert_eq!(parsed.token.as_deref(), Some("token"));
    }

    #[test]
    fn parse_emby_prefix_variant() {
        let header = r#"Emby Token="tok456", DeviceId="dev1""#;
        let parsed = parse_emby_auth_header(header);
        assert_eq!(parsed.token.as_deref(), Some("tok456"));
    }

    #[test]
    fn extracts_lightweight_token_headers() {
        let req = Request::builder()
            .uri("/Items/abc/Images/Primary")
            .header("X-Emby-Token", "image-token")
            .body(Body::empty())
            .unwrap();
        assert_eq!(extract_token(&req).as_deref(), Some("image-token"));

        let req = Request::builder()
            .uri("/Items/abc/Images/Primary")
            .header("X-MediaBrowser-Token", "browser-token")
            .body(Body::empty())
            .unwrap();
        assert_eq!(extract_token(&req).as_deref(), Some("browser-token"));
    }

    #[test]
    fn extracts_lightweight_device_headers() {
        let mut req = Request::builder()
            .uri("/emby/Sessions")
            .header("X-Emby-Device-Id", "dev-123")
            .header("X-Emby-Device-Name", "Living Room TV")
            .header("X-Emby-Client", "Sakura BOT")
            .header("X-Emby-Client-Version", "1.0.0")
            .header("X-Forwarded-For", "192.0.2.10, 10.0.0.1")
            .body(Body::empty())
            .unwrap();
        req.extensions_mut()
            .insert(axum::extract::ConnectInfo(std::net::SocketAddr::from((
                [192, 168, 1, 50],
                54321,
            ))));

        // Direct mode ignores spoofed X-Forwarded-For and falls back to TCP peer IP.
        let direct = extract_device_info(&req, false);
        assert_eq!(direct.device_id, "dev-123");
        assert_eq!(direct.device_name.as_deref(), Some("Living Room TV"));
        assert_eq!(direct.client_name.as_deref(), Some("Sakura BOT"));
        assert_eq!(direct.version.as_deref(), Some("1.0.0"));
        assert_eq!(direct.remote_end_point.as_deref(), Some("192.168.1.50"));

        // Proxy mode honors X-Forwarded-For.
        let proxied = extract_device_info(&req, true);
        assert_eq!(proxied.remote_end_point.as_deref(), Some("192.0.2.10"));
    }

    #[tokio::test]
    async fn auth_middleware_handles_multibyte_utf8_token_without_panicking() {
        use axum::{Router, middleware, routing::get};
        use emby_core::config::AppConfig;
        use tower::ServiceExt;

        let config = AppConfig {
            database_url: "postgres://localhost/unused".into(),
            database_max_connections: 2,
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
            server_id: "auth-test".into(),
            web_dir: None,
        };
        // A closed pool gives a deterministic database error without a live server.
        let pool = emby_db::PgPool::connect_lazy(&config.database_url).unwrap();
        pool.close().await;
        let (fs_tx, _fs_rx) = tokio::sync::mpsc::channel(1);
        let (state, _activity_rx, _progress_rx) = AppState::new(pool, config, fs_tx, None);
        let app = Router::new()
            .route("/Items", get(|| async { StatusCode::OK }))
            .layer(middleware::from_fn_with_state(state, auth_middleware));

        let token = "密钥测试令牌";
        let request = Request::builder()
            .uri(format!("/Items?api_key={}", urlencoding::encode(token)))
            .body(Body::empty())
            .unwrap();
        assert_eq!(extract_token(&request).as_deref(), Some(token));
        assert!(!token.is_char_boundary(8));

        // Exercise the debug event that previously sliced the token at byte 8.
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::DEBUG)
            .with_writer(std::io::sink)
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);
        let response = app.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[test]
    fn extracts_token_from_emby_query_parameters() {
        let req = Request::builder()
            .uri("/emby/Users/u/Views?X-Emby-Token=query-token")
            .body(Body::empty())
            .unwrap();
        assert_eq!(extract_token(&req).as_deref(), Some("query-token"));

        let req = Request::builder()
            .uri("/emby/Users/u/Views?X-MediaBrowser-Token=browser-query-token")
            .body(Body::empty())
            .unwrap();
        assert_eq!(extract_token(&req).as_deref(), Some("browser-query-token"));
    }

    #[test]
    fn image_get_and_head_can_be_served_without_auth() {
        let get_req = Request::builder()
            .method("GET")
            .uri("/emby/Items/item-id/Images/Primary?tag=abc")
            .body(Body::empty())
            .unwrap();
        assert!(is_image_request_without_auth_allowed(&get_req));

        let head_req = Request::builder()
            .method("HEAD")
            .uri("/Items/item-id/Images/Backdrop/0")
            .body(Body::empty())
            .unwrap();
        assert!(is_image_request_without_auth_allowed(&head_req));

        let post_req = Request::builder()
            .method("POST")
            .uri("/Items/item-id/Images/Primary")
            .body(Body::empty())
            .unwrap();
        assert!(!is_image_request_without_auth_allowed(&post_req));
    }

    #[test]
    fn public_paths_recognized() {
        assert!(is_public("/System/Info/Public"));
        assert!(is_public("/System/Ping"));
        assert!(is_public("/Users/AuthenticateByName"));
        assert!(is_public(
            "/Users/0e2a5770617b4ba2ae981f2462c14076/Authenticate"
        ));
        assert!(is_public(
            "/emby/Users/0e2a5770617b4ba2ae981f2462c14076/authenticate"
        ));
        assert!(!is_public("/Users//Authenticate"));
        assert!(!is_public("/Users/123/Authenticate/Extra"));
        assert!(!is_public("/Users/123/Password"));
        assert!(is_public("/openapi.json"));
        assert!(is_public("/web/index.html"));
        assert!(is_public("/web/"));
        assert!(is_public("/web"));
        assert!(is_public("/WEB"));
        assert!(!is_public("/webhooks"));
        assert!(!is_public("/webhooks/test"));
        assert!(!is_public("/emby/webhooks/test"));
        assert!(!is_public("/webdav"));
        assert!(!is_public("/web/ConfigurationPages"));
        assert!(!is_public("/web/strings"));
        assert!(is_public("/"));
        assert!(!is_public("/Items"));
        assert!(!is_public("/Users/123/Items"));
    }

    #[test]
    fn fast_path_request_device_id_extracts_auth_and_lightweight_headers() {
        let auth_req = Request::builder()
            .uri("/Items")
            .header(
                "X-Emby-Authorization",
                r#"MediaBrowser Client="Bot", DeviceId="bot-a", Token="k1""#,
            )
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            extract_request_device_id(&auth_req).as_deref(),
            Some("bot-a")
        );

        let header_req = Request::builder()
            .uri("/Items")
            .header("X-Emby-Device-Id", "bot-b")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            extract_request_device_id(&header_req).as_deref(),
            Some("bot-b")
        );

        let empty_req = Request::builder()
            .uri("/Items")
            .header("X-Emby-Authorization", r#"MediaBrowser DeviceId="   ""#)
            .body(Body::empty())
            .unwrap();
        assert_eq!(extract_request_device_id(&empty_req), None);
    }

    #[test]
    fn image_without_auth_strips_mixed_case_emby_and_mediabrowser_prefixes() {
        let emby_req = Request::builder()
            .method("GET")
            .uri("/Emby/Items/item-id/Images/Primary")
            .body(Body::empty())
            .unwrap();
        assert!(is_image_request_without_auth_allowed(&emby_req));

        let mb_req = Request::builder()
            .method("HEAD")
            .uri("/MediaBrowser/Persons/person-id/Images/Primary")
            .body(Body::empty())
            .unwrap();
        assert!(is_image_request_without_auth_allowed(&mb_req));
    }

    #[test]
    fn user_device_policy_defaults_to_all_devices_and_honors_allowlist() {
        assert!(user_policy_allows_device(&json!({}), "any-device"));
        assert!(user_policy_allows_device(
            &json!({ "EnableAllDevices": true, "EnabledDevices": [] }),
            "any-device"
        ));
        assert!(!user_policy_allows_device(
            &json!({ "EnableAllDevices": false, "EnabledDevices": [] }),
            "any-device"
        ));
        assert!(user_policy_allows_device(
            &json!({ "EnableAllDevices": false, "EnabledDevices": ["living-room"] }),
            "living-room"
        ));
        assert!(!user_policy_allows_device(
            &json!({ "EnableAllDevices": false, "EnabledDevices": ["living-room"] }),
            "unknown"
        ));
    }
}
