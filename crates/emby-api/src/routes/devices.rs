//! DeviceService route handlers.

use axum::{
    Json, Router,
    extract::{Extension, OriginalUri, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use emby_core::error::{AppError, AppResult};
use serde::Deserialize;
use serde_json::{Value, json};
use std::num::IntErrorKind;

use crate::middleware::auth::AuthenticatedUser;
use crate::routes::library::emby_date;
use crate::state::ApiState;

fn device_icon_url(app_name: Option<&str>) -> Option<&'static str> {
    let app = app_name.unwrap_or("").to_ascii_lowercase();
    if app.contains("emby web") || app.contains("web") {
        Some("https://github.com/MediaBrowser/Emby.Resources/raw/master/images/devices/html5.png")
    } else {
        None
    }
}

fn device_ip_address(options: &Value) -> Option<String> {
    options
        .get("IpAddress")
        .and_then(|v| v.as_str())
        .filter(|v| !v.trim().is_empty())
        .map(str::to_string)
}

fn device_not_found_response() -> Response {
    (
        StatusCode::NOT_FOUND,
        [(axum::http::header::CONTENT_TYPE, "text/plain")],
        "Exception of type 'MediaBrowser.Common.Extensions.ResourceNotFoundException' was thrown.",
    )
        .into_response()
}

fn device_options_json(custom_name: Option<&str>) -> Value {
    let mut options = serde_json::Map::new();
    if let Some(custom_name) = custom_name {
        options.insert("CustomName".into(), Value::String(custom_name.into()));
    }
    Value::Object(options)
}

fn empty_camera_upload_history(device_id: &str) -> Value {
    json!({
        "DeviceId": device_id,
        "FilesUploaded": [],
    })
}

async fn find_device_by_identifier(
    state: &ApiState,
    identifier: &str,
) -> AppResult<Option<emby_db::models::DeviceRow>> {
    emby_db::repo::devices::find_by_identifier(&state.db, identifier).await
}

fn is_unknown_internal_device_id(identifier: &str) -> bool {
    identifier
        .trim()
        .parse::<i64>()
        .is_ok_and(|internal_id| internal_id != 0)
}

fn device_row_json(r: &emby_db::models::DeviceRow, include_last_user: bool) -> Value {
    let mut item = json!({
        "Id": r.internal_id.to_string(),
        "ReportedDeviceId": r.id,
    });
    if let Some(obj) = item.as_object_mut() {
        if let Some(name) = r.custom_name.as_deref().or(r.name.as_deref()) {
            obj.insert("Name".into(), Value::String(name.into()));
        }
        if let Some(app_name) = r.app_name.as_deref() {
            obj.insert("AppName".into(), Value::String(app_name.into()));
        }
        if let Some(app_version) = r.app_version.as_deref() {
            obj.insert("AppVersion".into(), Value::String(app_version.into()));
        }
        if let Some(date) = r.date_last_activity {
            obj.insert("DateLastActivity".into(), Value::String(emby_date(date)));
        }
        if include_last_user {
            if let Some(user_id) = r.last_user_id {
                obj.insert("LastUserId".into(), Value::String(user_id.to_string()));
            }
            if let Some(user_name) = r.last_user_name.as_deref() {
                obj.insert("LastUserName".into(), Value::String(user_name.into()));
            }
        }
        if let Some(icon) = device_icon_url(r.app_name.as_deref()) {
            obj.insert("IconUrl".into(), Value::String(icon.into()));
        }
        if let Some(ip) = device_ip_address(&r.options) {
            obj.insert("IpAddress".into(), Value::String(ip));
        }
    }
    item
}

async fn session_device_info(state: &ApiState, device_id: &str) -> AppResult<Option<Value>> {
    let row = emby_db::repo::sessions::get_latest_active_by_device(&state.db, device_id).await?;

    let Some(row) = row else {
        return Ok(None);
    };
    let mut item = json!({
        "Id": row.device_id,
        "ReportedDeviceId": row.device_id,
        "DateLastActivity": emby_date(row.last_activity_date),
    });
    if let Some(obj) = item.as_object_mut() {
        if let Some(name) = row.device_name.as_deref() {
            obj.insert("Name".into(), Value::String(name.into()));
        }
        if let Some(app_name) = row.client_name.as_deref() {
            obj.insert("AppName".into(), Value::String(app_name.into()));
        }
        if let Some(app_version) = row.app_version.or(row.client_version) {
            obj.insert("AppVersion".into(), Value::String(app_version));
        }
        if let Some(ip) = row.remote_end_point {
            obj.insert("IpAddress".into(), Value::String(ip));
        }
    }
    Ok(Some(item))
}

pub fn router() -> Router<ApiState> {
    Router::new()
        .route("/Devices", get(list_devices).delete(delete_device))
        .route("/Devices/Delete", post(delete_device_post))
        .route(
            "/Devices/Options",
            get(get_device_options).post(update_device_options),
        )
        .route("/Devices/Info", get(get_device_info))
        .route(
            "/Devices/CameraUploads",
            get(get_camera_uploads)
                .post(upload_camera_image)
                .delete(delete_camera_uploads),
        )
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct DevicesQuery {
    user_id: Option<String>,
    #[serde(rename = "StartIndex")]
    start_index: Option<String>,
    #[serde(rename = "Limit")]
    limit: Option<String>,
    #[serde(rename = "SortOrder")]
    _sort_order: Option<String>,
}

fn validate_legacy_user_id(value: Option<&str>) -> AppResult<()> {
    let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(());
    };
    match value.parse::<i64>() {
        Ok(_) => Ok(()),
        Err(error)
            if matches!(
                error.kind(),
                IntErrorKind::PosOverflow | IntErrorKind::NegOverflow
            ) =>
        {
            Err(AppError::PlainText {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                message: "Value was either too large or too small for an Int64.".into(),
            })
        }
        Err(_) => Err(AppError::PlainText {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: format!("The input string '{value}' was not in a correct format."),
        }),
    }
}

fn parse_device_page_value(value: Option<&str>) -> AppResult<Option<i32>> {
    value
        .map(|value| {
            value.parse::<i32>().map_err(|error| {
                let message = if matches!(
                    error.kind(),
                    IntErrorKind::PosOverflow | IntErrorKind::NegOverflow
                ) {
                    "Value was either too large or too small for an Int32.".into()
                } else {
                    format!("The input string '{value}' was not in a correct format.")
                };
                AppError::PlainText {
                    status: StatusCode::INTERNAL_SERVER_ERROR,
                    message,
                }
            })
        })
        .transpose()
}

#[cfg(test)]
fn page_devices(
    items: Vec<Value>,
    raw_start_index: Option<i32>,
    limit: Option<i32>,
) -> (Vec<Value>, usize) {
    let total_count = items.len();
    let (start_index, page_limit, reports_total) = device_page_window(raw_start_index, limit);
    let total_record_count = (reports_total && start_index < total_count)
        .then_some(total_count)
        .unwrap_or(0);
    let items = items
        .into_iter()
        .skip(start_index)
        .take(page_limit)
        .collect();
    (items, total_record_count)
}

fn device_page_window(raw_start_index: Option<i32>, limit: Option<i32>) -> (usize, usize, bool) {
    let start_index = raw_start_index.unwrap_or(0).max(0) as usize;
    // The reference uses 300 as its unbounded device-list ceiling. Supplying a
    // non-zero StartIndex without a Limit returns a one-item probe page.
    let page_limit = match limit {
        Some(limit) => limit.max(0) as usize,
        None if raw_start_index.is_some_and(|value| value != 0) => 1,
        None => 300,
    };
    let reports_total = limit.is_some() || raw_start_index.is_some_and(|value| value != 0);
    (start_index, page_limit, reports_total)
}

async fn list_devices(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(q): Query<DevicesQuery>,
) -> AppResult<impl IntoResponse> {
    if !auth.is_admin {
        return Err(AppError::Forbidden("Admin access required".into()));
    }
    validate_legacy_user_id(q.user_id.as_deref())?;
    let start_index = parse_device_page_value(q.start_index.as_deref())?;
    let limit = parse_device_page_value(q.limit.as_deref())?;
    let (start, page_limit, reports_total) = device_page_window(start_index, limit);
    let total_count = if reports_total {
        emby_db::repo::devices::count_all(&state.db).await?.max(0) as usize
    } else {
        0
    };
    let rows =
        emby_db::repo::devices::list_page(&state.db, start as i64, page_limit as i64).await?;

    let items: Vec<Value> = rows.iter().map(|row| device_row_json(row, true)).collect();
    let total_record_count = (reports_total && start < total_count)
        .then_some(total_count)
        .unwrap_or(0);
    Ok(Json(
        json!({ "Items": items, "TotalRecordCount": total_record_count }),
    ))
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct DeleteDeviceQuery {
    id: Option<String>,
}

async fn delete_device(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(q): Query<DeleteDeviceQuery>,
) -> AppResult<impl IntoResponse> {
    if !auth.is_admin {
        return Err(AppError::Forbidden("Admin access required".into()));
    }
    if let Some(id) = q.id.as_deref() {
        let Some(device) = find_device_by_identifier(&state, id).await? else {
            return Ok(StatusCode::NO_CONTENT);
        };
        let reported_id = device.id;
        emby_db::repo::devices::delete_with_sessions(&state.db, &reported_id).await?;

        state.remove_cached_device_sessions(&reported_id).await;
        state.transcode_manager.cancel_by_device(&reported_id);
        state.remove_cached_device_disabled(&reported_id).await;
        state.invalidate_active_sessions_snapshot();
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn delete_device_post(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(q): Query<DeleteDeviceQuery>,
) -> AppResult<impl IntoResponse> {
    delete_device(State(state), Extension(auth), Query(q)).await
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct DeviceOptionsQuery {
    id: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct DeviceOptions {
    custom_name: Option<String>,
}

async fn get_device_options(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(q): Query<DeviceOptionsQuery>,
) -> AppResult<Response> {
    if !auth.is_admin {
        return Err(AppError::Forbidden("Admin access required".into()));
    }
    let Some(id) = q.id.as_deref().filter(|id| !id.trim().is_empty()) else {
        return Ok(device_not_found_response());
    };
    let row = find_device_by_identifier(&state, id).await?;

    match row {
        Some(r) => Ok(Json(device_options_json(r.custom_name.as_deref())).into_response()),
        None if is_unknown_internal_device_id(id) => Ok(Json(json!({})).into_response()),
        None => Ok(device_not_found_response()),
    }
}

async fn update_device_options(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(q): Query<DeviceOptionsQuery>,
    Json(body): Json<DeviceOptions>,
) -> AppResult<Response> {
    if !auth.is_admin {
        return Err(AppError::Forbidden("Admin access required".into()));
    }
    let Some(id) = q.id.as_deref().filter(|id| !id.trim().is_empty()) else {
        return Ok(device_not_found_response());
    };
    let Some(device) = find_device_by_identifier(&state, id).await? else {
        return if is_unknown_internal_device_id(id) {
            Ok(StatusCode::NO_CONTENT.into_response())
        } else {
            Ok(device_not_found_response())
        };
    };
    emby_db::repo::devices::update_custom_name(&state.db, &device.id, body.custom_name.as_deref())
        .await?;
    state.invalidate_active_sessions_snapshot();
    Ok(StatusCode::NO_CONTENT.into_response())
}

async fn get_device_info(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(q): Query<DeviceOptionsQuery>,
) -> AppResult<Response> {
    if !auth.is_admin {
        return Err(AppError::Forbidden("Admin access required".into()));
    }
    let Some(id) = q.id.as_deref() else {
        return Ok(device_not_found_response());
    };
    let row = find_device_by_identifier(&state, id).await?;

    match row {
        Some(r) => Ok(Json(device_row_json(&r, true)).into_response()),
        None => match session_device_info(&state, id).await? {
            Some(value) => Ok(Json(value).into_response()),
            None if is_unknown_internal_device_id(id) => Ok(StatusCode::NO_CONTENT.into_response()),
            None => Ok(device_not_found_response()),
        },
    }
}

async fn get_camera_uploads(Extension(auth): Extension<AuthenticatedUser>) -> impl IntoResponse {
    // Emby keeps a per-device upload history.  An empty history is still a
    // history object, rather than a generic item-query envelope.
    Json(empty_camera_upload_history(&auth.device_id))
}

async fn upload_camera_image(
    Extension(_auth): Extension<AuthenticatedUser>,
) -> AppResult<Response> {
    // A successful camera upload must persist the binary, update the device
    // history, and schedule any configured ingest work.  Until that full
    // lifecycle exists, do not report a successful upload that discarded data.
    // Emby returns this exact failure for incomplete upload requests.
    Err(camera_upload_unavailable_error())
}

fn camera_upload_unavailable_error() -> AppError {
    AppError::PlainText {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: "Object reference not set to an instance of an object.".into(),
    }
}

async fn delete_camera_uploads(
    Extension(_auth): Extension<AuthenticatedUser>,
    OriginalUri(uri): OriginalUri,
) -> Response {
    // Emby 4.9.5 exposes only history reads and upload writes at this path.
    // A DELETE request reaches its normal file-not-found response instead of
    // silently reporting a deletion that never happened.
    crate::router::emby_file_not_found_response(uri.path())
}

#[cfg(test)]
mod tests {
    use super::{
        camera_upload_unavailable_error, device_options_json, empty_camera_upload_history,
        is_unknown_internal_device_id, page_devices, parse_device_page_value,
        validate_legacy_user_id,
    };
    use axum::http::StatusCode;
    use emby_core::error::AppError;
    use serde_json::json;

    #[test]
    fn device_options_omit_empty_custom_name_like_emby() {
        assert_eq!(device_options_json(None), json!({}));
        assert_eq!(
            device_options_json(Some("Living Room")),
            json!({ "CustomName": "Living Room" })
        );
    }

    #[test]
    fn camera_upload_without_a_persisted_lifecycle_is_not_a_false_success() {
        match camera_upload_unavailable_error() {
            AppError::PlainText { status, message } => {
                assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
                assert_eq!(
                    message,
                    "Object reference not set to an instance of an object."
                );
            }
            other => panic!("expected plain-text error, got {other:?}"),
        }
    }

    #[test]
    fn empty_camera_upload_history_uses_embys_device_history_shape() {
        assert_eq!(
            empty_camera_upload_history("camera-device"),
            json!({
                "DeviceId": "camera-device",
                "FilesUploaded": [],
            })
        );
    }

    #[test]
    fn legacy_user_id_uses_emby_integer_errors() {
        assert!(validate_legacy_user_id(Some(" 1 ")).is_ok());
        assert!(validate_legacy_user_id(Some("+1")).is_ok());
        let format_error = validate_legacy_user_id(Some("1.0")).unwrap_err();
        assert!(
            format_error
                .to_string()
                .contains("The input string '1.0' was not in a correct format.")
        );
        let overflow = validate_legacy_user_id(Some("9223372036854775808")).unwrap_err();
        assert!(
            overflow
                .to_string()
                .contains("Value was either too large or too small for an Int64.")
        );
    }

    #[test]
    fn device_paging_matches_emby_default_and_bounded_pages() {
        let items = (0..301).map(|index| json!(index)).collect();
        let (default_page, default_total) = page_devices(items, None, None);
        assert_eq!(default_page.len(), 300);
        assert_eq!(default_total, 0);

        let items = (0..301).map(|index| json!(index)).collect();
        let (bounded_page, bounded_total) = page_devices(items, Some(5), Some(5));
        assert_eq!(
            bounded_page,
            vec![json!(5), json!(6), json!(7), json!(8), json!(9)]
        );
        assert_eq!(bounded_total, 301);

        let items = (0..301).map(|index| json!(index)).collect();
        let (offset_only_page, offset_only_total) = page_devices(items, Some(5), None);
        assert_eq!(offset_only_page, vec![json!(5)]);
        assert_eq!(offset_only_total, 301);
    }

    #[test]
    fn device_page_values_use_emby_int32_errors() {
        assert_eq!(parse_device_page_value(Some("-1")).unwrap(), Some(-1));
        let format_error = parse_device_page_value(Some("abc")).unwrap_err();
        assert!(
            format_error
                .to_string()
                .contains("The input string 'abc' was not in a correct format.")
        );
        let overflow = parse_device_page_value(Some("2147483648")).unwrap_err();
        assert!(
            overflow
                .to_string()
                .contains("Value was either too large or too small for an Int32.")
        );
    }

    #[test]
    fn unknown_nonzero_internal_device_ids_are_distinct_from_reported_ids() {
        assert!(is_unknown_internal_device_id(" 12 "));
        assert!(is_unknown_internal_device_id("-1"));
        assert!(!is_unknown_internal_device_id("0"));
        assert!(!is_unknown_internal_device_id("not-a-device"));
    }
}
