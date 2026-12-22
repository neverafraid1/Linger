use super::*;

pub(super) fn hash_password(password: &str) -> AppResult<String> {
    let salt = SaltString::encode_b64(Uuid::new_v4().as_bytes())
        .map_err(|error| AppError::InternalError(format!("Password salt failed: {error}")))?;
    let argon2 = Argon2::default();
    argon2
        .hash_password(password.as_bytes(), &salt)
        .map(|h| h.to_string())
        .map_err(|e| AppError::InternalError(format!("Password hash failed: {e}")))
}

pub(super) fn verify_password(password: &str, hash: &str) -> bool {
    if hash.is_empty() {
        return password.is_empty();
    }
    let parsed = PasswordHash::new(hash).ok();
    parsed
        .map(|h| {
            Argon2::default()
                .verify_password(password.as_bytes(), &h)
                .is_ok()
        })
        .unwrap_or(false)
}

pub(super) async fn verify_password_off_thread(
    state: &ApiState,
    password: &str,
    hash: &str,
) -> AppResult<bool> {
    let _permit = state.acquire_password_verification_permit().await?;
    let password = password.to_owned();
    let hash = hash.to_owned();
    tokio::task::spawn_blocking(move || verify_password(&password, &hash))
        .await
        .map_err(|error| {
            AppError::InternalError(format!("Password verification task failed: {error}"))
        })
}

pub(crate) fn password_hash_for(password: &str) -> AppResult<String> {
    if password.is_empty() {
        Ok(String::new())
    } else {
        hash_password(password)
    }
}

pub(super) fn generate_password_reset_pin() -> String {
    let n = (Uuid::new_v4().as_u128() % 1_000_000) as u32;
    format!("{n:06}")
}

pub(crate) fn default_user_policy() -> Value {
    json!({
        "IsAdministrator": false,
        "IsHidden": false,
        "IsHiddenRemotely": true,
        "IsHiddenFromUnusedDevices": false,
        "IsDisabled": false,
        "LockedOutDate": 0,
        "AllowTagOrRating": false,
        "BlockedTags": [],
        "IsTagBlockingModeInclusive": false,
        "IncludeTags": [],
        "EnableUserPreferenceAccess": true,
        "AccessSchedules": [],
        "BlockUnratedItems": [],
        "EnableRemoteControlOfOtherUsers": false,
        "EnableSharedDeviceControl": true,
        "EnableRemoteAccess": true,
        "EnableLiveTvManagement": false,
        "EnableLiveTvAccess": false,
        "EnableMediaPlayback": true,
        "EnableAudioPlaybackTranscoding": true,
        "EnableVideoPlaybackTranscoding": true,
        "AutoRemoteQuality": 0,
        "EnablePlaybackRemuxing": true,
        "EnableContentDeletion": false,
        "RestrictedFeatures": [],
        "EnableContentDeletionFromFolders": [],
        "EnableContentDownloading": true,
        "EnableSubtitleDownloading": true,
        "EnableSubtitleManagement": false,
        "EnableSyncTranscoding": true,
        "EnableMediaConversion": true,
        "EnabledChannels": [],
        "EnableAllChannels": true,
        "EnabledFolders": [],
        "EnableAllFolders": true,
        "InvalidLoginAttemptCount": 0,
        "EnablePublicSharing": true,
        "RemoteClientBitrateLimit": 0,
        "ExcludedSubFolders": [],
        "SimultaneousStreamLimit": 0,
        "EnabledDevices": [],
        "EnableAllDevices": true,
        "AllowCameraUpload": true,
        "AllowSharingPersonalItems": false,
    })
}

pub(crate) fn default_user_configuration() -> Value {
    json!({
        "PlayDefaultAudioTrack": true,
        "DisplayMissingEpisodes": false,
        "SubtitleMode": "Smart",
        "OrderedViews": [],
        "LatestItemsExcludes": [],
        "MyMediaExcludes": [],
        "HidePlayedInLatest": true,
        "HidePlayedInMoreLikeThis": false,
        "HidePlayedInSuggestions": false,
        "RememberAudioSelections": true,
        "RememberSubtitleSelections": true,
        "EnableNextEpisodeAutoPlay": true,
        "ResumeRewindSeconds": 0,
        "IntroSkipMode": "ShowButton",
        "EnableLocalPassword": false,
    })
}

pub(super) fn apply_user_defaults(
    defaults: Value,
    stored: &Value,
    optional_fields: &[&str],
) -> Value {
    let Some(stored) = stored.as_object() else {
        return defaults;
    };
    let mut merged = defaults.as_object().cloned().unwrap_or_default();
    for (key, value) in stored {
        if value.is_null() {
            continue;
        }
        if merged.contains_key(key) || optional_fields.contains(&key.as_str()) {
            merged.insert(key.clone(), value.clone());
        }
    }
    Value::Object(merged)
}

pub(crate) fn effective_user_policy(policy: &Value) -> Value {
    let mut effective = apply_user_defaults(
        default_user_policy(),
        policy,
        &[
            "MaxParentalRating",
            "AuthenticationProviderId",
            "BlockedMediaFolders",
        ],
    );

    // Linlang deliberately excludes Live TV/IPTV/DVR. Existing databases may
    // contain Emby-style defaults with these permissions enabled, so constrain
    // the capability at the response boundary as well as for new users.
    if let Some(policy) = effective.as_object_mut() {
        policy.insert("EnableLiveTvManagement".into(), Value::Bool(false));
        policy.insert("EnableLiveTvAccess".into(), Value::Bool(false));
    }
    effective
}

pub(crate) fn effective_user_configuration(configuration: &Value) -> Value {
    apply_user_defaults(
        default_user_configuration(),
        configuration,
        &[
            "AudioLanguagePreference",
            "SubtitleLanguagePreference",
            "EnableDisplayMirroring",
        ],
    )
}

pub(super) fn preserve_private_user_configuration(existing: &Value, replacement: &Value) -> Value {
    let mut replacement = replacement.as_object().cloned().unwrap_or_default();
    let Some(existing) = existing.as_object() else {
        return Value::Object(replacement);
    };
    for key in [
        "DisplayPreferences",
        "TypedSettings",
        // Displayed libraries are updated through the dedicated views
        // endpoint. Keeping this value avoids a stale full-configuration
        // update (for example from another tab in the admin UI) undoing a
        // just-saved library order.
        "OrderedViews",
        // This marker makes an explicitly empty OrderedViews list mean
        // "hide every library" instead of the legacy default "show all".
        "LinlangLibraryDisplayConfigured",
        // Keep the complete order, including hidden libraries, separate from
        // the visible subset stored in OrderedViews.
        "LinlangLibraryDisplayOrder",
    ] {
        if let Some(value) = existing.get(key) {
            replacement.insert(key.to_string(), value.clone());
        }
    }
    Value::Object(replacement)
}

pub(super) fn user_prefix(name: &str) -> Option<String> {
    name.chars().next().map(|c| c.to_uppercase().to_string())
}

#[derive(Clone)]
pub(super) struct UserPrimaryImage {
    pub(super) tag: String,
    pub(super) aspect_ratio: Option<f64>,
}

pub(super) fn user_row_to_emby_json(
    row: &emby_db::models::UserRow,
    server_id: &str,
    include_private_fields: bool,
    primary_image: Option<&UserPrimaryImage>,
) -> Value {
    let prefix = row
        .name
        .chars()
        .next()
        .map(|c| c.to_uppercase().to_string());
    let mut item = serde_json::Map::new();
    item.insert("Name".into(), json!(row.name));
    item.insert("ServerId".into(), json!(server_id));
    if let Some(prefix) = prefix {
        item.insert("Prefix".into(), json!(prefix));
    }
    if include_private_fields {
        item.insert("DateCreated".into(), json!(emby_date(row.created_at)));
    }
    item.insert("Id".into(), json!(row.id.simple().to_string()));
    if let Some(image) = primary_image {
        item.insert("PrimaryImageTag".into(), json!(image.tag));
        if let Some(aspect_ratio) = image.aspect_ratio {
            item.insert("PrimaryImageAspectRatio".into(), json!(aspect_ratio));
        }
    }
    item.insert("HasPassword".into(), json!(!row.password_hash.is_empty()));
    item.insert(
        "HasConfiguredPassword".into(),
        json!(!row.password_hash.is_empty()),
    );
    if !include_private_fields {
        item.insert(
            "LastLoginDate".into(),
            json!(emby_date(row.last_login_at.unwrap_or(row.created_at))),
        );
        item.insert(
            "LastActivityDate".into(),
            json!(emby_date(row.last_activity_at.unwrap_or(row.created_at))),
        );
    }
    if include_private_fields {
        if let Some(last_login) = row.last_login_at {
            item.insert("LastLoginDate".into(), json!(emby_date(last_login)));
        }
        if let Some(last_activity) = row.last_activity_at {
            item.insert("LastActivityDate".into(), json!(emby_date(last_activity)));
        }
        item.insert(
            "Configuration".into(),
            effective_user_configuration(&row.configuration),
        );
        item.insert("Policy".into(), effective_user_policy(&row.policy));
    }
    Value::Object(item)
}

pub(super) async fn user_primary_images(
    state: &ApiState,
    user_ids: &[Uuid],
) -> AppResult<HashMap<Uuid, UserPrimaryImage>> {
    let rows =
        emby_db::repo::images::list_owner_primary_images(&state.db, "User", user_ids).await?;
    Ok(rows
        .into_iter()
        .map(|row| {
            let aspect_ratio = match (row.width, row.height) {
                (Some(width), Some(height)) if width > 0 && height > 0 => {
                    Some(f64::from(width) / f64::from(height))
                }
                _ => None,
            };
            (
                row.owner_id,
                UserPrimaryImage {
                    tag: row.tag,
                    aspect_ratio,
                },
            )
        })
        .collect())
}

pub(super) async fn user_rows_to_emby_json(
    state: &ApiState,
    rows: &[emby_db::models::UserRow],
    include_private_fields: bool,
) -> AppResult<Vec<Value>> {
    let user_ids: Vec<Uuid> = rows.iter().map(|row| row.id).collect();
    let primary_images = user_primary_images(state, &user_ids).await?;
    Ok(rows
        .iter()
        .map(|row| {
            user_row_to_emby_json(
                row,
                &state.config.server_id,
                include_private_fields,
                primary_images.get(&row.id),
            )
        })
        .collect())
}

pub(super) async fn user_row_to_emby_json_with_state(
    state: &ApiState,
    row: &emby_db::models::UserRow,
    include_private_fields: bool,
) -> AppResult<Value> {
    let primary_images = user_primary_images(state, &[row.id]).await?;
    Ok(user_row_to_emby_json(
        row,
        &state.config.server_id,
        include_private_fields,
        primary_images.get(&row.id),
    ))
}
