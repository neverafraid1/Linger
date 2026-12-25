use super::*;

pub(crate) use emby_app::user_helpers::{
    default_user_configuration, default_user_policy, dummy_password_hash,
    effective_user_configuration, effective_user_configuration_with_global, effective_user_policy,
    generate_password_reset_pin, password_hash_for, preserve_private_user_configuration,
    verify_password,
};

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
    let rows = emby_db::repo::images::list_user_primary_images(&state.db, user_ids).await?;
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
                row.user_id,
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
    let global_subtitle_mode = if include_private_fields {
        Some(
            state
                .runtime_config
                .read()
                .await
                .playback_track_preferences
                .subtitle_mode
                .clone(),
        )
    } else {
        None
    };
    Ok(rows
        .iter()
        .map(|row| {
            let mut value = user_row_to_emby_json(
                row,
                &state.config.server_id,
                include_private_fields,
                primary_images.get(&row.id),
            );
            if let Some(ref mode) = global_subtitle_mode
                && let Some(obj) = value.as_object_mut()
            {
                obj.insert(
                    "Configuration".into(),
                    effective_user_configuration_with_global(&row.configuration, mode),
                );
            }
            value
        })
        .collect())
}

pub(super) async fn user_row_to_emby_json_with_state(
    state: &ApiState,
    row: &emby_db::models::UserRow,
    include_private_fields: bool,
) -> AppResult<Value> {
    let primary_images = user_primary_images(state, &[row.id]).await?;
    let mut value = user_row_to_emby_json(
        row,
        &state.config.server_id,
        include_private_fields,
        primary_images.get(&row.id),
    );
    if include_private_fields {
        let global_subtitle_mode = state
            .runtime_config
            .read()
            .await
            .playback_track_preferences
            .subtitle_mode
            .clone();
        if let Some(obj) = value.as_object_mut() {
            obj.insert(
                "Configuration".into(),
                effective_user_configuration_with_global(&row.configuration, &global_subtitle_mode),
            );
        }
    }
    Ok(value)
}
