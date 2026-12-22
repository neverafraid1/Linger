use super::*;

pub(super) async fn list_api_keys(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(query): Query<ListApiKeysQuery>,
) -> AppResult<impl IntoResponse> {
    if !auth.is_admin {
        return Err(AppError::Forbidden("Admin access required".into()));
    }
    let start_index = parse_api_key_page_value(query.start_index.as_deref())?;
    let limit = parse_api_key_page_value(query.limit.as_deref())?;
    let (start, page_limit, reports_total) = api_key_page_window(start_index, limit);
    let total = if reports_total {
        emby_db::repo::api_keys::count_all(&state.db).await?.max(0) as usize
    } else {
        0
    };
    let rows =
        emby_db::repo::api_keys::list_page(&state.db, start as i64, page_limit as i64).await?;
    let items: Vec<Value> = rows
        .iter()
        .map(|row| api_key_to_json(&state, row, true))
        .collect();
    let total = (reports_total && start < total)
        .then_some(total)
        .unwrap_or(0);
    Ok(Json(json!({ "Items": items, "TotalRecordCount": total })))
}

#[derive(Deserialize, Default)]
pub(super) struct ListApiKeysQuery {
    #[serde(rename = "StartIndex")]
    pub(super) start_index: Option<String>,
    #[serde(rename = "Limit")]
    pub(super) limit: Option<String>,
}

pub(super) fn parse_api_key_page_value(value: Option<&str>) -> AppResult<Option<i32>> {
    value
        .map(|value| {
            value.parse::<i32>().map_err(|_| AppError::PlainText {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                message: format!("The input string '{value}' was not in a correct format."),
            })
        })
        .transpose()
}

pub(super) fn api_key_page_window(
    raw_start_index: Option<i32>,
    limit: Option<i32>,
) -> (usize, usize, bool) {
    let start_index = raw_start_index.unwrap_or(0).max(0) as usize;
    // Emby bounds an unpaged key list to 300 entries. A non-zero StartIndex
    // without an explicit Limit is a one-entry page and includes the total.
    let page_limit = match limit {
        Some(limit) => limit.max(0) as usize,
        None if raw_start_index.is_some_and(|value| value != 0) => 1,
        None => 300,
    };
    let reports_total = limit.is_some() || raw_start_index.is_some_and(|value| value != 0);
    (start_index, page_limit, reports_total)
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(super) struct CreateApiKeyQuery {
    #[serde(rename = "app", alias = "App")]
    pub(super) app: Option<String>,
}

pub(super) async fn create_api_key(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(q): Query<CreateApiKeyQuery>,
    headers: HeaderMap,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
) -> AppResult<impl IntoResponse> {
    if !auth.is_admin {
        return Err(AppError::Forbidden("Admin access required".into()));
    }
    let key = uuid::Uuid::new_v4().to_string().replace('-', "");
    let name = q.app.unwrap_or_else(|| "API Key".into());
    let peer_addr = connect_info.map(|Extension(ConnectInfo(addr))| addr);
    let ip_address = request_ip_address(&headers, peer_addr);
    let server_name = state
        .runtime_config
        .read()
        .await
        .server_name
        .clone()
        .unwrap_or_else(|| emby_core::config::DEFAULT_SERVER_NAME.to_string());
    emby_db::repo::api_keys::insert(
        &state.db,
        &key,
        &name,
        EMBY_COMPAT_VERSION,
        &state.config.server_id,
        stable_numeric_id(&state.config.server_id),
        &server_name,
        &ip_address,
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn delete_api_key(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(key): Path<String>,
) -> AppResult<impl IntoResponse> {
    if !auth.is_admin {
        return Err(AppError::Forbidden("Admin access required".into()));
    }
    let deleted = emby_db::repo::api_keys::delete_by_key(&state.db, &key).await?;
    if deleted == 0 {
        delete_api_key_by_numeric_id(&state, &key).await?;
    } else {
        state.remove_cached_session(&key).await;
    }
    Ok(StatusCode::NO_CONTENT)
}

pub(super) fn api_key_to_json(
    state: &ApiState,
    row: &emby_db::models::ApiKeyRow,
    include_last_activity: bool,
) -> Value {
    let mut value = json!({
        "Id": row.id,
        "AccessToken": row.key,
        "ReportedDeviceId": row.reported_device_id.clone().unwrap_or_else(|| state.config.server_id.clone()),
        "DeviceId": row.device_id.unwrap_or_else(|| stable_numeric_id(&state.config.server_id)),
        "AppName": row.name.clone(),
        "AppVersion": row.app_version.clone(),
        "IpAddress": row.ip_address.clone(),
        "DeviceName": row.device_name.clone().unwrap_or_else(|| emby_core::config::DEFAULT_SERVER_NAME.to_string()),
        "UserId": 0,
        "DateCreated": emby_date(row.created_at),
        "IsActive": true,
    });
    if include_last_activity {
        if let Some(last_used_at) = row.last_used_at {
            value["DateLastActivity"] = json!(emby_date(last_used_at));
        }
    }
    value
}

pub(super) async fn delete_api_key_by_numeric_id(state: &ApiState, id: &str) -> AppResult<()> {
    let Ok(id) = id.parse::<i64>() else {
        return Ok(());
    };
    let deleted_keys = emby_db::repo::api_keys::delete_by_id(&state.db, id).await?;
    for key in deleted_keys {
        state.remove_cached_session(&key).await;
    }
    Ok(())
}

pub(super) fn request_ip_address(headers: &HeaderMap, peer_addr: Option<SocketAddr>) -> String {
    for header_name in ["X-Forwarded-For", "X-Real-IP", "X-Client-IP"] {
        if let Some(ip) = headers
            .get(header_name)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(',').next())
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            return ip.to_string();
        }
    }

    if let Some(forwarded) = headers.get("Forwarded").and_then(|v| v.to_str().ok()) {
        for part in forwarded.split(';') {
            let Some((key, value)) = part.trim().split_once('=') else {
                continue;
            };
            if key.eq_ignore_ascii_case("for") {
                let ip = value
                    .trim()
                    .trim_matches('"')
                    .trim_matches('[')
                    .trim_matches(']');
                if !ip.is_empty() {
                    return ip.to_string();
                }
            }
        }
    }

    peer_addr
        .map(|addr| addr.ip().to_string())
        .unwrap_or_default()
}

pub(super) async fn delete_api_key_post(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(key): Path<String>,
) -> AppResult<impl IntoResponse> {
    delete_api_key(State(state), Extension(auth), Path(key)).await
}

pub(super) async fn list_auth_providers(
    Extension(_auth): Extension<AuthenticatedUser>,
) -> impl IntoResponse {
    Json(json!([
        {
            "Name": "Default Authentication Provider",
            "Id": "Emby.Server.Implementations.Library.DefaultAuthenticationProvider"
        }
    ]))
}
