use super::*;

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

pub(super) fn login_header_value(headers: &HeaderMap, names: &[&str]) -> Option<String> {
    names.iter().find_map(|name| {
        headers
            .get(*name)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|v| !v.is_empty())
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
) -> LoginDeviceInfo {
    let auth = parse_emby_auth_headers(headers);
    let header_device_id =
        login_header_value(headers, &["X-Emby-Device-Id", "X-MediaBrowser-Device-Id"]);
    let header_device_name = login_header_value(
        headers,
        &["X-Emby-Device-Name", "X-MediaBrowser-Device-Name"],
    );
    let header_client = login_header_value(headers, &["X-Emby-Client", "X-MediaBrowser-Client"]);
    let header_version = login_header_value(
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
    let remote_end_point = headers
        .get("X-Forwarded-For")
        .or_else(|| headers.get("X-Real-IP"))
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(',').next())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string);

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
    headers: &HeaderMap,
    query: &HashMap<String, String>,
) -> AppResult<(String, String, LoginDeviceInfo, i64)> {
    let device = login_device_info(headers, query);
    if crate::middleware::auth::device_is_disabled(state, &device.device_id).await? {
        return Err(AppError::Forbidden("This device has been disabled".into()));
    }
    if !user_policy_allows_device(&user.policy, &device.device_id) {
        return Err(AppError::PlainText {
            status: StatusCode::FORBIDDEN,
            message: DEVICE_ACCESS_DENIED_MESSAGE.into(),
        });
    }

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
) -> AppResult<bool> {
    let Some(policy) = user.policy.as_object_mut() else {
        return Ok(false);
    };
    let provider_id = "Emby.Server.Implementations.Library.DefaultAuthenticationProvider";
    if policy
        .get("AuthenticationProviderId")
        .and_then(Value::as_str)
        .is_some_and(|value| value == provider_id)
    {
        return Ok(false);
    }
    policy.insert(
        "AuthenticationProviderId".into(),
        Value::String(provider_id.into()),
    );
    emby_db::repo::users::update_policy(&state.db, user.id, &user.policy).await?;
    state.cache_user_policy(user.id, user.policy.clone()).await;
    Ok(true)
}

fn emit_authentication_failed(
    state: &ApiState,
    user_id: Option<Uuid>,
    user_name: &str,
    headers: &HeaderMap,
    query: &HashMap<String, String>,
) {
    let device = login_device_info(headers, query);
    state
        .inner
        .emit_webhook(emby_core::webhook::WebhookEvent::User {
            kind: emby_core::webhook::UserWebhookKind::AuthenticationFailed,
            user_id,
            user_name: user_name.to_string(),
            device_name: device.device_name,
            client_name: device.client_name,
            device_id: Some(device.device_id),
            remote_end_point: device.remote_end_point,
        });
}

pub(super) async fn authenticate_by_name(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
    Json(body): Json<AuthenticateUserByName>,
) -> AppResult<impl IntoResponse> {
    let username = body.username.as_deref().unwrap_or("").trim().to_string();
    if username.is_empty() {
        return Err(AppError::ValidationError("Username is required".into()));
    }

    let Some(mut row) = emby_db::repo::users::get_by_name(&state.db, &username).await? else {
        emit_authentication_failed(&state, None, &username, &headers, &query);
        return Err(AppError::Unauthorized(
            "Invalid username or password".into(),
        ));
    };

    if user_disabled(&row) {
        emit_authentication_failed(&state, Some(row.id), &row.name, &headers, &query);
        return Err(AppError::Forbidden("User account is disabled".into()));
    }

    // Try pw first, then password field
    let provided_pw = body
        .pw
        .as_deref()
        .or(body.password.as_deref())
        .unwrap_or("");

    if !verify_password_off_thread(&state, provided_pw, &row.password_hash).await? {
        emit_authentication_failed(&state, Some(row.id), &row.name, &headers, &query);
        return Err(AppError::Unauthorized(
            "Invalid username or password".into(),
        ));
    }

    let authentication_provider_updated =
        ensure_default_authentication_provider(&state, &mut row).await?;

    let (token, session_id, device, internal_device_id) =
        create_login_session(&state, &row, &headers, &query).await?;

    // Cache session
    let is_admin = row
        .policy
        .get("IsAdministrator")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    state
        .cache_session(
            token.clone(),
            emby_core::state::SessionCache {
                session_id: session_id.clone(),
                user_id: row.id,
                device_id: device.device_id.clone(),
                is_admin,
                is_api_key: false,
                client_name: device.client_name.clone(),
                device_name: device.device_name.clone(),
            },
        )
        .await;

    // Touch login timestamp
    emby_db::repo::users::touch_login(&state.db, row.id).await?;
    activity::record_user_authenticated(
        &state,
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
        activity::record_user_policy_updated(&state, row.id, &row.name).await?;
        state
            .inner
            .emit_webhook(emby_core::webhook::WebhookEvent::User {
                kind: emby_core::webhook::UserWebhookKind::PolicyUpdated,
                user_id: Some(row.id),
                user_name: row.name.clone(),
                device_name: None,
                client_name: None,
                device_id: None,
                remote_end_point: None,
            });
    }

    Ok(Json(
        authentication_result_json(
            &state,
            &row,
            &token,
            &session_id,
            internal_device_id,
            &device,
        )
        .await?,
    ))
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
    Query(query): Query<HashMap<String, String>>,
    Path(user_id): Path<String>,
    Json(body): Json<AuthenticateUserByName>,
) -> AppResult<impl IntoResponse> {
    // 找到用户名再走 AuthenticateByName 逻辑
    let uid = Uuid::parse_str(&user_id)
        .map_err(|_| AppError::ValidationError("Invalid user ID".into()))?;
    let Some(mut row) = emby_db::repo::users::get_by_id(&state.db, uid).await? else {
        emit_authentication_failed(&state, Some(uid), &user_id, &headers, &query);
        return Err(AppError::NotFound(format!("User {user_id} not found")));
    };
    if user_disabled(&row) {
        emit_authentication_failed(&state, Some(row.id), &row.name, &headers, &query);
        return Err(AppError::Forbidden("User account is disabled".into()));
    }

    let provided_pw = body
        .pw
        .as_deref()
        .or(body.password.as_deref())
        .unwrap_or("");
    if !verify_password_off_thread(&state, provided_pw, &row.password_hash).await? {
        emit_authentication_failed(&state, Some(row.id), &row.name, &headers, &query);
        return Err(AppError::Unauthorized("Invalid password".into()));
    }

    let authentication_provider_updated =
        ensure_default_authentication_provider(&state, &mut row).await?;

    let (token, session_id, device, internal_device_id) =
        create_login_session(&state, &row, &headers, &query).await?;

    let is_admin = row
        .policy
        .get("IsAdministrator")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    state
        .cache_session(
            token.clone(),
            emby_core::state::SessionCache {
                session_id: session_id.clone(),
                user_id: row.id,
                device_id: device.device_id.clone(),
                is_admin,
                is_api_key: false,
                client_name: device.client_name.clone(),
                device_name: device.device_name.clone(),
            },
        )
        .await;
    emby_db::repo::users::touch_login(&state.db, row.id).await?;
    activity::record_user_authenticated(
        &state,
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
    // Keep the legacy login endpoint's activity chronology identical to the
    // primary authentication endpoint and to Emby.
    if authentication_provider_updated {
        activity::record_user_policy_updated(&state, row.id, &row.name).await?;
        state
            .inner
            .emit_webhook(emby_core::webhook::WebhookEvent::User {
                kind: emby_core::webhook::UserWebhookKind::PolicyUpdated,
                user_id: Some(row.id),
                user_name: row.name.clone(),
                device_name: None,
                client_name: None,
                device_id: None,
                remote_end_point: None,
            });
    }

    Ok(Json(
        authentication_result_json(
            &state,
            &row,
            &token,
            &session_id,
            internal_device_id,
            &device,
        )
        .await?,
    ))
}
