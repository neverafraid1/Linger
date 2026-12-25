use super::*;
use crate::routes::access::require_admin;
use crate::routes::ensure_json_object;
use crate::routes::system::require_server_feature;
use axum::extract::ConnectInfo;
use std::net::{IpAddr, SocketAddr};

async fn global_subtitle_mode(state: &ApiState) -> String {
    state
        .runtime_config
        .read()
        .await
        .playback_track_preferences
        .subtitle_mode
        .clone()
}

struct SubtitleOverrideContext {
    prev_effective_mode: String,
    prev_custom: bool,
    incoming_explicit_custom: Option<bool>,
    incoming_subtitle_mode: Option<String>,
}

fn extract_subtitle_override_context(
    existing: &Value,
    incoming: &Value,
    global_mode: &str,
) -> SubtitleOverrideContext {
    let prev_effective_mode =
        emby_app::user_helpers::resolve_effective_subtitle_mode(existing, global_mode);
    let prev_custom = emby_app::user_helpers::has_explicit_custom_subtitle_mode(existing);
    let incoming_explicit_custom = match incoming.get("LinlangCustomSubtitleMode") {
        Some(Value::Bool(explicit)) => Some(*explicit),
        Some(Value::Null) => Some(false),
        _ => None,
    };
    let incoming_subtitle_mode = incoming
        .get("SubtitleMode")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|mode| !mode.is_empty())
        .map(emby_core::state::sanitize_subtitle_mode);
    SubtitleOverrideContext {
        prev_effective_mode,
        prev_custom,
        incoming_explicit_custom,
        incoming_subtitle_mode,
    }
}

fn apply_custom_subtitle_mode_marker(
    obj: &mut serde_json::Map<String, Value>,
    ctx: &SubtitleOverrideContext,
) {
    let custom = match ctx.incoming_explicit_custom {
        Some(explicit) => explicit,
        None => {
            ctx.prev_custom
                || ctx
                    .incoming_subtitle_mode
                    .as_deref()
                    .is_some_and(|mode| !ctx.prev_effective_mode.eq_ignore_ascii_case(mode))
        }
    };
    if custom {
        obj.insert("LinlangCustomSubtitleMode".into(), Value::Bool(true));
    } else {
        obj.remove("LinlangCustomSubtitleMode");
        obj.remove("SubtitleMode");
    }
}

fn merge_user_configuration_with_subtitle_override(
    existing: &Value,
    incoming: &Value,
    global_mode: &str,
) -> Value {
    let ctx = extract_subtitle_override_context(existing, incoming, global_mode);
    let mut merged = preserve_private_user_configuration(existing, incoming);
    if let Some(obj) = merged.as_object_mut() {
        apply_custom_subtitle_mode_marker(obj, &ctx);
    }
    merged
}

pub(super) async fn get_public_users(
    State(state): State<ApiState>,
) -> AppResult<impl IntoResponse> {
    let rows = emby_db::repo::users::get_public(&state.db).await?;
    let items = user_rows_to_emby_json(&state, &rows, false).await?;
    Ok(Json(items))
}

pub(super) async fn get_users(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
) -> AppResult<impl IntoResponse> {
    require_server_feature(&state, &auth, "ManageServer").await?;
    let rows = emby_db::repo::users::get_all(&state.db).await?;
    let items = user_rows_to_emby_json(&state, &rows, true).await?;
    Ok(Json(items))
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
pub(super) struct UserQueryParams {
    pub(super) item_id: Option<String>,
    #[serde(deserialize_with = "crate::query::empty_i32_as_none")]
    pub(super) start_index: Option<i32>,
    #[serde(deserialize_with = "crate::query::empty_i32_as_none")]
    pub(super) limit: Option<i32>,
    pub(super) is_hidden: Option<bool>,
    pub(super) is_disabled: Option<bool>,
    pub(super) name_starts_with_or_greater: Option<String>,
    pub(super) sort_order: Option<String>,
}

pub(super) fn user_hidden(row: &emby_db::models::UserRow) -> bool {
    row.policy
        .get("IsHidden")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

pub(super) use crate::middleware::auth::user_is_disabled as user_disabled;

pub(super) fn filter_user_rows(
    mut rows: Vec<emby_db::models::UserRow>,
    q: &UserQueryParams,
) -> Vec<emby_db::models::UserRow> {
    if let Some(hidden) = q.is_hidden {
        rows.retain(|row| user_hidden(row) == hidden);
    }
    if let Some(disabled) = q.is_disabled {
        rows.retain(|row| user_disabled(row) == disabled);
    }
    if let Some(prefix) = q
        .name_starts_with_or_greater
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_ascii_lowercase)
    {
        rows.retain(|row| {
            let name = row.name.to_ascii_lowercase();
            name.as_str() >= prefix.as_str()
        });
    }
    let descending =
        emby_db::repo::items::SortDirection::parse_first(q.sort_order.as_deref()).is_descending();
    rows.sort_by(|left, right| {
        let ordering = left
            .name
            .to_ascii_lowercase()
            .cmp(&right.name.to_ascii_lowercase());
        if descending {
            ordering.reverse()
        } else {
            ordering
        }
    });
    rows
}

pub(super) fn page_user_rows<T: Clone>(items: &[T], q: &UserQueryParams) -> Vec<T> {
    let start = q.start_index.unwrap_or(0).max(0) as usize;
    let limit = q
        .limit
        .unwrap_or((items.len().saturating_sub(start)) as i32);
    let limit = limit.max(0) as usize;
    items.iter().skip(start).take(limit).cloned().collect()
}

pub(super) async fn query_users(
    State(state): State<ApiState>,
    Extension(user): Extension<AuthenticatedUser>,
    Query(params): Query<UserQueryParams>,
) -> AppResult<impl IntoResponse> {
    require_server_feature(&state, &user, "ManageServer").await?;
    let rows = filter_user_rows(emby_db::repo::users::get_all(&state.db).await?, &params);
    let total = rows.len();
    let rows = page_user_rows(&rows, &params);
    let items = user_rows_to_emby_json(&state, &rows, true).await?;
    Ok(Json(json!({
        "Items": items,
        "TotalRecordCount": total
    })))
}

pub(super) async fn get_user_item_access(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(params): Query<UserQueryParams>,
) -> AppResult<axum::response::Response> {
    let item_id = params.item_id.ok_or_else(|| AppError::PlainText {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: "Object reference not set to an instance of an object.".into(),
    })?;
    if !is_well_formed_media_id(&item_id) {
        return Err(AppError::PlainText {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: "Unrecognized Guid format.".into(),
        });
    }
    let resolved_item_id = parse_media_id(&item_id).ok_or_else(|| AppError::PlainText {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: "Object reference not set to an instance of an object.".into(),
    })?;
    if emby_db::repo::items::get_by_id(&state.db, resolved_item_id)
        .await?
        .is_none()
    {
        return Err(AppError::PlainText {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: "Object reference not set to an instance of an object.".into(),
        });
    }
    if auth.user_id.is_nil() {
        return Err(AppError::PlainText {
            status: StatusCode::BAD_REQUEST,
            message: "Value cannot be null. (Parameter 'user')".into(),
        });
    }

    // Plain video-library media cannot carry Emby's per-item share grants.
    // The reference server rejects the read even for an administrator session;
    // success requires a separately provisioned shared-media fixture.
    Err(AppError::PlainText {
        status: StatusCode::FORBIDDEN,
        message: "您没有被授予管理此内容的访问权限。请要求您的服务器管理员授予您适当的访问权限。"
            .into(),
    })
}

pub(super) async fn get_user_prefixes(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(params): Query<UserQueryParams>,
) -> AppResult<impl IntoResponse> {
    require_server_feature(&state, &auth, "ManageServer").await?;
    let rows = filter_user_rows(emby_db::repo::users::get_all(&state.db).await?, &params);
    let mut prefixes: Vec<Value> = rows
        .iter()
        .filter_map(|row| user_prefix(&row.name))
        .map(|prefix| json!({ "Name": prefix, "Id": prefix }))
        .collect();
    prefixes.sort_by(|left, right| {
        left.get("Name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .cmp(
                right
                    .get("Name")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
            )
    });
    prefixes.dedup_by(|left, right| left.get("Name") == right.get("Name"));
    Ok(Json(prefixes))
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
pub(super) struct ForgotPasswordBody {
    pub(super) entered_username: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
pub(super) struct ForgotPasswordPinBody {
    pub(super) pin: Option<String>,
}

#[derive(Serialize, Deserialize, Default)]
#[serde(rename_all = "PascalCase")]
pub(super) struct StoredPasswordResetPin {
    pub(super) pin: String,
    pub(super) user_ids: Vec<String>,
    pub(super) expiration_date: String,
    #[serde(default)]
    pub(super) failed_attempts: u8,
}

// Exceeds a single IP's 5-attempt lockout threshold (`LOGIN_ACCOUNT_MAX_FAILURES`)
// so one brute-forcing remote IP receives `429 Too Many Requests` without burning
// the legitimate user's active `passwordreset.txt` PIN file, while still bounding
// distributed multi-IP guesses against the 6-digit PIN.
pub(super) const PASSWORD_RESET_MAX_ATTEMPTS: u8 = 10;
const FORGOT_PASSWORD_RATE_LIMIT_BUCKET: &str = "forgot-password-pin";

fn forgot_password_rate_limit_error(retry_after: std::time::Duration) -> AppError {
    let retry_after_secs = retry_after.as_secs().max(1);
    AppError::TooManyRequests {
        message: format!(
            "Too many password reset attempts. Please try again in {retry_after_secs} seconds."
        ),
        retry_after_secs,
    }
}

async fn resolve_password_reset_rate_limit_ip(
    state: &ApiState,
    headers: &HeaderMap,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
) -> Option<IpAddr> {
    let peer_ip = connect_info.map(|Extension(ConnectInfo(addr))| addr.ip());
    let (client_ip, is_lan) =
        crate::routes::access::resolve_client_network(state, headers, peer_ip).await;
    client_ip.filter(|_| !is_lan)
}

async fn hash_password_off_thread(state: &ApiState, password: &str) -> AppResult<String> {
    if password.is_empty() {
        return Ok(String::new());
    }
    let permit = state.acquire_password_verification_permit().await?;
    let password = password.to_owned();
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        password_hash_for(&password)
    })
    .await
    .map_err(|error| AppError::InternalError(format!("Password hashing task failed: {error}")))?
}

async fn revoke_user_sessions(
    state: &ApiState,
    user_id: Uuid,
    keep_session_id: Option<&str>,
) -> AppResult<()> {
    let revoked =
        emby_db::repo::sessions::revoke_for_user_except(&state.db, user_id, keep_session_id)
            .await?;
    let mut revoked_session_ids = Vec::with_capacity(revoked.len());
    for (session_id, token) in revoked {
        if let Some(token) = token {
            state.remove_cached_session(&token).await;
        }
        if !revoked_session_ids.contains(&session_id) {
            revoked_session_ids.push(session_id);
        }
    }
    if !revoked_session_ids.is_empty() {
        state
            .evict_cached_sessions_by_ids(&revoked_session_ids)
            .await;
    }
    let extra_tokens: Vec<String> = state
        .sessions
        .iter()
        .filter(|entry| {
            let cached = entry.value();
            cached.user_id == user_id
                && !cached.is_api_key
                && !keep_session_id.is_some_and(|keep| cached.session_id == keep)
        })
        .map(|entry| entry.key().clone())
        .collect();
    for token in extra_tokens {
        state.remove_cached_session(&token).await;
    }
    state.ws_connections.retain(|sid, conn| {
        conn.user_id != user_id
            || keep_session_id.is_some_and(|keep| {
                sid == keep
                    || sid.starts_with(&format!("{keep}:"))
                    || sid.starts_with(&format!("log-stream:{keep}:"))
            })
    });
    state.invalidate_active_sessions_snapshot();
    Ok(())
}

pub(super) fn password_reset_expiration(
    stored: &StoredPasswordResetPin,
) -> Option<chrono::DateTime<chrono::Utc>> {
    chrono::DateTime::parse_from_rfc3339(&stored.expiration_date)
        .map(|date| date.with_timezone(&chrono::Utc))
        .ok()
}

pub(super) fn password_reset_pin_matches(expected: &str, entered: &str) -> bool {
    if expected.len() != entered.len() {
        return false;
    }
    expected
        .as_bytes()
        .iter()
        .zip(entered.as_bytes())
        .fold(0_u8, |difference, (left, right)| {
            difference | (left ^ right)
        })
        == 0
}

pub(super) async fn forgot_password(
    State(state): State<ApiState>,
    headers: HeaderMap,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    Json(body): Json<ForgotPasswordBody>,
) -> AppResult<impl IntoResponse> {
    let rate_limit_ip = resolve_password_reset_rate_limit_ip(&state, &headers, connect_info).await;
    if let Some(ip) = rate_limit_ip {
        if let Err(retry_after) = state
            .login_rate_limiter
            .check(ip, FORGOT_PASSWORD_RATE_LIMIT_BUCKET)
        {
            return Err(forgot_password_rate_limit_error(retry_after));
        }
        state
            .login_rate_limiter
            .record_failure(ip, FORGOT_PASSWORD_RATE_LIMIT_BUCKET);
    }

    let username = body
        .entered_username
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty());
    let mut user_ids = Vec::new();
    if let Some(username) = username
        && let Some(user) = emby_db::repo::users::get_by_name(&state.db, username).await?
    {
        user_ids.push(user.id.to_string());
    }

    // Do not reveal whether a supplied account exists. Unknown accounts get
    // the same public response, but cannot create a reset credential.
    let fake_expiration = chrono::Utc::now() + chrono::Duration::minutes(10);
    if user_ids.is_empty() {
        return Ok(Json(json!({
            "Action": "PinCode",
            "PinFile": "passwordreset.txt",
            "PinExpirationDate": emby_date(fake_expiration)
        })));
    }

    let now = chrono::Utc::now();
    let mut stored_pin: Option<StoredPasswordResetPin> = None;
    emby_db::repo::users::update_password_reset_pin_state(&state.db, |existing| {
        let active = existing
            .and_then(|raw| serde_json::from_str::<StoredPasswordResetPin>(&raw).ok())
            .filter(|stored| {
                stored.user_ids == user_ids
                    && stored.failed_attempts < PASSWORD_RESET_MAX_ATTEMPTS
                    && password_reset_expiration(stored).is_some_and(|expires| expires > now)
            });
        let stored = active.unwrap_or_else(|| {
            let expiration = now + chrono::Duration::minutes(10);
            StoredPasswordResetPin {
                pin: generate_password_reset_pin(),
                user_ids,
                expiration_date: expiration.to_rfc3339(),
                failed_attempts: 0,
            }
        });
        let encoded = serde_json::to_string(&stored)
            .map_err(|e| AppError::InternalError(format!("Password reset state failed: {e}")))?;
        stored_pin = Some(stored);
        Ok(encoded)
    })
    .await?;
    let stored =
        stored_pin.ok_or_else(|| AppError::InternalError("Password reset state missing".into()))?;

    let pin = &stored.pin;
    let expiration = password_reset_expiration(&stored).unwrap_or(fake_expiration);

    let pin_file = state.config.data_dir.join("passwordreset.txt");
    if let Some(parent) = pin_file.parent() {
        tokio::fs::create_dir_all(parent).await.map_err(|e| {
            AppError::InternalError(format!("Create password reset dir failed: {e}"))
        })?;
    }
    let contents = format!(
        "Linlang password reset PIN: {pin}\nExpires: {}\n",
        emby_date(expiration)
    );
    tokio::fs::write(&pin_file, contents)
        .await
        .map_err(|e| AppError::InternalError(format!("Write password reset PIN failed: {e}")))?;

    Ok(Json(json!({
        "Action": "PinCode",
        "PinFile": "passwordreset.txt",
        "PinExpirationDate": emby_date(expiration)
    })))
}

pub(super) async fn redeem_forgot_password_pin(
    State(state): State<ApiState>,
    headers: HeaderMap,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    Json(body): Json<ForgotPasswordPinBody>,
) -> AppResult<impl IntoResponse> {
    let rate_limit_ip = resolve_password_reset_rate_limit_ip(&state, &headers, connect_info).await;
    if let Some(ip) = rate_limit_ip
        && let Err(retry_after) = state
            .login_rate_limiter
            .check(ip, FORGOT_PASSWORD_RATE_LIMIT_BUCKET)
    {
        return Err(forgot_password_rate_limit_error(retry_after));
    }

    let entered_pin = body.pin.as_deref().map(str::trim).unwrap_or_default();
    let mut reset_user_ids: Vec<Uuid> = Vec::new();
    let result = emby_db::repo::users::redeem_password_reset_pin_state(&state.db, |raw| {
        let mut stored: StoredPasswordResetPin = match serde_json::from_str(&raw) {
            Ok(stored) => stored,
            Err(_) => return Ok(emby_db::repo::users::PasswordResetRedeemDecision::InvalidDelete),
        };
        let expired =
            password_reset_expiration(&stored).is_none_or(|expires| expires <= chrono::Utc::now());
        if entered_pin.is_empty()
            || !password_reset_pin_matches(&stored.pin, entered_pin)
            || expired
        {
            stored.failed_attempts = stored.failed_attempts.saturating_add(1);
            if expired || stored.failed_attempts >= PASSWORD_RESET_MAX_ATTEMPTS {
                return Ok(emby_db::repo::users::PasswordResetRedeemDecision::InvalidDelete);
            }
            let encoded = serde_json::to_string(&stored).map_err(|error| {
                AppError::InternalError(format!("Password reset state failed: {error}"))
            })?;
            return Ok(emby_db::repo::users::PasswordResetRedeemDecision::FailedUpdate(encoded));
        }
        let target_ids: Vec<Uuid> = stored
            .user_ids
            .iter()
            .filter_map(|id| Uuid::parse_str(id).ok())
            .collect();
        reset_user_ids = target_ids.clone();
        Ok(emby_db::repo::users::PasswordResetRedeemDecision::ClearPasswords(target_ids))
    })
    .await?;

    match result {
        emby_db::repo::users::PasswordResetRedeemResult::NoActivePin
        | emby_db::repo::users::PasswordResetRedeemResult::FailedAttemptRecorded => {
            if let Some(ip) = rate_limit_ip {
                state
                    .login_rate_limiter
                    .record_failure(ip, FORGOT_PASSWORD_RATE_LIMIT_BUCKET);
            }
            Ok(Json(json!({ "Success": false, "UsersReset": [] })))
        }
        emby_db::repo::users::PasswordResetRedeemResult::DeletedInvalidOrExhausted => {
            if let Some(ip) = rate_limit_ip {
                state
                    .login_rate_limiter
                    .record_failure(ip, FORGOT_PASSWORD_RATE_LIMIT_BUCKET);
            }
            remove_password_reset_file(&state).await;
            Ok(Json(json!({ "Success": false, "UsersReset": [] })))
        }
        emby_db::repo::users::PasswordResetRedeemResult::ResetUsers(users_reset) => {
            if let Some(ip) = rate_limit_ip {
                state
                    .login_rate_limiter
                    .record_success(ip, FORGOT_PASSWORD_RATE_LIMIT_BUCKET);
            }
            for user_id in reset_user_ids {
                revoke_user_sessions(&state, user_id, None).await?;
                evict_cached_user_sessions(&state, user_id).await;
            }
            remove_password_reset_file(&state).await;
            Ok(Json(json!({
                "Success": true,
                "UsersReset": users_reset
            })))
        }
    }
}

pub(super) async fn remove_password_reset_file(state: &ApiState) {
    let path = state.config.data_dir.join("passwordreset.txt");
    if let Err(error) = tokio::fs::remove_file(&path).await
        && error.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(path = %path.display(), %error, "Failed to delete password reset file");
    }
}

pub(super) async fn get_user(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(user_id): Path<String>,
) -> AppResult<impl IntoResponse> {
    let uid = parse_user_uuid(&user_id)?;
    require_user_scope(&auth, uid, "access")?;
    let row = emby_db::repo::users::get_by_id(&state.db, uid)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("User {user_id} not found")))?;
    let user = user_row_to_emby_json_with_state(&state, &row, true).await?;
    Ok(Json(user))
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
pub(super) struct UpdateUserBody {
    pub(super) name: Option<String>,
    pub(super) configuration: Option<Value>,
}

pub(super) async fn update_user(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(user_id): Path<String>,
    Json(body): Json<UpdateUserBody>,
) -> AppResult<impl IntoResponse> {
    let uid = parse_user_uuid(&user_id)?;
    if !auth.is_admin && auth.user_id != uid {
        return Err(AppError::Forbidden("Cannot update another user".into()));
    }
    let configuration = body.configuration.ok_or_else(|| AppError::PlainText {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: "Object reference not set to an instance of an object.".into(),
    })?;
    let new_name = match body.name {
        Some(name) => {
            let name = name.trim().to_string();
            if name.is_empty() {
                return Err(AppError::ValidationError("Name is required".into()));
            }
            if emby_db::repo::users::get_by_name(&state.db, &name)
                .await?
                .is_some_and(|user| user.id != uid)
            {
                return Err(AppError::ValidationError(format!(
                    "User '{name}' already exists"
                )));
            }
            Some(name)
        }
        None => None,
    };
    let global_mode = global_subtitle_mode(&state).await;
    let updated = emby_db::repo::users::update_name_and_configuration_with(
        &state.db,
        uid,
        new_name.as_deref(),
        |existing| {
            *existing = merge_user_configuration_with_subtitle_override(
                existing,
                &configuration,
                &global_mode,
            );
        },
    )
    .await?;
    if !updated {
        return Err(AppError::NotFound(format!("User {user_id} not found")));
    }
    state.invalidate_user_media_read_cache(uid).await;
    if let Some(ref name) = new_name {
        state.refresh_cached_user_name(uid, name).await;
    }
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn delete_user(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(user_id): Path<String>,
) -> AppResult<impl IntoResponse> {
    require_admin(&auth)?;
    let uid = parse_user_uuid(&user_id)?;
    if !auth.user_id.is_nil() && auth.user_id == uid {
        return Err(AppError::ValidationError(
            "Cannot delete the current user".into(),
        ));
    }
    let row = emby_db::repo::users::get_by_id(&state.db, uid)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("User {user_id} not found")))?;
    let removed_images = match emby_db::repo::users::delete_guarded(&state.db, uid).await? {
        emby_db::repo::users::DeleteUserResult::Deleted(images) => images,
        emby_db::repo::users::DeleteUserResult::NotFound => {
            return Err(AppError::NotFound(format!("User {user_id} not found")));
        }
        emby_db::repo::users::DeleteUserResult::LastActiveAdmin => {
            return Err(AppError::ValidationError(
                "There must be at least one active administrator".into(),
            ));
        }
    };
    activity::record_user_deleted(&state, row.id, &row.name).await?;
    crate::routes::images::remove_unreferenced_image_paths(&state, &removed_images).await;
    evict_cached_user_sessions(&state, uid).await;
    if let Err(error) = state.webhooks.reload(&state.inner).await {
        tracing::warn!(%error, "Failed to reload webhook cache after user deletion");
    }
    state.scrobble.cleanup_user(uid);
    if let Err(error) = state.scrobble.reload(&state.inner).await {
        tracing::warn!(%error, "Failed to reload scrobble cache after user deletion");
    }
    emit_user_change(&state, UserWebhookKind::Deleted, row.id, row.name);
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn evict_cached_user_sessions(state: &ApiState, user_id: Uuid) {
    state.invalidate_user_authorization_cache(user_id).await;
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
pub(super) struct CreateUserBody {
    pub(super) name: Option<String>,
    pub(super) copy_from_user_id: Option<String>,
    pub(super) user_copy_options: Option<Vec<String>>,
}

pub(super) fn user_copy_option_requested(options: &[String], expected: &str) -> bool {
    options
        .iter()
        .any(|option| option.trim().eq_ignore_ascii_case(expected))
}

pub(super) async fn create_user(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Json(body): Json<CreateUserBody>,
) -> AppResult<impl IntoResponse> {
    require_admin(&auth)?;
    let name = body
        .name
        .ok_or_else(|| AppError::ValidationError("Name is required".into()))?;
    let name = name.trim();
    if name.is_empty() {
        return Err(AppError::ValidationError("Name is required".into()));
    }
    if emby_db::repo::users::name_exists(&state.db, name).await? {
        return Err(AppError::ValidationError(format!(
            "User '{name}' already exists"
        )));
    }
    let copy_options = body.user_copy_options.unwrap_or_default();
    let source_user = match body
        .copy_from_user_id
        .as_deref()
        .filter(|id| !id.is_empty())
    {
        Some(source_user_id) => {
            let source_user_id =
                Uuid::parse_str(source_user_id).map_err(|_| AppError::PlainText {
                    status: StatusCode::INTERNAL_SERVER_ERROR,
                    message: "Unrecognized Guid format.".into(),
                })?;
            // Emby ignores a well-formed but missing copy source and creates a
            // normal user. Keep that distinction from a malformed GUID.
            emby_db::repo::users::get_by_id(&state.db, source_user_id).await?
        }
        None => None,
    };
    let hash = String::new();
    let policy = source_user
        .as_ref()
        .filter(|_| user_copy_option_requested(&copy_options, "UserPolicy"))
        .map(|user| user.policy.clone())
        .unwrap_or_else(default_user_policy);
    let configuration = source_user
        .as_ref()
        .filter(|_| user_copy_option_requested(&copy_options, "UserConfiguration"))
        .map(|user| user.configuration.clone())
        .unwrap_or_else(default_user_configuration);
    let copy_playstate_from = user_copy_option_requested(&copy_options, "UserData")
        .then(|| source_user.as_ref().map(|user| user.id))
        .flatten();
    let id = emby_db::repo::users::create_with_optional_playstate_copy(
        &state.db,
        name,
        &hash,
        &policy,
        &configuration,
        copy_playstate_from,
    )
    .await?;
    let row = emby_db::repo::users::get_by_id(&state.db, id)
        .await?
        .ok_or_else(|| AppError::InternalError("Failed to retrieve created user".into()))?;
    activity::record_user_created(&state, row.id, &row.name).await?;
    emit_user_change(&state, UserWebhookKind::Created, row.id, row.name.clone());
    let user = user_row_to_emby_json_with_state(&state, &row, true).await?;
    Ok((StatusCode::OK, Json(user)))
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
pub(super) struct ChangePasswordBody {
    pub(super) current_pw: Option<String>,
    pub(super) new_pw: Option<String>,
    pub(super) current_password: Option<String>,
    pub(super) new_password: Option<String>,
    pub(super) reset_password: Option<bool>,
}

pub(super) async fn change_password(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(user_id): Path<String>,
    Json(body): Json<ChangePasswordBody>,
) -> AppResult<impl IntoResponse> {
    let uid = parse_user_uuid(&user_id)?;
    if !auth.is_admin && auth.user_id != uid {
        return Err(AppError::Forbidden(
            "Cannot change another user's password".into(),
        ));
    }
    let row = emby_db::repo::users::get_by_id(&state.db, uid)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("User {user_id} not found")))?;

    // Non-admins must verify current password
    if !auth.is_admin {
        let current = body
            .current_pw
            .as_deref()
            .or(body.current_password.as_deref())
            .unwrap_or("");
        if !verify_password_off_thread(&state, current, &row.password_hash).await? {
            return Err(AppError::Unauthorized(
                "Current password is incorrect".into(),
            ));
        }
    }

    let new_pw = if body.reset_password == Some(true) {
        ""
    } else {
        body.new_pw
            .as_deref()
            .or(body.new_password.as_deref())
            .unwrap_or("")
    };
    let hash = hash_password_off_thread(&state, new_pw).await?;
    emby_db::repo::users::update_password(&state.db, uid, &hash).await?;
    if body.reset_password == Some(true) || auth.user_id != uid {
        revoke_user_sessions(&state, uid, None).await?;
        evict_cached_user_sessions(&state, uid).await;
    } else {
        let keep_session = (!auth.session_id.is_empty()).then_some(auth.session_id.as_str());
        revoke_user_sessions(&state, uid, keep_session).await?;
    }
    activity::record_user_password_changed(&state, row.id, &row.name).await?;
    emit_user_change(&state, UserWebhookKind::PasswordChanged, row.id, row.name);
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn get_user_policy_not_found(
    Path(user_id): Path<String>,
) -> axum::response::Response {
    AppError::PlainText {
        status: StatusCode::NOT_FOUND,
        message: format!("找不到文件 “/Users/{user_id}/Policy” 。"),
    }
    .into_response()
}

pub(super) async fn get_user_configuration_not_found(
    Path(user_id): Path<String>,
) -> axum::response::Response {
    AppError::PlainText {
        status: StatusCode::NOT_FOUND,
        message: format!("找不到文件 “/Users/{user_id}/Configuration” 。"),
    }
    .into_response()
}

pub(super) async fn update_user_policy(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(user_id): Path<String>,
    Json(mut body): Json<Value>,
) -> AppResult<impl IntoResponse> {
    require_admin(&auth)?;
    let uid = parse_user_uuid(&user_id)?;
    let row = emby_db::repo::users::get_by_id(&state.db, uid)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("User {user_id} not found")))?;
    if let Some(policy) = body.as_object_mut() {
        policy.insert("EnableLiveTvManagement".into(), Value::Bool(false));
        policy.insert("EnableLiveTvAccess".into(), Value::Bool(false));
        normalize_access_schedule_hours(policy);
    }
    let revoke_all_tokens = body
        .get("IsDisabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let enabled_devices = (!revoke_all_tokens
        && !body
            .get("EnableAllDevices")
            .and_then(Value::as_bool)
            .unwrap_or(true))
    .then(|| {
        body.get("EnabledDevices")
            .and_then(Value::as_array)
            .map(|devices| {
                devices
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    });
    match emby_db::repo::users::update_policy_and_revoke_sessions_guarded(
        &state.db,
        uid,
        &body,
        revoke_all_tokens,
        enabled_devices.as_deref(),
    )
    .await?
    {
        emby_db::repo::users::UpdateUserPolicyResult::Updated => {}
        emby_db::repo::users::UpdateUserPolicyResult::NotFound => {
            return Err(AppError::NotFound(format!("User {user_id} not found")));
        }
        emby_db::repo::users::UpdateUserPolicyResult::LastActiveAdmin => {
            return Err(AppError::ValidationError(
                "There must be at least one active administrator".into(),
            ));
        }
    }
    // Admin/disabled changes must take effect on the next request rather than
    // leaving the old authorization snapshot in memory.
    evict_cached_user_sessions(&state, uid).await;
    if let Err(error) = state.scrobble.reload(&state.inner).await {
        tracing::warn!(%error, "Failed to reload scrobble cache after user policy update");
    }
    activity::record_user_policy_updated(&state, row.id, &row.name).await?;
    emit_user_change(&state, UserWebhookKind::PolicyUpdated, row.id, row.name);
    Ok(StatusCode::NO_CONTENT)
}

pub(super) fn normalize_access_schedule_hours(policy: &mut serde_json::Map<String, Value>) {
    let Some(schedules) = policy
        .get_mut("AccessSchedules")
        .and_then(Value::as_array_mut)
    else {
        return;
    };

    for schedule in schedules {
        let Some(schedule) = schedule.as_object_mut() else {
            continue;
        };
        for field in ["StartHour", "EndHour"] {
            let Some(value) = schedule.get_mut(field) else {
                continue;
            };
            let Some(hour) = value.as_f64() else {
                continue;
            };
            if hour.fract() == 0.0 && hour >= i64::MIN as f64 && hour <= i64::MAX as f64 {
                *value = Value::Number((hour as i64).into());
            }
        }
    }
}

pub(super) async fn update_user_configuration(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(user_id): Path<String>,
    Json(body): Json<Value>,
) -> AppResult<impl IntoResponse> {
    let uid = parse_user_uuid(&user_id)?;
    if !auth.is_admin && auth.user_id != uid {
        return Err(AppError::Forbidden(
            "Cannot update another user's configuration".into(),
        ));
    }
    let global_mode = global_subtitle_mode(&state).await;
    let updated = emby_db::repo::users::update_configuration_with(&state.db, uid, |existing| {
        *existing = merge_user_configuration_with_subtitle_override(existing, &body, &global_mode);
    })
    .await?;
    if !updated {
        return Err(AppError::NotFound(format!("User {user_id} not found")));
    }
    state.invalidate_user_media_read_cache(uid).await;
    Ok(StatusCode::NO_CONTENT)
}

pub(crate) fn require_user_scope(
    auth: &AuthenticatedUser,
    uid: Uuid,
    action: &str,
) -> AppResult<()> {
    if auth.is_admin || auth.user_id == uid {
        Ok(())
    } else {
        Err(AppError::Forbidden(format!(
            "Cannot {action} another user's data"
        )))
    }
}

pub(super) async fn user_config_object(
    state: &ApiState,
    uid: Uuid,
) -> AppResult<(emby_db::models::UserRow, serde_json::Map<String, Value>)> {
    let row = emby_db::repo::users::get_by_id(&state.db, uid)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("User {uid} not found")))?;
    let object = row.configuration.as_object().cloned().unwrap_or_default();
    Ok((row, object))
}

async fn mutate_user_config_object(
    state: &ApiState,
    uid: Uuid,
    edit: impl FnOnce(&mut serde_json::Map<String, Value>),
) -> AppResult<StatusCode> {
    let updated = emby_db::repo::users::update_configuration_with(&state.db, uid, |config| {
        edit(ensure_json_object(config));
    })
    .await?;
    if !updated {
        return Err(AppError::NotFound(format!("User {uid} not found")));
    }
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn connect_link_user(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(user_id): Path<String>,
    Json(body): Json<Value>,
) -> AppResult<impl IntoResponse> {
    require_admin(&auth)?;
    let uid = parse_user_uuid(&user_id)?;
    mutate_user_config_object(&state, uid, |config| {
        config.insert("ConnectLink".into(), body);
    })
    .await
}

pub(super) async fn connect_unlink_user(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(user_id): Path<String>,
) -> AppResult<impl IntoResponse> {
    require_admin(&auth)?;
    let uid = parse_user_uuid(&user_id)?;
    mutate_user_config_object(&state, uid, |config| {
        config.remove("ConnectLink");
        config.remove("ConnectUserId");
        config.remove("ConnectUserName");
    })
    .await
}

pub(super) async fn clear_track_selections(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((user_id, track_type)): Path<(String, String)>,
) -> AppResult<impl IntoResponse> {
    let uid = parse_user_uuid(&user_id)?;
    require_user_scope(&auth, uid, "clear")?;
    if emby_db::repo::users::get_by_id(&state.db, uid)
        .await?
        .is_none()
    {
        return Err(AppError::NotFound(format!("User {user_id} not found")));
    }
    let track_filter = match track_type.to_ascii_lowercase().as_str() {
        "audio" => Some("audio"),
        "subtitle" | "subtitles" => Some("subtitle"),
        _ => None,
    };
    emby_db::repo::track_selections::delete_for_user(&state.db, uid, track_filter).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn get_typed_setting(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((user_id, key)): Path<(String, String)>,
) -> AppResult<impl IntoResponse> {
    let uid = parse_user_uuid(&user_id)?;
    require_user_scope(&auth, uid, "read")?;
    let (_row, config) = user_config_object(&state, uid).await?;
    let value = config
        .get("TypedSettings")
        .and_then(Value::as_object)
        .and_then(|settings| settings.get(&key))
        .cloned()
        .unwrap_or_else(|| json!({}));
    Ok(Json(value))
}

pub(super) async fn update_typed_setting(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((user_id, key)): Path<(String, String)>,
    body: axum::body::Bytes,
) -> AppResult<impl IntoResponse> {
    let uid = parse_user_uuid(&user_id)?;
    require_user_scope(&auth, uid, "update")?;
    let setting_value = if body.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice::<Value>(&body)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&body).into_owned()))
    };
    mutate_user_config_object(&state, uid, |config| {
        let settings = config.entry("TypedSettings").or_insert(Value::Null);
        ensure_json_object(settings).insert(key, setting_value);
    })
    .await
}

fn apply_partial_configuration_update(config: &mut Value, body: &Value, global_mode: &str) {
    let ctx = extract_subtitle_override_context(config, body, global_mode);
    let Some(new_obj) = body.as_object() else {
        return;
    };
    let obj = ensure_json_object(config);
    for (k, v) in new_obj {
        // Library display is updated atomically through
        // /Users/{id}/Views/DisplayPreferences. Do not let an unrelated
        // stale partial configuration overwrite it.
        if matches!(
            k.as_str(),
            "OrderedViews" | "LinlangLibraryDisplayConfigured" | "LinlangLibraryDisplayOrder"
        ) {
            continue;
        }
        if v.is_null()
            && emby_app::user_helpers::LINLANG_TRACK_PREFERENCE_CONFIG_KEYS.contains(&k.as_str())
        {
            obj.remove(k);
            continue;
        }
        obj.insert(k.clone(), v.clone());
    }
    apply_custom_subtitle_mode_marker(obj, &ctx);
}

/// POST /Users/{user_id}/Configuration/Partial — 部分更新用户配置
pub(super) async fn update_user_configuration_partial(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(user_id): Path<String>,
    Json(body): Json<Value>,
) -> AppResult<impl IntoResponse> {
    let uid = parse_user_uuid(&user_id)?;
    if !auth.is_admin && auth.user_id != uid {
        return Err(AppError::Forbidden(
            "Cannot update another user's configuration".into(),
        ));
    }
    let global_mode = global_subtitle_mode(&state).await;
    let updated = emby_db::repo::users::update_configuration_with(&state.db, uid, move |config| {
        apply_partial_configuration_update(config, &body, &global_mode);
    })
    .await?;
    if !updated {
        return Err(AppError::NotFound(format!("User {user_id} not found")));
    }
    state.invalidate_user_media_read_cache(uid).await;
    Ok(StatusCode::NO_CONTENT)
}
