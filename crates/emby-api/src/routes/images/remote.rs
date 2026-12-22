use super::*;

pub(super) async fn upload_image(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((id, image_type)): Path<(String, String)>,
    body: axum::body::Bytes,
) -> AppResult<impl IntoResponse> {
    if !auth.is_admin {
        return Err(AppError::Forbidden("Admin access required".into()));
    }

    let owner = resolve_image_owner_from_str(&state, &id).await?;
    let body = decode_uploaded_image_body(&body)?;
    save_image_bytes(
        &state,
        owner.storage_type,
        owner.storage_id,
        &image_type,
        None,
        &body,
        None,
    )
    .await?;
    clear_taxonomy_auto_image(&state, owner.storage_type, owner.storage_id, &image_type).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn upload_image_by_index(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((id, image_type, index)): Path<(String, String, i32)>,
    body: axum::body::Bytes,
) -> AppResult<impl IntoResponse> {
    if !auth.is_admin {
        return Err(AppError::Forbidden("Admin access required".into()));
    }
    let owner = resolve_image_owner_from_str(&state, &id).await?;
    let body = decode_uploaded_image_body(&body)?;
    save_image_bytes(
        &state,
        owner.storage_type,
        owner.storage_id,
        &image_type,
        index,
        &body,
        None,
    )
    .await?;
    clear_taxonomy_auto_image(&state, owner.storage_type, owner.storage_id, &image_type).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn delete_image(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((id, image_type)): Path<(String, String)>,
) -> AppResult<impl IntoResponse> {
    if !auth.is_admin {
        return Err(AppError::Forbidden("Admin access required".into()));
    }
    let owner = resolve_image_owner_from_str(&state, &id).await?;
    delete_image_rows(
        &state,
        owner.storage_type,
        owner.storage_id,
        &image_type,
        None,
    )
    .await?;
    clear_taxonomy_auto_image(&state, owner.storage_type, owner.storage_id, &image_type).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn delete_image_by_index(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((id, image_type, index)): Path<(String, String, i32)>,
) -> AppResult<impl IntoResponse> {
    if !auth.is_admin {
        return Err(AppError::Forbidden("Admin access required".into()));
    }
    let owner = resolve_image_owner_from_str(&state, &id).await?;
    delete_image_rows(
        &state,
        owner.storage_type,
        owner.storage_id,
        &image_type,
        Some(index),
    )
    .await?;
    clear_taxonomy_auto_image(&state, owner.storage_type, owner.storage_id, &image_type).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn delete_image_post(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((id, image_type)): Path<(String, String)>,
    Query(q): Query<ImageDeleteQuery>,
) -> AppResult<impl IntoResponse> {
    if !auth.is_admin {
        return Err(AppError::Forbidden("Admin access required".into()));
    }
    let owner = resolve_image_owner_from_str(&state, &id).await?;
    delete_image_rows(
        &state,
        owner.storage_type,
        owner.storage_id,
        &image_type,
        q.index,
    )
    .await?;
    clear_taxonomy_auto_image(&state, owner.storage_type, owner.storage_id, &image_type).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn delete_image_by_index_post(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((id, image_type, index)): Path<(String, String, i32)>,
) -> AppResult<impl IntoResponse> {
    if !auth.is_admin {
        return Err(AppError::Forbidden("Admin access required".into()));
    }
    let owner = resolve_image_owner_from_str(&state, &id).await?;
    delete_image_rows(
        &state,
        owner.storage_type,
        owner.storage_id,
        &image_type,
        Some(index),
    )
    .await?;
    clear_taxonomy_auto_image(&state, owner.storage_type, owner.storage_id, &image_type).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn update_image_index(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((id, image_type, index)): Path<(String, String, i32)>,
    Query(q): Query<ImageIndexQuery>,
) -> AppResult<impl IntoResponse> {
    if !auth.is_admin {
        return Err(AppError::Forbidden("Admin access required".into()));
    }
    let request_id = parse_image_owner_id(&state, &id).await?;
    let owner = resolve_image_owner_result(&state, request_id).await?;
    let swapped = emby_db::repo::images::swap_owner_image_index(
        &state.db,
        owner.storage_type,
        owner.storage_id,
        &image_type,
        index,
        q.new_index,
    )
    .await?;
    if !swapped {
        return Err(AppError::NotFound("Image not found".into()));
    }
    state.invalidate_media_read_cache().await;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn update_image_from_url(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((id, image_type, index)): Path<(String, String, i32)>,
    Query(q): Query<ImageUrlQuery>,
) -> AppResult<impl IntoResponse> {
    if !auth.is_admin {
        return Err(AppError::Forbidden("Admin access required".into()));
    }
    let owner = resolve_image_owner_from_str(&state, &id).await?;
    save_remote_image(
        &state,
        owner.storage_type,
        owner.storage_id,
        &image_type,
        Some(index),
        &q.url,
    )
    .await?;
    clear_taxonomy_auto_image(&state, owner.storage_type, owner.storage_id, &image_type).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub(crate) async fn save_remote_image(
    state: &ApiState,
    owner_type: &'static str,
    owner_id: Uuid,
    image_type: &str,
    index: Option<i32>,
    url: &str,
) -> AppResult<()> {
    let lock = state.remote_image_download_lock(format!(
        "remote-image:{owner_type}:{owner_id}:{}:{url}",
        image_type.to_ascii_lowercase()
    ));
    let _guard = lock.lock().await;
    let _permit = state.acquire_remote_image_download_permit().await?;
    let response = send_remote_image_request(state, reqwest::Method::GET, url).await?;
    if !response.status().is_success() {
        return Err(AppError::PlainText {
            status: StatusCode::BAD_GATEWAY,
            message: format!("远程图片服务器返回 HTTP {}", response.status()),
        });
    }
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let bytes = read_remote_image_bytes(response).await?;
    save_image_bytes(
        state,
        owner_type,
        owner_id,
        image_type,
        index,
        &bytes,
        content_type.as_deref(),
    )
    .await
}

fn remote_image_request_error(error: reqwest::Error) -> AppError {
    let (status, message) = if error.is_timeout() {
        (StatusCode::GATEWAY_TIMEOUT, "远程图片下载超时")
    } else if error.is_connect() {
        (StatusCode::BAD_GATEWAY, "无法连接远程图片服务器")
    } else {
        (StatusCode::BAD_GATEWAY, "远程图片传输失败")
    };
    tracing::warn!(error = %error.without_url(), "Remote image request failed");
    AppError::PlainText {
        status,
        message: message.into(),
    }
}

pub(crate) async fn read_remote_image_bytes(resp: reqwest::Response) -> AppResult<Vec<u8>> {
    if resp
        .content_length()
        .is_some_and(|length| length > MAX_REMOTE_IMAGE_BYTES as u64)
    {
        return Err(AppError::ValidationError(format!(
            "Remote image exceeds the {MAX_REMOTE_IMAGE_BYTES}-byte limit"
        )));
    }

    let mut stream = resp.bytes_stream();
    let mut body = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(remote_image_request_error)?;
        if body.len().saturating_add(chunk.len()) > MAX_REMOTE_IMAGE_BYTES {
            return Err(AppError::ValidationError(format!(
                "Remote image exceeds the {MAX_REMOTE_IMAGE_BYTES}-byte limit"
            )));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// Fetch remote artwork without allowing it to become a tunnel into the
/// server's loopback, LAN, container network, or cloud metadata endpoints.
/// Redirects are deliberately handled here so every hop is revalidated.
pub(crate) async fn send_remote_image_request(
    state: &ApiState,
    method: reqwest::Method,
    url: &str,
) -> AppResult<reqwest::Response> {
    let client = image_http_client(state).await?;
    let has_proxy = state
        .runtime_config
        .read()
        .await
        .http_proxy
        .as_deref()
        .map(str::trim)
        .is_some_and(|value| !value.is_empty());
    let mut current = reqwest::Url::parse(url)
        .map_err(|error| AppError::ValidationError(format!("Invalid image URL: {error}")))?;
    for redirect_count in 0..=MAX_REMOTE_IMAGE_REDIRECTS {
        validate_remote_image_url(&current, has_proxy).await?;
        let response = client
            .request(method.clone(), current.clone())
            .send()
            .await
            .map_err(remote_image_request_error)?;
        if !response.status().is_redirection() {
            return Ok(response);
        }
        if redirect_count == MAX_REMOTE_IMAGE_REDIRECTS {
            return Err(AppError::ValidationError(
                "Remote image has too many redirects".into(),
            ));
        }
        let location = response
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|value| value.to_str().ok())
            .ok_or_else(|| {
                AppError::ValidationError("Remote image redirect has no valid Location".into())
            })?;
        current = current.join(location).map_err(|error| {
            AppError::ValidationError(format!("Invalid remote image redirect: {error}"))
        })?;
    }
    unreachable!("redirect loop has a bounded return path")
}

pub(super) async fn validate_remote_image_url(
    url: &reqwest::Url,
    has_proxy: bool,
) -> AppResult<()> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err(AppError::ValidationError(
            "Image URL must use HTTP or HTTPS".into(),
        ));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(AppError::ValidationError(
            "Image URL must not contain credentials".into(),
        ));
    }
    let port = url
        .port_or_known_default()
        .ok_or_else(|| AppError::ValidationError("Image URL has no valid port".into()))?;
    let host = url
        .host_str()
        .ok_or_else(|| AppError::ValidationError("Image URL must contain a host".into()))?;
    let lower_host = host.trim_end_matches('.').to_ascii_lowercase();
    if lower_host == "localhost"
        || lower_host.ends_with(".localhost")
        || lower_host.ends_with(".local")
        || lower_host.ends_with(".internal")
    {
        return Err(AppError::ValidationError(
            "Image URL resolves to a private or reserved address".into(),
        ));
    }
    if let Ok(address) = host.parse::<IpAddr>() {
        validate_remote_ip(address)
    } else if has_proxy {
        // When an explicit HTTP proxy is configured, domain DNS resolution
        // happens on the proxy side (local DNS may be unreachable or return
        // proxy-side synthetic addresses). Literal private IPs and local
        // hostnames are still blocked above.
        Ok(())
    } else {
        let addresses: Vec<_> = tokio::net::lookup_host((host, port))
            .await
            .map_err(|error| {
                AppError::ValidationError(format!("Cannot resolve image host: {error}"))
            })?
            .collect();
        if addresses.is_empty() {
            return Err(AppError::ValidationError(
                "Image host resolved to no addresses".into(),
            ));
        }
        for address in addresses {
            validate_remote_ip(address.ip())?;
        }
        Ok(())
    }
}

pub(super) fn validate_remote_ip(address: IpAddr) -> AppResult<()> {
    let public = match address {
        IpAddr::V4(address) => is_public_ipv4(address),
        IpAddr::V6(address) => is_public_ipv6(address),
    };
    if public {
        Ok(())
    } else {
        Err(AppError::ValidationError(
            "Image URL resolves to a private or reserved address".into(),
        ))
    }
}

pub(super) fn is_public_ipv4(address: Ipv4Addr) -> bool {
    let [a, b, c, _] = address.octets();
    // Note: 198.18.0.0/15 is intentionally permitted because transparent proxy
    // tools (Clash / Mihomo / Surge Fake-IP) map public domains into that range.
    !(a == 0
        || a == 10
        || a == 127
        || (a == 100 && (64..=127).contains(&b))
        || (a == 169 && b == 254)
        || (a == 172 && (16..=31).contains(&b))
        || (a == 192 && b == 0 && c == 0)
        || (a == 192 && b == 0 && c == 2)
        || (a == 192 && b == 168)
        || (a == 198 && b == 51 && c == 100)
        || (a == 203 && b == 0 && c == 113)
        || a >= 224)
}

pub(super) fn is_public_ipv6(address: Ipv6Addr) -> bool {
    if let Some(mapped) = address.to_ipv4_mapped() {
        return is_public_ipv4(mapped);
    }
    let segments = address.segments();
    !(address.is_unspecified()
        || address.is_loopback()
        || (segments[0] & 0xfe00) == 0xfc00
        || (segments[0] & 0xffc0) == 0xfe80
        || (segments[0] & 0xffc0) == 0xfec0
        || (segments[0] & 0xff00) == 0xff00
        || (segments[0] == 0x2001 && segments[1] == 0x0db8))
}

pub(super) async fn clear_taxonomy_auto_image(
    state: &ApiState,
    owner_type: &str,
    owner_id: Uuid,
    image_type: &str,
) -> AppResult<()> {
    if owner_type == "Genre" && image_type.eq_ignore_ascii_case("Primary") {
        crate::routes::taxonomy::clear_genre_auto_primary(state, owner_id).await?;
    }
    Ok(())
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
pub(super) struct RemoteImageQuery {
    pub(super) image_url: Option<String>,
}

pub(super) async fn get_remote_image(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(q): Query<RemoteImageQuery>,
) -> Response {
    if !auth.is_admin {
        return AppError::Forbidden("Admin access required".into()).into_response();
    }
    let url = match q.image_url {
        Some(u) => u,
        None => return (StatusCode::BAD_REQUEST, "image_url required").into_response(),
    };
    let _download_permit = match state.acquire_remote_image_download_permit().await {
        Ok(permit) => permit,
        Err(error) => return error.into_response(),
    };
    match send_remote_image_request(&state, reqwest::Method::GET, &url).await {
        Ok(resp) => {
            let status =
                StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
            if !status.is_success() {
                return status.into_response();
            }
            let content_type = resp
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("image/jpeg")
                .to_string();
            let bytes = match read_remote_image_bytes(resp).await {
                Ok(bytes) => bytes,
                Err(error) => return error.into_response(),
            };
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, content_type)
                .header(header::CONTENT_LENGTH, bytes.len().to_string())
                .body(Body::from(bytes))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
        Err(error @ AppError::ValidationError(_)) => error.into_response(),
        Err(error) => {
            tracing::warn!(url = %url, %error, "Failed to fetch remote image");
            (StatusCode::BAD_GATEWAY, "Failed to fetch remote image").into_response()
        }
    }
}
