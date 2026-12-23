use super::*;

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
    require_manage_server(&state, &auth).await?;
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

pub(super) fn user_disabled(row: &emby_db::models::UserRow) -> bool {
    row.is_disabled
        || row
            .policy
            .get("IsDisabled")
            .and_then(Value::as_bool)
            .unwrap_or(false)
}

pub(super) async fn require_manage_server(
    state: &ApiState,
    auth: &AuthenticatedUser,
) -> AppResult<()> {
    if auth.is_admin {
        return Ok(());
    }
    let name = emby_db::repo::users::get_by_id(&state.db, auth.user_id)
        .await?
        .map(|user| user.name)
        .unwrap_or_else(|| "Unknown".into());
    Err(AppError::PlainText {
        status: StatusCode::FORBIDDEN,
        message: format!("User {name} does not have access to ManageServer feature."),
    })
}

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
    require_manage_server(&state, &user).await?;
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
    let well_formed_resource_id =
        Uuid::parse_str(&item_id).is_ok() || item_id.parse::<i64>().is_ok();
    if !well_formed_resource_id {
        return Err(AppError::PlainText {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: "Unrecognized Guid format.".into(),
        });
    }
    let resolved_item_id = resolve_media_resource_id_cached(&state, &item_id)
        .await?
        .ok_or_else(|| AppError::PlainText {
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
    require_manage_server(&state, &auth).await?;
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

pub(super) const PASSWORD_RESET_MAX_ATTEMPTS: u8 = 5;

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
    Json(body): Json<ForgotPasswordBody>,
) -> AppResult<impl IntoResponse> {
    let username = body
        .entered_username
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty());
    let mut user_ids = Vec::new();
    if let Some(username) = username {
        if let Some(user) = emby_db::repo::users::get_by_name(&state.db, username).await? {
            user_ids.push(user.id.to_string());
        }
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
    Json(body): Json<ForgotPasswordPinBody>,
) -> AppResult<impl IntoResponse> {
    let entered_pin = body.pin.as_deref().map(str::trim).unwrap_or_default();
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
        let target_ids = stored
            .user_ids
            .iter()
            .filter_map(|id| Uuid::parse_str(id).ok())
            .collect();
        Ok(emby_db::repo::users::PasswordResetRedeemDecision::ClearPasswords(target_ids))
    })
    .await?;

    match result {
        emby_db::repo::users::PasswordResetRedeemResult::NoActivePin
        | emby_db::repo::users::PasswordResetRedeemResult::FailedAttemptRecorded => {
            Ok(Json(json!({ "Success": false, "UsersReset": [] })))
        }
        emby_db::repo::users::PasswordResetRedeemResult::DeletedInvalidOrExhausted => {
            remove_password_reset_file(&state).await;
            Ok(Json(json!({ "Success": false, "UsersReset": [] })))
        }
        emby_db::repo::users::PasswordResetRedeemResult::ResetUsers(users_reset) => {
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
    let uid = Uuid::parse_str(&user_id)
        .map_err(|_| AppError::ValidationError("Invalid user ID".into()))?;
    require_user_scope(&auth, uid, "access")?;
    let row = emby_db::repo::users::get_by_id(&state.db, uid)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("User {user_id} not found")))?;
    Ok(Json(
        user_row_to_emby_json_with_state(&state, &row, true).await?,
    ))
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
    let uid = Uuid::parse_str(&user_id)
        .map_err(|_| AppError::ValidationError("Invalid user ID".into()))?;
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
    let updated = emby_db::repo::users::update_name_and_configuration_with(
        &state.db,
        uid,
        new_name.as_deref(),
        |existing| {
            *existing = preserve_private_user_configuration(existing, &configuration);
        },
    )
    .await?;
    if !updated {
        return Err(AppError::NotFound(format!("User {user_id} not found")));
    }
    state.invalidate_user_media_read_cache(uid).await;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn delete_user(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(user_id): Path<String>,
) -> AppResult<impl IntoResponse> {
    if !auth.is_admin {
        return Err(AppError::Forbidden("Admin access required".into()));
    }
    let uid = Uuid::parse_str(&user_id)
        .map_err(|_| AppError::ValidationError("Invalid user ID".into()))?;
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
    state
        .inner
        .emit_webhook(emby_core::webhook::WebhookEvent::User {
            kind: emby_core::webhook::UserWebhookKind::Deleted,
            user_id: Some(row.id),
            user_name: row.name,
            device_name: None,
            client_name: None,
            device_id: None,
            remote_end_point: None,
        });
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
    if !auth.is_admin {
        return Err(AppError::Forbidden("Admin access required".into()));
    }
    let name = body
        .name
        .ok_or_else(|| AppError::ValidationError("Name is required".into()))?;
    let name = name.trim();
    if name.is_empty() {
        return Err(AppError::ValidationError("Name is required".into()));
    }
    if emby_db::repo::users::name_exists(&state.db, &name).await? {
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
    state
        .inner
        .emit_webhook(emby_core::webhook::WebhookEvent::User {
            kind: emby_core::webhook::UserWebhookKind::Created,
            user_id: Some(row.id),
            user_name: row.name.clone(),
            device_name: None,
            client_name: None,
            device_id: None,
            remote_end_point: None,
        });
    Ok((
        StatusCode::OK,
        Json(user_row_to_emby_json_with_state(&state, &row, true).await?),
    ))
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
    let uid = Uuid::parse_str(&user_id)
        .map_err(|_| AppError::ValidationError("Invalid user ID".into()))?;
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

    let new_pw = body
        .new_pw
        .as_deref()
        .or(body.new_password.as_deref())
        .unwrap_or("");
    let hash = password_hash_for(new_pw)?;
    emby_db::repo::users::update_password(&state.db, uid, &hash).await?;
    activity::record_user_password_changed(&state, row.id, &row.name).await?;
    state
        .inner
        .emit_webhook(emby_core::webhook::WebhookEvent::User {
            kind: emby_core::webhook::UserWebhookKind::PasswordChanged,
            user_id: Some(row.id),
            user_name: row.name,
            device_name: None,
            client_name: None,
            device_id: None,
            remote_end_point: None,
        });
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
        message: format!("找不到文件 “/Users/{user_id}uration” 。"),
    }
    .into_response()
}

pub(super) async fn update_user_policy(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(user_id): Path<String>,
    Json(mut body): Json<Value>,
) -> AppResult<impl IntoResponse> {
    if !auth.is_admin {
        return Err(AppError::Forbidden("Admin access required".into()));
    }
    let uid = Uuid::parse_str(&user_id)
        .map_err(|_| AppError::ValidationError("Invalid user ID".into()))?;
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
    state
        .inner
        .emit_webhook(emby_core::webhook::WebhookEvent::User {
            kind: emby_core::webhook::UserWebhookKind::PolicyUpdated,
            user_id: Some(row.id),
            user_name: row.name,
            device_name: None,
            client_name: None,
            device_id: None,
            remote_end_point: None,
        });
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
    let uid = Uuid::parse_str(&user_id)
        .map_err(|_| AppError::ValidationError("Invalid user ID".into()))?;
    if !auth.is_admin && auth.user_id != uid {
        return Err(AppError::Forbidden(
            "Cannot update another user's configuration".into(),
        ));
    }
    let updated = emby_db::repo::users::update_configuration_with(&state.db, uid, |existing| {
        *existing = preserve_private_user_configuration(existing, &body);
    })
    .await?;
    if !updated {
        return Err(AppError::NotFound(format!("User {user_id} not found")));
    }
    state.invalidate_user_media_read_cache(uid).await;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) fn require_user_scope(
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

pub(super) async fn connect_link_user(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(user_id): Path<String>,
    Json(body): Json<Value>,
) -> AppResult<impl IntoResponse> {
    if !auth.is_admin {
        return Err(AppError::Forbidden("Admin access required".into()));
    }
    let uid = Uuid::parse_str(&user_id)
        .map_err(|_| AppError::ValidationError("Invalid user ID".into()))?;
    let updated =
        emby_db::repo::users::update_configuration_with(&state.db, uid, move |configuration| {
            if !configuration.is_object() {
                *configuration = json!({});
            }
            if let Some(config) = configuration.as_object_mut() {
                config.insert("ConnectLink".into(), body);
            }
        })
        .await?;
    if !updated {
        return Err(AppError::NotFound(format!("User {uid} not found")));
    }
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn connect_unlink_user(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(user_id): Path<String>,
) -> AppResult<impl IntoResponse> {
    if !auth.is_admin {
        return Err(AppError::Forbidden("Admin access required".into()));
    }
    let uid = Uuid::parse_str(&user_id)
        .map_err(|_| AppError::ValidationError("Invalid user ID".into()))?;
    let updated =
        emby_db::repo::users::update_configuration_with(&state.db, uid, |configuration| {
            if !configuration.is_object() {
                *configuration = json!({});
            }
            if let Some(config) = configuration.as_object_mut() {
                config.remove("ConnectLink");
                config.remove("ConnectUserId");
                config.remove("ConnectUserName");
            }
        })
        .await?;
    if !updated {
        return Err(AppError::NotFound(format!("User {uid} not found")));
    }
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn connect_unlink_user_post(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(user_id): Path<String>,
) -> AppResult<impl IntoResponse> {
    connect_unlink_user(State(state), Extension(auth), Path(user_id)).await
}

pub(super) async fn clear_track_selections(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((user_id, track_type)): Path<(String, String)>,
) -> AppResult<impl IntoResponse> {
    let uid = Uuid::parse_str(&user_id)
        .map_err(|_| AppError::ValidationError("Invalid user ID".into()))?;
    require_user_scope(&auth, uid, "clear")?;
    let updated =
        emby_db::repo::users::update_configuration_with(&state.db, uid, move |configuration| {
            if !configuration.is_object() {
                *configuration = json!({});
            }
            if let Some(config) = configuration.as_object_mut() {
                match track_type.to_ascii_lowercase().as_str() {
                    "audio" => {
                        config.remove("AudioLanguagePreference");
                        config.remove("RememberAudioSelections");
                        config.insert("RememberAudioSelections".into(), json!(false));
                    }
                    "subtitle" | "subtitles" => {
                        config.remove("SubtitleLanguagePreference");
                        config.remove("SubtitleMode");
                        config.remove("RememberSubtitleSelections");
                        config.insert("RememberSubtitleSelections".into(), json!(false));
                    }
                    _ => {
                        config.remove("AudioLanguagePreference");
                        config.remove("SubtitleLanguagePreference");
                        config.remove("SubtitleMode");
                        config.insert("RememberAudioSelections".into(), json!(false));
                        config.insert("RememberSubtitleSelections".into(), json!(false));
                    }
                }
            }
        })
        .await?;
    if !updated {
        return Err(AppError::NotFound(format!("User {uid} not found")));
    }
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn clear_track_selections_post(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(path): Path<(String, String)>,
) -> AppResult<impl IntoResponse> {
    clear_track_selections(State(state), Extension(auth), Path(path)).await
}

pub(super) async fn get_typed_setting(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((user_id, key)): Path<(String, String)>,
) -> AppResult<impl IntoResponse> {
    let uid = Uuid::parse_str(&user_id)
        .map_err(|_| AppError::ValidationError("Invalid user ID".into()))?;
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
    let uid = Uuid::parse_str(&user_id)
        .map_err(|_| AppError::ValidationError("Invalid user ID".into()))?;
    require_user_scope(&auth, uid, "update")?;
    let setting_value = if body.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice::<Value>(&body)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&body).into_owned()))
    };
    let updated =
        emby_db::repo::users::update_configuration_with(&state.db, uid, move |configuration| {
            if !configuration.is_object() {
                *configuration = json!({});
            }
            if let Some(config) = configuration.as_object_mut() {
                let typed_settings = config.entry("TypedSettings").or_insert_with(|| json!({}));
                if !typed_settings.is_object() {
                    *typed_settings = json!({});
                }
                if let Some(settings) = typed_settings.as_object_mut() {
                    settings.insert(key, setting_value);
                }
            }
        })
        .await?;
    if !updated {
        return Err(AppError::NotFound(format!("User {uid} not found")));
    }
    Ok(StatusCode::NO_CONTENT)
}

/// POST /Users/{user_id}/Configuration/Partial — 部分更新用户配置
pub(super) async fn update_user_configuration_partial(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(user_id): Path<String>,
    Json(body): Json<Value>,
) -> AppResult<impl IntoResponse> {
    let uid = Uuid::parse_str(&user_id)
        .map_err(|_| AppError::ValidationError("Invalid user ID".into()))?;
    if !auth.is_admin && auth.user_id != uid {
        return Err(AppError::Forbidden(
            "Cannot update another user's configuration".into(),
        ));
    }
    let updated = emby_db::repo::users::update_configuration_with(&state.db, uid, move |config| {
        if let (Some(obj), Some(new_obj)) = (config.as_object_mut(), body.as_object()) {
            for (k, v) in new_obj {
                // Library display is updated atomically through
                // /Users/{id}/Views/DisplayPreferences. Do not let an unrelated
                // stale partial configuration overwrite it.
                if matches!(
                    k.as_str(),
                    "OrderedViews"
                        | "LinlangLibraryDisplayConfigured"
                        | "LinlangLibraryDisplayOrder"
                ) {
                    continue;
                }
                obj.insert(k.clone(), v.clone());
            }
        }
    })
    .await?;
    if !updated {
        return Err(AppError::NotFound(format!("User {user_id} not found")));
    }
    state.invalidate_user_media_read_cache(uid).await;
    Ok(StatusCode::NO_CONTENT)
}
