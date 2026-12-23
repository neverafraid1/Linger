//! Emby-compatible `/Notifications/*`, `/Webhooks/*`, and Linlang admin
//! `/Linlang/Webhooks/*` route handlers.

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Extension, Query, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post},
};
use emby_core::{
    error::{AppError, AppResult},
    state::MediaResourceKind,
    webhook::WebhookEvent,
};
use emby_db::models::UserNotificationRow;
use emby_db::repo::notifications::UpsertUserNotification;
use emby_dto::admin::{self, WebhookDeliveryRecord, WebhookTestResult};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use uuid::Uuid;

use crate::middleware::auth::AuthenticatedUser;
use crate::resource_ids::{parse_media_id, resolve_media_resource_kind_cached};
use crate::state::ApiState;
use crate::webhooks::{
    NOTIFIER_KEY, SERVICE_NAME, SETUP_MODULE_URL, UserNotificationInfo, WEBHOOK_PLUGIN_ID,
    WebhookConfig, build_sample_payload, default_notification_info, notification_categories,
    notification_services, validate_custom_headers, validate_webhook_url,
};

pub fn router() -> Router<ApiState> {
    Router::new()
        .route("/Notifications/Types", get(get_notification_types))
        .route("/Notifications/Services", get(get_notification_services))
        .route(
            "/Notifications/Services/Defaults",
            get(get_notification_defaults),
        )
        .route(
            "/Notifications/Services/Configured",
            get(list_configured_notifications)
                .post(save_configured_notification)
                .delete(delete_configured_notification),
        )
        .route(
            "/Notifications/Services/Test",
            post(test_notification_service),
        )
        .route("/Notifications/Admin", post(send_admin_notification))
        .route("/Webhooks/Sample", get(get_webhook_sample))
        .route("/Webhooks/Test", post(receive_webhook_test))
        .route("/Linlang/Webhooks/Test", post(admin_test_webhook))
        .route(
            "/Linlang/Webhooks/Deliveries",
            get(list_webhook_deliveries).delete(clear_webhook_deliveries),
        )
}

fn require_admin(auth: &AuthenticatedUser) -> AppResult<()> {
    if !auth.is_admin {
        return Err(AppError::Forbidden("Administrator access required".into()));
    }
    Ok(())
}

async fn get_notification_types(
    Extension(_auth): Extension<AuthenticatedUser>,
) -> impl IntoResponse {
    Json(notification_categories())
}

async fn get_notification_services(
    Extension(_auth): Extension<AuthenticatedUser>,
) -> impl IntoResponse {
    Json(notification_services())
}

async fn get_notification_defaults(
    Extension(_auth): Extension<AuthenticatedUser>,
) -> impl IntoResponse {
    Json(default_notification_info())
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct ConfiguredQuery {
    user_id: Option<String>,
}

async fn list_configured_notifications(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(query): Query<ConfiguredQuery>,
) -> AppResult<impl IntoResponse> {
    require_admin(&auth)?;
    let rows = if let Some(raw_user_id) = query.user_id.as_deref().filter(|v| !v.trim().is_empty())
    {
        let user_id = Uuid::parse_str(raw_user_id.trim())
            .map_err(|_| AppError::ValidationError("Invalid UserId".into()))?;
        emby_db::repo::notifications::list_by_user(&state.db, user_id).await?
    } else {
        emby_db::repo::notifications::list_all(&state.db).await?
    };

    let infos: Vec<UserNotificationInfo> = rows.iter().map(row_to_notification_info).collect();
    Ok(Json(infos))
}

async fn save_configured_notification(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Json(body): Json<UserNotificationInfo>,
) -> AppResult<impl IntoResponse> {
    require_admin(&auth)?;
    let existing = match body.id.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
        Some(raw_id) => {
            let id = Uuid::parse_str(raw_id)
                .map_err(|_| AppError::ValidationError("Invalid notification Id".into()))?;
            emby_db::repo::notifications::get_by_id(&state.db, id).await?
        }
        None => None,
    };

    let entry = build_upsert_entry(&state, &auth, &body, existing.as_ref()).await?;
    let saved = emby_db::repo::notifications::upsert(&state.db, &entry).await?;
    state.webhooks.reload(&state.inner).await?;

    Ok(Json(row_to_notification_info(&saved)))
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct DeleteConfiguredQuery {
    id: Option<String>,
}

async fn delete_configured_notification(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(query): Query<DeleteConfiguredQuery>,
) -> AppResult<impl IntoResponse> {
    require_admin(&auth)?;
    let raw_id = query
        .id
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .ok_or_else(|| AppError::ValidationError("Id query parameter is required".into()))?;
    let id = Uuid::parse_str(raw_id)
        .map_err(|_| AppError::ValidationError("Invalid notification Id".into()))?;
    emby_db::repo::notifications::delete(&state.db, id).await?;
    state.webhooks.reload(&state.inner).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn test_notification_service(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Json(body): Json<UserNotificationInfo>,
) -> AppResult<impl IntoResponse> {
    require_admin(&auth)?;
    let config = build_test_config(&state, &auth, &body).await?;
    let result = state.webhooks.send_test(&state.inner, &config).await;
    if !result.ok {
        return Err(AppError::ValidationError(
            result
                .error
                .unwrap_or_else(|| "Webhook test delivery failed".into()),
        ));
    }
    // OpenAPI specifies 200 OK with empty response body for /Notifications/Services/Test.
    Ok(StatusCode::OK)
}

async fn admin_test_webhook(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Json(body): Json<admin::UserNotificationInfo>,
) -> AppResult<Json<WebhookTestResult>> {
    require_admin(&auth)?;
    // Pass write-only headers directly to the shared Emby validation path.
    let body = UserNotificationInfo {
        notifier_key: body.notifier_key,
        setup_module_url: body.setup_module_url,
        service_name: body.service_name,
        plugin_id: body.plugin_id,
        friendly_name: body.friendly_name,
        id: body.id,
        enabled: body.enabled,
        user_ids: body.user_ids,
        device_ids: body.device_ids,
        library_ids: body.library_ids,
        event_ids: body.event_ids,
        user_id: body.user_id,
        is_self_notification: body.is_self_notification,
        group_items: body.group_items,
        options: body.options,
        custom_headers: body.custom_headers,
        clear_custom_headers: body.clear_custom_headers,
        has_custom_headers: body.has_custom_headers,
        custom_header_names: body.custom_header_names,
    };
    let config = build_test_config(&state, &auth, &body).await?;
    let result = state.webhooks.send_test(&state.inner, &config).await;
    Ok(Json(WebhookTestResult {
        ok: result.ok,
        status_code: result.status_code,
        latency_ms: result.latency_ms,
        error: result.error,
    }))
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct AdminNotificationInput {
    name: Option<String>,
    description: Option<String>,
    image_url: Option<String>,
    url: Option<String>,
    level: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    display_date_time: Option<bool>,
}

async fn send_admin_notification(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(query): Query<AdminNotificationInput>,
    body: Bytes,
) -> AppResult<impl IntoResponse> {
    require_admin(&auth)?;
    let body_input: AdminNotificationInput = if body.is_empty() {
        AdminNotificationInput::default()
    } else {
        serde_json::from_slice(&body)
            .map_err(|_| AppError::ValidationError("Invalid JSON request body".into()))?
    };

    let name = query
        .name
        .or(body_input.name)
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .ok_or_else(|| AppError::ValidationError("Name is required".into()))?;
    let description = query
        .description
        .or(body_input.description)
        .map(|v| v.trim().to_string())
        .unwrap_or_default();
    let image_url = query.image_url.or(body_input.image_url);
    let url = query.url.or(body_input.url);
    let level = query
        .level
        .or(body_input.level)
        .unwrap_or_else(|| "Normal".to_string());

    state.inner.emit_webhook(WebhookEvent::AdminNotification {
        name,
        description,
        image_url,
        url,
        level,
    });
    // OpenAPI specifies 200 OK with empty response body for /Notifications/Admin.
    Ok(StatusCode::OK)
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct WebhookSampleQuery {
    enable_multipart_form_data: Option<bool>,
}

async fn get_webhook_sample(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(query): Query<WebhookSampleQuery>,
) -> AppResult<impl IntoResponse> {
    require_admin(&auth)?;
    let enable_multipart = query.enable_multipart_form_data.unwrap_or(true);
    let server_name = state
        .runtime_config
        .read()
        .await
        .server_name
        .clone()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| crate::webhooks::catalog::DEFAULT_SERVER_NAME.to_string());
    Ok(Json(build_sample_payload(
        enable_multipart,
        &server_name,
        &state.config.server_id,
    )))
}

async fn receive_webhook_test(
    Extension(_auth): Extension<AuthenticatedUser>,
    body: Bytes,
) -> impl IntoResponse {
    tracing::info!(bytes = body.len(), "Received webhook test request");
    StatusCode::NO_CONTENT
}

async fn list_webhook_deliveries(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
) -> AppResult<Json<Vec<WebhookDeliveryRecord>>> {
    require_admin(&auth)?;
    let deliveries = state
        .webhooks
        .deliveries()
        .into_iter()
        .map(|record| WebhookDeliveryRecord {
            timestamp: record.timestamp,
            endpoint_id: record.endpoint_id,
            endpoint_name: record.endpoint_name,
            target_host: record.target_host,
            event: record.event,
            status_code: record.status_code,
            success: record.success,
            latency_ms: record.latency_ms,
            error: record.error,
        })
        .collect();
    Ok(Json(deliveries))
}

async fn clear_webhook_deliveries(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
) -> AppResult<impl IntoResponse> {
    require_admin(&auth)?;
    state.webhooks.clear_deliveries();
    Ok(StatusCode::NO_CONTENT)
}

fn row_to_notification_info(row: &UserNotificationRow) -> UserNotificationInfo {
    let options: HashMap<String, String> = row
        .options
        .as_object()
        .map(|map| {
            map.iter()
                .filter_map(|(k, v)| match v {
                    Value::String(s) => Some((k.clone(), s.clone())),
                    Value::Bool(b) => Some((k.clone(), b.to_string())),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default();

    let mut custom_header_names: Vec<String> = row
        .custom_headers
        .as_object()
        .map(|map| map.keys().cloned().collect())
        .unwrap_or_default();
    custom_header_names.sort();
    let has_custom_headers = (!custom_header_names.is_empty()).then_some(true);

    let library_ids = row.library_ids.iter().map(ToString::to_string).collect();

    UserNotificationInfo {
        notifier_key: row.notifier_key.clone(),
        setup_module_url: Some(SETUP_MODULE_URL.to_string()),
        service_name: Some(SERVICE_NAME.to_string()),
        plugin_id: Some(WEBHOOK_PLUGIN_ID.to_string()),
        friendly_name: row.friendly_name.clone(),
        id: Some(row.id.to_string()),
        enabled: row.enabled,
        user_ids: row
            .user_ids
            .iter()
            .map(|id| id.simple().to_string())
            .collect(),
        device_ids: row.device_ids.clone(),
        library_ids,
        event_ids: row.event_ids.clone(),
        user_id: row.user_id.map(|id| id.simple().to_string()),
        is_self_notification: row.is_self_notification,
        group_items: row.group_items,
        options,
        custom_headers: None,
        clear_custom_headers: None,
        has_custom_headers,
        custom_header_names,
    }
}

async fn build_upsert_entry(
    state: &ApiState,
    auth: &AuthenticatedUser,
    body: &UserNotificationInfo,
    existing: Option<&UserNotificationRow>,
) -> AppResult<UpsertUserNotification> {
    let notifier_key = if body.notifier_key.trim().is_empty() {
        NOTIFIER_KEY.to_string()
    } else {
        body.notifier_key.trim().to_ascii_lowercase()
    };
    if notifier_key != NOTIFIER_KEY {
        return Err(AppError::ValidationError(format!(
            "Unsupported NotifierKey '{notifier_key}'"
        )));
    }

    let url = body
        .options
        .get("Url")
        .or_else(|| body.options.get("url"))
        .map(|v| v.trim())
        .filter(|v| !v.is_empty())
        .ok_or_else(|| AppError::ValidationError("Options.Url is required".into()))?;
    validate_webhook_url(url).map_err(AppError::ValidationError)?;

    let enable_multipart = body
        .options
        .get("EnableMultipartFormData")
        .or_else(|| body.options.get("enableMultipartFormData"))
        .map(|v| !v.trim().eq_ignore_ascii_case("false"))
        .unwrap_or(true);

    let mut clean_options = serde_json::Map::new();
    clean_options.insert("Url".into(), Value::String(url.to_string()));
    clean_options.insert(
        "EnableMultipartFormData".into(),
        Value::String(if enable_multipart { "true" } else { "false" }.to_string()),
    );

    let custom_headers_map = resolve_custom_headers(body, existing)?;
    let custom_headers_json =
        serde_json::to_value(&custom_headers_map).unwrap_or_else(|_| json!({}));

    let user_ids = parse_uuid_list(&body.user_ids, "UserIds")?;
    let library_ids = resolve_library_ids(state, &body.library_ids).await?;
    let device_ids: Vec<String> = body
        .device_ids
        .iter()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .collect();
    let event_ids: Vec<String> = body
        .event_ids
        .iter()
        .map(|v| v.trim().to_ascii_lowercase())
        .filter(|v| !v.is_empty())
        .collect();

    let owner_user_id = match body
        .user_id
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        Some(raw) => Some(
            Uuid::parse_str(raw).map_err(|_| AppError::ValidationError("Invalid UserId".into()))?,
        ),
        None => existing
            .and_then(|row| row.user_id)
            .or_else(|| (!auth.user_id.is_nil()).then_some(auth.user_id)),
    };
    if body.is_self_notification && owner_user_id.is_none() {
        return Err(AppError::ValidationError(
            "IsSelfNotification requires a valid UserId".into(),
        ));
    }

    let id = existing
        .map(|row| row.id)
        .or_else(|| {
            body.id
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .and_then(|raw| Uuid::parse_str(raw).ok())
        })
        .unwrap_or_else(Uuid::new_v4);

    let friendly_name = if body.friendly_name.trim().is_empty() {
        "Webhook".to_string()
    } else {
        body.friendly_name.trim().to_string()
    };

    Ok(UpsertUserNotification {
        id,
        notifier_key,
        friendly_name,
        enabled: body.enabled,
        user_id: owner_user_id,
        user_ids,
        device_ids,
        library_ids,
        event_ids,
        is_self_notification: body.is_self_notification,
        group_items: body.group_items,
        options: Value::Object(clean_options),
        custom_headers: custom_headers_json,
    })
}

async fn build_test_config(
    state: &ApiState,
    auth: &AuthenticatedUser,
    body: &UserNotificationInfo,
) -> AppResult<WebhookConfig> {
    let existing = match body.id.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
        Some(raw_id) => match Uuid::parse_str(raw_id) {
            Ok(id) => emby_db::repo::notifications::get_by_id(&state.db, id).await?,
            Err(_) => None,
        },
        None => None,
    };

    let entry = build_upsert_entry(state, auth, body, existing.as_ref()).await?;
    let synthetic_row = UserNotificationRow {
        id: entry.id,
        notifier_key: entry.notifier_key,
        friendly_name: entry.friendly_name,
        enabled: true,
        user_id: entry.user_id,
        user_ids: entry.user_ids,
        device_ids: entry.device_ids,
        library_ids: entry.library_ids,
        event_ids: entry.event_ids,
        is_self_notification: entry.is_self_notification,
        group_items: entry.group_items,
        options: entry.options,
        custom_headers: entry.custom_headers,
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
    };
    WebhookConfig::from_row(&synthetic_row)
        .ok_or_else(|| AppError::ValidationError("Invalid webhook configuration".into()))
}

fn resolve_custom_headers(
    body: &UserNotificationInfo,
    existing: Option<&UserNotificationRow>,
) -> AppResult<HashMap<String, String>> {
    if body.clear_custom_headers == Some(true) {
        return Ok(HashMap::new());
    }
    if let Some(incoming) = body.custom_headers.as_ref() {
        return validate_custom_headers(incoming).map_err(AppError::ValidationError);
    }
    Ok(existing
        .and_then(|row| row.custom_headers.as_object())
        .map(|map| {
            map.iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                .collect()
        })
        .unwrap_or_default())
}

fn parse_uuid_list(values: &[String], field: &str) -> AppResult<Vec<Uuid>> {
    let mut parsed = Vec::with_capacity(values.len());
    for raw in values {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let id = Uuid::parse_str(trimmed)
            .map_err(|_| AppError::ValidationError(format!("Invalid UUID in {field}")))?;
        if !parsed.contains(&id) {
            parsed.push(id);
        }
    }
    Ok(parsed)
}

async fn resolve_library_ids(state: &ApiState, values: &[String]) -> AppResult<Vec<i64>> {
    let mut resolved = Vec::with_capacity(values.len());
    for raw in values {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let id = parse_media_id(trimmed).ok_or_else(|| {
            AppError::ValidationError(format!("Unknown library ID '{trimmed}' in LibraryIds"))
        })?;
        let kind = resolve_media_resource_kind_cached(&state.inner, id)
            .await?
            .ok_or_else(|| {
                AppError::ValidationError(format!("Unknown library ID '{trimmed}' in LibraryIds"))
            })?;
        if kind != MediaResourceKind::Library {
            return Err(AppError::ValidationError(format!(
                "Resource '{trimmed}' in LibraryIds is not a library"
            )));
        }
        if !resolved.contains(&id) {
            resolved.push(id);
        }
    }
    Ok(resolved)
}
