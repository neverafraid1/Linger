use super::*;
use axum::extract::ConnectInfo;
use std::net::{IpAddr, SocketAddr};

#[derive(Debug, Clone)]
pub(super) struct LoginDeviceInfo {
    pub(super) device_id: String,
    pub(super) device_name: Option<String>,
    pub(super) client_name: Option<String>,
    pub(super) version: Option<String>,
    pub(super) remote_end_point: Option<String>,
}

pub(super) fn login_query_value(query: &HashMap<String, String>, names: &[&str]) -> Option<String> {
    query.iter().find_map(|(key, value)| {
        names
            .iter()
            .any(|name| key.eq_ignore_ascii_case(name))
            .then(|| value.trim())
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    })
}

pub(super) fn stable_login_device_id(parts: &[Option<String>]) -> String {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};

    let mut hasher = DefaultHasher::new();
    "linlang-login-device".hash(&mut hasher);
    for value in parts.iter().flatten() {
        value.hash(&mut hasher);
    }
    format!("linlang-{:016x}", hasher.finish())
}

pub(super) fn stable_internal_device_id(value: &str) -> i64 {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};

    let mut hasher = DefaultHasher::new();
    value.hash(&mut hasher);
    (hasher.finish() & 0x7fff_ffff) as i64
}

pub(super) fn login_device_info(
    headers: &HeaderMap,
    query: &HashMap<String, String>,
    remote_end_point: Option<String>,
) -> LoginDeviceInfo {
    let auth = parse_emby_auth_headers(headers);
    let header_device_id = crate::middleware::auth::header_value(
        headers,
        &["X-Emby-Device-Id", "X-MediaBrowser-Device-Id"],
    );
    let header_device_name = crate::middleware::auth::header_value(
        headers,
        &["X-Emby-Device-Name", "X-MediaBrowser-Device-Name"],
    );
    let header_client =
        crate::middleware::auth::header_value(headers, &["X-Emby-Client", "X-MediaBrowser-Client"]);
    let header_version = crate::middleware::auth::header_value(
        headers,
        &["X-Emby-Client-Version", "X-MediaBrowser-Client-Version"],
    );
    let query_device_id = login_query_value(
        query,
        &["X-Emby-Device-Id", "X-MediaBrowser-Device-Id", "DeviceId"],
    );
    let query_device_name = login_query_value(
        query,
        &[
            "X-Emby-Device-Name",
            "X-MediaBrowser-Device-Name",
            "DeviceName",
        ],
    );
    let query_client =
        login_query_value(query, &["X-Emby-Client", "X-MediaBrowser-Client", "Client"]);
    let query_version = login_query_value(
        query,
        &[
            "X-Emby-Client-Version",
            "X-MediaBrowser-Client-Version",
            "Version",
        ],
    );

    let device_name = auth
        .device
        .filter(|v| !v.trim().is_empty())
        .or(header_device_name)
        .or(query_device_name);
    let client_name = auth
        .client
        .filter(|v| !v.trim().is_empty())
        .or(header_client)
        .or(query_client);
    let version = auth
        .version
        .filter(|v| !v.trim().is_empty())
        .or(header_version)
        .or(query_version);
    let device_id = auth
        .device_id
        .filter(|v| !v.trim().is_empty())
        .or(header_device_id)
        .or(query_device_id)
        .unwrap_or_else(|| {
            if client_name.is_some() || device_name.is_some() || version.is_some() {
                stable_login_device_id(&[
                    client_name.clone(),
                    device_name.clone(),
                    version.clone(),
                    remote_end_point.clone(),
                ])
            } else {
                "unknown".into()
            }
        });

    LoginDeviceInfo {
        device_id,
        device_name,
        client_name,
        version,
        remote_end_point,
    }
}

pub(super) async fn create_login_session(
    state: &ApiState,
    user: &emby_db::models::UserRow,
    device: LoginDeviceInfo,
) -> AppResult<(String, String, LoginDeviceInfo, i64)> {
    if device.device_id != "unknown" {
        let device_options = match device.remote_end_point.as_deref() {
            Some(ip) => json!({ "IpAddress": ip }),
            None => json!({}),
        };
        emby_db::repo::devices::upsert_activity(
            &state.db,
            &device.device_id,
            device.device_name.as_deref(),
            device.client_name.as_deref(),
            device.version.as_deref(),
            user.id,
            &user.name,
            &device_options,
        )
        .await?;
    }

    let existing_session = if device.device_id == "unknown" {
        None
    } else {
        emby_db::repo::sessions::get_active_by_user_and_device(
            &state.db,
            user.id,
            &device.device_id,
        )
        .await?
    };
    let session_id = existing_session
        .as_ref()
        .map(|session| session.id.clone())
        .unwrap_or_else(|| Uuid::new_v4().simple().to_string());
    let token = match existing_session {
        Some(session) => emby_db::repo::sessions::access_token_for_session(&state.db, &session.id)
            .await?
            .unwrap_or_else(|| Uuid::new_v4().simple().to_string()),
        None => Uuid::new_v4().simple().to_string(),
    };
    let internal_device_id =
        emby_db::repo::devices::internal_id_by_reported_id(&state.db, &device.device_id)
            .await?
            .unwrap_or_else(|| stable_internal_device_id(&device.device_id));

    emby_db::repo::sessions::upsert_with_access_token(
        &state.db,
        &session_id,
        Some(user.id),
        &device.device_id,
        device.device_name.as_deref(),
        device.client_name.as_deref(),
        device.version.as_deref(),
        device.version.as_deref(),
        device.remote_end_point.as_deref(),
        &json!({}),
        &token,
    )
    .await?;

    Ok((token, session_id, device, internal_device_id))
}

pub(super) fn login_session_info_json(
    state: &ApiState,
    row: &emby_db::models::UserRow,
    session_id: &str,
    internal_device_id: i64,
    device: &LoginDeviceInfo,
) -> Value {
    let device_name = device
        .device_name
        .clone()
        .or_else(|| device.client_name.clone())
        .unwrap_or_default();
    json!({
        "PlayState": {
            "CanSeek": false,
            "IsPaused": false,
            "IsMuted": false,
            "RepeatMode": "RepeatNone",
            "SleepTimerMode": "None",
            "SubtitleOffset": 0,
            "Shuffle": false,
            "PlaybackRate": 1
        },
        "AdditionalUsers": [],
        "RemoteEndPoint": device.remote_end_point.clone().unwrap_or_default(),
        "Protocol": "HTTP/1.1",
        "PlayableMediaTypes": [],
        "PlaylistIndex": 0,
        "PlaylistLength": 0,
        "Id": session_id,
        "ServerId": state.config.server_id.clone(),
        "UserId": row.id.simple().to_string(),
        "UserName": row.name,
        "Client": device.client_name.clone().unwrap_or_default(),
        "LastActivityDate": emby_date(chrono::Utc::now()),
        "DeviceName": device_name,
        "InternalDeviceId": internal_device_id,
        "DeviceId": device.device_id,
        "ApplicationVersion": device.version.clone().unwrap_or_default(),
        "SupportedCommands": [],
        "SupportsRemoteControl": false
    })
}

pub(super) async fn authentication_result_json(
    state: &ApiState,
    row: &emby_db::models::UserRow,
    token: &str,
    session_id: &str,
    internal_device_id: i64,
    device: &LoginDeviceInfo,
) -> AppResult<Value> {
    Ok(json!({
        "User": user_row_to_emby_json_with_state(state, row, true).await?,
        "SessionInfo": login_session_info_json(state, row, session_id, internal_device_id, device),
        "AccessToken": token,
        "ServerId": state.config.server_id.clone()
    }))
}

pub(super) async fn ensure_default_authentication_provider(
    state: &ApiState,
    user: &mut emby_db::models::UserRow,
    expected_auth_epoch: u64,
) -> AppResult<bool> {
    if !user.policy.is_object() {
        return Ok(false);
    }
    let provider_id = "Emby.Server.Implementations.Library.DefaultAuthenticationProvider";
    if user
        .policy
        .get("AuthenticationProviderId")
        .and_then(Value::as_str)
        .is_some_and(|value| value == provider_id)
    {
        return Ok(false);
    }
    let Some(updated_user) =
        emby_db::repo::users::ensure_authentication_provider_id(&state.db, user.id, provider_id)
            .await?
    else {
        if let Some(fresh_user) = emby_db::repo::users::get_by_id(&state.db, user.id).await? {
            *user = fresh_user;
        }
        return Ok(false);
    };
    *user = updated_user;
    state
        .cache_user_policy_if_current(user.id, user.policy.clone(), expected_auth_epoch)
        .await;
    Ok(true)
}

fn emit_authentication_failed_for_device(
    state: &ApiState,
    user_id: Option<Uuid>,
    user_name: &str,
    device: &LoginDeviceInfo,
) {
    state
        .inner
        .emit_webhook(emby_core::webhook::WebhookEvent::User {
            kind: emby_core::webhook::UserWebhookKind::AuthenticationFailed,
            user_id,
            user_name: user_name.to_string(),
            device_name: device.device_name.clone(),
            client_name: device.client_name.clone(),
            device_id: Some(device.device_id.clone()),
            remote_end_point: device.remote_end_point.clone(),
        });
}

fn emit_authentication_failed(
    state: &ApiState,
    user_id: Option<Uuid>,
    user_name: &str,
    headers: &HeaderMap,
    query: &HashMap<String, String>,
    remote_end_point: Option<String>,
) {
    let device = login_device_info(headers, query, remote_end_point);
    emit_authentication_failed_for_device(state, user_id, user_name, &device);
}

fn login_rate_limit_error(retry_after: std::time::Duration) -> AppError {
    let retry_after_secs = retry_after.as_secs().max(1);
    AppError::TooManyRequests {
        message: format!(
            "Too many failed login attempts. Please try again in {retry_after_secs} seconds."
        ),
        retry_after_secs,
    }
}

async fn resolve_login_client(
    state: &ApiState,
    headers: &HeaderMap,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
) -> (Option<String>, Option<IpAddr>) {
    let peer_ip = connect_info.map(|Extension(ConnectInfo(addr))| addr.ip());
    let (client_ip, is_lan) =
        crate::routes::access::resolve_client_network(state, headers, peer_ip).await;
    let remote_end_point = client_ip.map(|ip| ip.to_string());
    let rate_limit_ip = client_ip.filter(|_| !is_lan);
    (remote_end_point, rate_limit_ip)
}

#[allow(clippy::too_many_arguments)]
async fn verify_post_password_login_access(
    state: &ApiState,
    row: &emby_db::models::UserRow,
    device: &LoginDeviceInfo,
    rate_limit_ip: Option<IpAddr>,
    account_key: &str,
) -> AppResult<()> {
    if user_disabled(row) {
        if let Some(ip) = rate_limit_ip {
            state.login_rate_limiter.record_failure(ip, account_key);
        }
        emit_authentication_failed_for_device(state, Some(row.id), &row.name, device);
        return Err(AppError::Forbidden("User account is disabled".into()));
    }
    if crate::middleware::auth::device_is_disabled(state, &device.device_id).await? {
        if let Some(ip) = rate_limit_ip {
            state.login_rate_limiter.record_failure(ip, account_key);
        }
        emit_authentication_failed_for_device(state, Some(row.id), &row.name, device);
        return Err(AppError::Forbidden("This device has been disabled".into()));
    }
    if !user_policy_allows_device(&row.policy, &device.device_id) {
        if let Some(ip) = rate_limit_ip {
            state.login_rate_limiter.record_failure(ip, account_key);
        }
        emit_authentication_failed_for_device(state, Some(row.id), &row.name, device);
        return Err(AppError::PlainText {
            status: StatusCode::FORBIDDEN,
            message: DEVICE_ACCESS_DENIED_MESSAGE.into(),
        });
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn complete_user_authentication(
    state: &ApiState,
    row: emby_db::models::UserRow,
    headers: &HeaderMap,
    query: &HashMap<String, String>,
    remote_end_point: Option<String>,
    rate_limit_ip: Option<IpAddr>,
    account_key: &str,
    provided_pw: &str,
    invalid_password_message: &str,
) -> AppResult<Value> {
    let device = login_device_info(headers, query, remote_end_point);
    if user_disabled(&row) {
        if let Some(ip) = rate_limit_ip {
            state.login_rate_limiter.record_failure(ip, account_key);
        }
        emit_authentication_failed_for_device(state, Some(row.id), &row.name, &device);
        return Err(AppError::Forbidden("User account is disabled".into()));
    }

    let verified_password_hash = row.password_hash.clone();
    if !verify_password_off_thread(state, provided_pw, &verified_password_hash).await? {
        if let Some(ip) = rate_limit_ip {
            state.login_rate_limiter.record_failure(ip, account_key);
        }
        emit_authentication_failed_for_device(state, Some(row.id), &row.name, &device);
        return Err(AppError::Unauthorized(invalid_password_message.into()));
    }

    // Capture the authorization cache epoch BEFORE reloading the post-Argon2
    // UserRow so any concurrent policy/device/password invalidation suppresses
    // caching stale authorization state.
    let auth_epoch = state.auth_cache_epoch();
    let user_id = row.id;
    let previous_name = row.name;
    let Some(mut row) = emby_db::repo::users::get_by_id(&state.db, user_id).await? else {
        if let Some(ip) = rate_limit_ip {
            state.login_rate_limiter.record_failure(ip, account_key);
        }
        emit_authentication_failed_for_device(state, Some(user_id), &previous_name, &device);
        return Err(AppError::Unauthorized(invalid_password_message.into()));
    };
    if row.password_hash != verified_password_hash {
        if let Some(ip) = rate_limit_ip {
            state.login_rate_limiter.record_failure(ip, account_key);
        }
        emit_authentication_failed_for_device(state, Some(row.id), &row.name, &device);
        return Err(AppError::Unauthorized(invalid_password_message.into()));
    }

    // Re-validate user & device access strictly against the fresh post-Argon2 row.
    verify_post_password_login_access(state, &row, &device, rate_limit_ip, account_key).await?;

    let authentication_provider_updated =
        ensure_default_authentication_provider(state, &mut row, auth_epoch).await?;
    if authentication_provider_updated {
        verify_post_password_login_access(state, &row, &device, rate_limit_ip, account_key).await?;
    }

    if let Some(ip) = rate_limit_ip {
        state.login_rate_limiter.record_success(ip, account_key);
    }

    let (token, session_id, device, internal_device_id) =
        create_login_session(state, &row, device).await?;

    // If an admin invalidated user/device auth while the session row was being
    // written, re-check the live DB row and revoke the freshly created token if
    // access is no longer permitted.
    if state.auth_cache_epoch() != auth_epoch {
        let Some(fresh_row) = emby_db::repo::users::get_by_id(&state.db, row.id).await? else {
            let _ = emby_db::repo::sessions::logout_by_access_token(&state.db, &token).await;
            state.remove_cached_session(&token).await;
            return Err(AppError::Unauthorized(invalid_password_message.into()));
        };
        if fresh_row.password_hash != verified_password_hash {
            let _ = emby_db::repo::sessions::logout_by_access_token(&state.db, &token).await;
            state.remove_cached_session(&token).await;
            return Err(AppError::Unauthorized(invalid_password_message.into()));
        }
        if let Err(err) =
            verify_post_password_login_access(state, &fresh_row, &device, None, account_key).await
        {
            let _ = emby_db::repo::sessions::logout_by_access_token(&state.db, &token).await;
            state.remove_cached_session(&token).await;
            return Err(err);
        }
        row = fresh_row;
    } else {
        let is_admin = row
            .policy
            .get("IsAdministrator")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        state
            .cache_session_if_current(
                &token,
                emby_core::state::SessionCache {
                    session_id: session_id.clone(),
                    user_id: row.id,
                    user_name: Some(row.name.clone()),
                    device_id: device.device_id.clone(),
                    is_admin,
                    is_api_key: false,
                    client_name: device.client_name.clone(),
                    device_name: device.device_name.clone(),
                },
                auth_epoch,
            )
            .await;
    }

    emby_db::repo::users::touch_login(&state.db, row.id).await?;
    activity::record_user_authenticated(
        state,
        row.id,
        &row.name,
        device.device_name.as_deref(),
        device.client_name.as_deref(),
        device.remote_end_point.as_deref(),
    )
    .await?;
    state
        .inner
        .emit_webhook(emby_core::webhook::WebhookEvent::User {
            kind: emby_core::webhook::UserWebhookKind::Authenticated,
            user_id: Some(row.id),
            user_name: row.name.clone(),
            device_name: device.device_name.clone(),
            client_name: device.client_name.clone(),
            device_id: Some(device.device_id.clone()),
            remote_end_point: device.remote_end_point.clone(),
        });
    // Emby records the login first, then exposes the one-time default
    // authentication-provider update as a policy change.
    if authentication_provider_updated {
        activity::record_user_policy_updated(state, row.id, &row.name).await?;
        emit_user_change(
            state,
            UserWebhookKind::PolicyUpdated,
            row.id,
            row.name.clone(),
        );
    }

    authentication_result_json(
        state,
        &row,
        &token,
        &session_id,
        internal_device_id,
        &device,
    )
    .await
}

pub(super) async fn authenticate_by_name(
    State(state): State<ApiState>,
    headers: HeaderMap,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    Query(query): Query<HashMap<String, String>>,
    Json(body): Json<AuthenticateUserByName>,
) -> AppResult<impl IntoResponse> {
    let username = body.username.as_deref().unwrap_or("").trim().to_string();
    if username.is_empty() {
        return Err(AppError::ValidationError("Username is required".into()));
    }

    let (remote_end_point, rate_limit_ip) =
        resolve_login_client(&state, &headers, connect_info).await;
    let account_key = username.to_lowercase();
    if let Some(ip) = rate_limit_ip
        && let Err(retry_after) = state.login_rate_limiter.check(ip, &account_key)
    {
        return Err(login_rate_limit_error(retry_after));
    }

    let provided_pw = body
        .pw
        .as_deref()
        .or(body.password.as_deref())
        .unwrap_or("");
    let Some(row) = emby_db::repo::users::get_by_name(&state.db, &username).await? else {
        // Equalize timing with an existing-user Argon2 check so callers cannot
        // distinguish unknown usernames from wrong passwords by latency.
        let _ = verify_password_off_thread(&state, provided_pw, dummy_password_hash()).await;
        if let Some(ip) = rate_limit_ip {
            state.login_rate_limiter.record_failure(ip, &account_key);
        }
        emit_authentication_failed(&state, None, &username, &headers, &query, remote_end_point);
        return Err(AppError::Unauthorized(
            "Invalid username or password".into(),
        ));
    };

    let result = complete_user_authentication(
        &state,
        row,
        &headers,
        &query,
        remote_end_point,
        rate_limit_ip,
        &account_key,
        provided_pw,
        "Invalid username or password",
    )
    .await?;
    Ok(Json(result))
}

pub(super) async fn logout(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
) -> AppResult<impl IntoResponse> {
    emby_db::repo::sessions::logout_by_access_token(&state.db, &auth.token).await?;
    state.remove_cached_session(&auth.token).await;
    Ok(StatusCode::NO_CONTENT)
}

/// POST /Users/{user_id}/Authenticate — 通过 user_id 认证（与 AuthenticateByName 等价）
pub(super) async fn authenticate_user_by_id(
    State(state): State<ApiState>,
    headers: HeaderMap,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    Query(query): Query<HashMap<String, String>>,
    Path(user_id): Path<String>,
    Json(body): Json<AuthenticateUserByName>,
) -> AppResult<impl IntoResponse> {
    let uid = parse_user_uuid(&user_id)?;
    let (remote_end_point, rate_limit_ip) =
        resolve_login_client(&state, &headers, connect_info).await;
    let fallback_account_key = uid.simple().to_string();
    if let Some(ip) = rate_limit_ip
        && let Err(retry_after) = state.login_rate_limiter.check(ip, &fallback_account_key)
    {
        return Err(login_rate_limit_error(retry_after));
    }

    let Some(row) = emby_db::repo::users::get_by_id(&state.db, uid).await? else {
        if let Some(ip) = rate_limit_ip {
            state
                .login_rate_limiter
                .record_failure(ip, &fallback_account_key);
        }
        emit_authentication_failed(&state, None, &user_id, &headers, &query, remote_end_point);
        return Err(AppError::NotFound(format!("User {user_id} not found")));
    };

    // Share the exact same per-account limiter bucket with `/Users/AuthenticateByName`
    // so alternating endpoints cannot double the brute-force allowance.
    let account_key = row.name.to_lowercase();
    if let Some(ip) = rate_limit_ip
        && let Err(retry_after) = state.login_rate_limiter.check(ip, &account_key)
    {
        return Err(login_rate_limit_error(retry_after));
    }

    let provided_pw = body
        .pw
        .as_deref()
        .or(body.password.as_deref())
        .unwrap_or("");
    let result = complete_user_authentication(
        &state,
        row,
        &headers,
        &query,
        remote_end_point,
        rate_limit_ip,
        &account_key,
        provided_pw,
        "Invalid password",
    )
    .await?;
    Ok(Json(result))
}
