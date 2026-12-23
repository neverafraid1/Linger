//! Display preferences and the legacy `UserSettings` string dictionary.
//!
//! These values are not part of `UserConfiguration`.  They live in private
//! configuration keys so a normal `/Users/{id}` response never exposes them.

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Extension, Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post},
};
use emby_core::error::{AppError, AppResult};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::middleware::auth::AuthenticatedUser;
use crate::routes::access::parse_emby_path_user_id;
use crate::state::ApiState;

const DISPLAY_PREFERENCES_KEY: &str = "DisplayPreferences";
const EMBY_DISPLAY_PREFERENCES_KEY: &str = "__emby__";

pub fn router() -> Router<ApiState> {
    Router::new()
        .route(
            "/DisplayPreferences/{id}",
            get(get_display_preferences).post(update_display_preferences),
        )
        .route(
            "/UserSettings/{user_id}",
            get(get_user_settings).post(update_user_settings),
        )
        .route(
            "/UserSettings/{user_id}/Partial",
            post(partial_update_user_settings),
        )
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct DisplayPrefsQuery {
    user_id: Option<String>,
    client: Option<String>,
}

fn query_client(query: &DisplayPrefsQuery) -> Option<&str> {
    query.client.as_deref().filter(|value| !value.is_empty())
}

fn body_client(body: &Value) -> Option<&str> {
    body.get("Client")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
}

fn display_client_for_update<'a>(query: &'a DisplayPrefsQuery, body: &'a Value) -> &'a str {
    query_client(query)
        .or_else(|| body_client(body))
        .unwrap_or("emby")
}

fn display_storage_key<'a>(id: &'a str, client: &str) -> &'a str {
    if client.eq_ignore_ascii_case("emby") {
        EMBY_DISPLAY_PREFERENCES_KEY
    } else {
        id
    }
}

fn display_response_id(state: &ApiState, id: &str, client: Option<&str>) -> String {
    // Emby Web keeps one server-wide preferences record.  It deliberately
    // reports that opaque record id for every requested item. Other clients
    // keep the requested display-preference id unchanged.
    if client.is_some_and(|value| value.eq_ignore_ascii_case("emby")) {
        Uuid::new_v5(
            &Uuid::NAMESPACE_OID,
            format!(
                "linlang:display-preferences:emby:{}",
                state.config.server_id
            )
            .as_bytes(),
        )
        .simple()
        .to_string()
    } else {
        id.to_string()
    }
}

fn display_preferences_object(configuration: &Value) -> Option<&Map<String, Value>> {
    configuration
        .get(DISPLAY_PREFERENCES_KEY)
        .and_then(Value::as_object)
}

fn canonical_client_key(client: &str) -> &str {
    if client.eq_ignore_ascii_case("emby") {
        "emby"
    } else {
        client
    }
}

fn stored_display_preferences<'a>(
    configuration: &'a Value,
    id: &str,
    client: &str,
) -> Option<&'a Map<String, Value>> {
    let by_client = display_preferences_object(configuration)
        .and_then(|preferences| preferences.get(display_storage_key(id, client)))
        .and_then(Value::as_object)?;
    by_client
        .get(canonical_client_key(client))
        .or_else(|| {
            by_client
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(client))
                .map(|(_, v)| v)
        })
        .and_then(Value::as_object)
}

fn string_map(value: Option<&Value>) -> Map<String, Value> {
    value
        .and_then(Value::as_object)
        .map(|values| {
            values
                .iter()
                .filter_map(|(key, value)| value.as_str().map(|value| (key.clone(), json!(value))))
                .collect()
        })
        .unwrap_or_default()
}

fn display_preferences_response(
    state: &ApiState,
    configuration: &Value,
    id: &str,
    client: Option<&str>,
) -> Value {
    let stored = client.and_then(|client| stored_display_preferences(configuration, id, client));
    let mut result = Map::new();
    result.insert("Id".into(), json!(display_response_id(state, id, client)));
    result.insert(
        "CustomPrefs".into(),
        Value::Object(string_map(
            stored.and_then(|value| value.get("CustomPrefs")),
        )),
    );

    // The stock Emby Web preference record only persists custom preferences.
    // Sort fields are accepted in the DTO but read back as the fixed default.
    if !client.is_some_and(|value| value.eq_ignore_ascii_case("emby")) {
        if let Some(sort_by) = stored
            .and_then(|value| value.get("SortBy"))
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
        {
            result.insert("SortBy".into(), json!(sort_by));
        }
    }
    let sort_order = if client.is_some_and(|value| value.eq_ignore_ascii_case("emby")) {
        "Ascending"
    } else {
        stored
            .and_then(|value| value.get("SortOrder"))
            .and_then(Value::as_str)
            .filter(|value| matches!(*value, "Ascending" | "Descending"))
            .unwrap_or("Ascending")
    };
    result.insert("SortOrder".into(), json!(sort_order));
    if let Some(client) = client {
        result.insert("Client".into(), json!(client));
    }
    Value::Object(result)
}

fn request_user_id(auth: &AuthenticatedUser, requested_user_id: Option<&str>) -> AppResult<Uuid> {
    // DisplayPreferencesService uses the authenticated user. Its UserId
    // parameter is ignored for regular client tokens by Emby.
    if auth.user_id != Uuid::nil() {
        return Ok(auth.user_id);
    }
    requested_user_id
        .ok_or_else(|| AppError::ValidationError("Invalid user ID".into()))
        .and_then(parse_emby_path_user_id)
}

fn user_settings_target_user_id(
    auth: &AuthenticatedUser,
    requested_user_id: &str,
) -> AppResult<Uuid> {
    if auth.is_admin {
        return parse_emby_path_user_id(requested_user_id);
    }
    request_user_id(auth, Some(requested_user_id))
}

fn display_preferences_user_id(
    auth: &AuthenticatedUser,
    requested_user_id: Option<&str>,
) -> AppResult<Option<Uuid>> {
    // An unbound API key may read the server-wide defaults without a UserId.
    // A supplied nonempty value is still parsed by Emby's Guid path parser.
    if auth.user_id != Uuid::nil() {
        return Ok(Some(auth.user_id));
    }
    requested_user_id
        .filter(|value| !value.is_empty())
        .map(parse_emby_path_user_id)
        .transpose()
}

async fn get_display_preferences(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
    Query(query): Query<DisplayPrefsQuery>,
) -> AppResult<impl IntoResponse> {
    let configuration = match display_preferences_user_id(&auth, query.user_id.as_deref())? {
        Some(user_id) => {
            emby_db::repo::users::get_by_id(&state.db, user_id)
                .await?
                .ok_or_else(|| AppError::NotFound(format!("User {user_id} not found")))?
                .configuration
        }
        None => json!({}),
    };
    Ok(Json(display_preferences_response(
        &state,
        &configuration,
        &id,
        query_client(&query),
    )))
}

async fn update_display_preferences(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
    Query(query): Query<DisplayPrefsQuery>,
    Json(body): Json<Value>,
) -> AppResult<impl IntoResponse> {
    let user_id = request_user_id(&auth, query.user_id.as_deref())?;
    if !body.is_object() {
        return Err(AppError::ValidationError(
            "Display preferences must be a JSON object".into(),
        ));
    }
    let client = display_client_for_update(&query, &body);
    let storage_key = display_storage_key(&id, client).to_string();
    let stored = json!({
        "CustomPrefs": Value::Object(string_map(body.get("CustomPrefs"))),
        "SortBy": (!client.eq_ignore_ascii_case("emby"))
            .then(|| body.get("SortBy").and_then(Value::as_str).filter(|value| !value.is_empty()))
            .flatten(),
        "SortOrder": (!client.eq_ignore_ascii_case("emby"))
            .then(|| body.get("SortOrder").and_then(Value::as_str))
            .flatten()
            .filter(|value| matches!(*value, "Ascending" | "Descending"))
            .unwrap_or("Ascending"),
    });
    let client_key = canonical_client_key(client).to_string();
    let updated =
        emby_db::repo::users::update_configuration_with(&state.db, user_id, move |configuration| {
            if !configuration.is_object() {
                *configuration = json!({});
            }
            let preferences = configuration
                .as_object_mut()
                .expect("configuration was normalized to an object")
                .entry(DISPLAY_PREFERENCES_KEY)
                .or_insert_with(|| json!({}));
            if !preferences.is_object() {
                *preferences = json!({});
            }
            let by_id = preferences
                .as_object_mut()
                .expect("display preferences were normalized to an object")
                .entry(storage_key)
                .or_insert_with(|| json!({}));
            if !by_id.is_object() {
                *by_id = json!({});
            }
            by_id
                .as_object_mut()
                .expect("display preference client map was normalized to an object")
                .insert(client_key, stored);
        })
        .await?;
    if !updated {
        return Err(AppError::NotFound(format!("User {user_id} not found")));
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn get_user_settings(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(user_id): Path<String>,
) -> AppResult<impl IntoResponse> {
    let user_id = user_settings_target_user_id(&auth, &user_id)?;
    let row = emby_db::repo::users::get_by_id(&state.db, user_id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("User {user_id} not found")))?;
    // Emby's legacy UserSettings dictionary is the Emby Web display
    // preference record's CustomPrefs map, not a separate configuration blob.
    Ok(Json(Value::Object(string_map(
        stored_display_preferences(&row.configuration, "usersettings", "emby")
            .and_then(|preferences| preferences.get("CustomPrefs")),
    ))))
}

async fn update_user_settings(
    Extension(auth): Extension<AuthenticatedUser>,
    Path(user_id): Path<String>,
    _body: Bytes,
) -> AppResult<StatusCode> {
    let _ = user_settings_target_user_id(&auth, &user_id)?;
    // The reference only accepts its internal serialized UserSettings type.
    // JSON and arbitrary binary streams receive this plain-text 400 response.
    Err(AppError::PlainText {
        status: StatusCode::BAD_REQUEST,
        message: "Expected configuration type is UserSettings".into(),
    })
}

fn user_setting_value(value: &Value) -> String {
    value
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(|| serde_json::to_string(value).unwrap_or_default())
}

async fn partial_update_user_settings(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(user_id): Path<String>,
    Json(body): Json<Value>,
) -> AppResult<impl IntoResponse> {
    let user_id = user_settings_target_user_id(&auth, &user_id)?;
    let patch = body.as_object().ok_or_else(|| AppError::PlainText {
        status: StatusCode::BAD_REQUEST,
        message: "Expected configuration type is UserSettings".into(),
    })?;
    let updated =
        emby_db::repo::users::update_configuration_with(&state.db, user_id, |configuration| {
            if !configuration.is_object() {
                *configuration = json!({});
            }
            let preferences = configuration
                .as_object_mut()
                .expect("configuration was normalized to an object")
                .entry(DISPLAY_PREFERENCES_KEY)
                .or_insert_with(|| json!({}));
            if !preferences.is_object() {
                *preferences = json!({});
            }
            let emby_preferences = preferences
                .as_object_mut()
                .expect("display preferences were normalized to an object")
                .entry(EMBY_DISPLAY_PREFERENCES_KEY)
                .or_insert_with(|| json!({}));
            if !emby_preferences.is_object() {
                *emby_preferences = json!({});
            }
            let emby_preferences = emby_preferences
                .as_object_mut()
                .expect("Emby display preferences were normalized to an object")
                .entry("emby")
                .or_insert_with(|| json!({}));
            if !emby_preferences.is_object() {
                *emby_preferences = json!({});
            }
            let settings = emby_preferences
                .as_object_mut()
                .expect("Emby display preference was normalized to an object")
                .entry("CustomPrefs")
                .or_insert_with(|| json!({}));
            if !settings.is_object() {
                *settings = json!({});
            }
            let settings = settings
                .as_object_mut()
                .expect("Emby display preference custom prefs were normalized to an object");
            for (key, value) in patch {
                settings.insert(key.clone(), json!(user_setting_value(value)));
            }
        })
        .await?;
    if !updated {
        return Err(AppError::NotFound(format!("User {user_id} not found")));
    }
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_settings_values_are_serialized_as_strings() {
        assert_eq!(user_setting_value(&json!(1)), "1");
        assert_eq!(user_setting_value(&json!(true)), "true");
        assert_eq!(user_setting_value(&json!({})), "{}");
    }

    #[test]
    fn emby_display_preferences_use_one_storage_key() {
        assert_eq!(
            display_storage_key("library", "emby"),
            EMBY_DISPLAY_PREFERENCES_KEY
        );
        assert_eq!(display_storage_key("library", "jellyfin"), "library");
    }

    #[test]
    fn unbound_api_key_display_preferences_allow_empty_user_id() {
        let auth = AuthenticatedUser {
            user_id: Uuid::nil(),
            is_admin: true,
            is_api_key: true,
            device_id: "test".into(),
            client_name: None,
            token: "test".into(),
            session_id: "test".into(),
        };

        assert_eq!(display_preferences_user_id(&auth, None).unwrap(), None);
        assert_eq!(display_preferences_user_id(&auth, Some("")).unwrap(), None);
        assert!(matches!(
            display_preferences_user_id(&auth, Some("not-an-id")),
            Err(AppError::PlainText { .. })
        ));
    }

    #[test]
    fn emby_display_preferences_lookup_is_case_insensitive_for_client_key() {
        let config = json!({
            "DisplayPreferences": {
                "__emby__": {
                    "emby": {
                        "CustomPrefs": { "theme": "dark" }
                    }
                }
            }
        });
        let found = stored_display_preferences(&config, "usersettings", "Emby");
        assert!(
            found.is_some(),
            "Looking up client='Emby' must match stored lowercase 'emby' preferences"
        );
        assert_eq!(found.unwrap()["CustomPrefs"]["theme"], "dark");
    }
}
