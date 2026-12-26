use super::*;

pub(super) fn edit_object_container(
    type_name: &str,
    object: Value,
    default_object: Value,
    editor_root: Value,
) -> Value {
    json!({
        "Object": object,
        "DefaultObject": default_object,
        "TypeName": type_name,
        "EditorRoot": editor_root,
    })
}

pub(super) fn editor_root(id: &str, display_name: &str) -> Value {
    json!({
        "AllowEmpty": false,
        "Description": "",
        "DisplayName": display_name,
        "EditorItems": [],
        "EditorType": "Group",
        "FeatureRequiresPremiere": false,
        "Id": id,
        "IsAdvanced": false,
        "IsReadOnly": true,
        "Name": id,
        "PostbackActions": [],
        "PropertyConditions": []
    })
}

pub(super) async fn saved_encoding_options(
    state: &ApiState,
    setting_key: &str,
    defaults: &Value,
) -> AppResult<Value> {
    let mut effective = defaults.clone();
    let Some(saved) = emby_db::repo::settings::get(&state.db, setting_key).await? else {
        return Ok(effective);
    };
    let saved = match serde_json::from_str::<Value>(&saved) {
        Ok(saved) => saved,
        Err(error) => {
            tracing::warn!(
                setting_key,
                %error,
                "Ignoring malformed saved encoding options JSON; falling back to defaults"
            );
            return Ok(effective);
        }
    };
    merge_saved_encoding_options(&mut effective, &saved);
    Ok(effective)
}

/// Keep configuration migrations forward-compatible: earlier Linlang releases
/// persisted partial editor objects, while Emby returns every nested default.
/// Only fields already present in the current default schema are restored.
pub(super) fn merge_saved_encoding_options(defaults: &mut Value, saved: &Value) {
    let (Some(default_fields), Some(saved_fields)) = (defaults.as_object_mut(), saved.as_object())
    else {
        return;
    };
    for (key, default_value) in default_fields {
        let Some(saved_value) = saved_fields.get(key) else {
            continue;
        };
        if default_value.is_object() && saved_value.is_object() {
            merge_saved_encoding_options(default_value, saved_value);
        } else if json_value_kind(default_value) == json_value_kind(saved_value) {
            *default_value = saved_value.clone();
        }
    }
}

fn json_value_kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "bool",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

pub(super) fn parse_encoding_json_object(
    body: &[u8],
    type_name: &str,
) -> AppResult<serde_json::Map<String, Value>> {
    let value: Value =
        serde_json::from_slice(body).map_err(|_| encoding_type_error(type_name, body))?;
    match value {
        Value::Object(object) => Ok(object),
        other => {
            let serialized = other.to_string();
            Err(encoding_type_error(type_name, serialized.as_bytes()))
        }
    }
}

pub(super) async fn save_encoding_options(
    state: &ApiState,
    auth: &AuthenticatedUser,
    setting_key: &str,
    defaults: &Value,
    type_name: &str,
    parameter_name: &str,
    body: &[u8],
) -> AppResult<()> {
    require_admin(auth)?;
    if body.is_empty() {
        return Err(AppError::PlainText {
            status: StatusCode::BAD_REQUEST,
            message: format!("SetOptions (Parameter '{parameter_name}')"),
        });
    }
    let object = parse_encoding_json_object(body, type_name)?;
    let allowed_keys = defaults
        .as_object()
        .into_iter()
        .flat_map(|fields| fields.keys().map(String::as_str));
    let encoded = serde_json::to_string(&filtered_encoding_fields(allowed_keys, &object))
        .map_err(|error| AppError::InternalError(error.to_string()))?;
    emby_db::repo::settings::set(&state.db, setting_key, &encoded).await
}

fn encoding_type_error(type_name: &str, body: &[u8]) -> AppError {
    let body = String::from_utf8_lossy(body);
    let mut preview = body.chars().take(256).collect::<String>();
    if body.chars().count() > 256 {
        preview.push('…');
    }
    AppError::PlainText {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: format!(
            "Type definitions should start with a '{{', expecting serialized type '{type_name}', got string starting with: {preview}"
        ),
    }
}
