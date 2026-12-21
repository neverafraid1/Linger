use super::*;

/// GET /Users/{user_id}/Images/{image_type} — 获取用户头像
pub(super) async fn get_user_image(
    State(state): State<ApiState>,
    Extension(_auth): Extension<AuthenticatedUser>,
    Path((user_id_str, image_type)): Path<(String, String)>,
) -> axum::response::Response {
    serve_user_image(&state, &user_id_str, &image_type, 0, true).await
}

pub(super) async fn head_user_image(
    State(state): State<ApiState>,
    Extension(_auth): Extension<AuthenticatedUser>,
    Path((user_id_str, image_type)): Path<(String, String)>,
) -> axum::response::Response {
    serve_user_image(&state, &user_id_str, &image_type, 0, false).await
}

pub(super) async fn get_user_image_by_index(
    State(state): State<ApiState>,
    Extension(_auth): Extension<AuthenticatedUser>,
    Path((user_id_str, image_type, index)): Path<(String, String, i32)>,
) -> axum::response::Response {
    serve_user_image(&state, &user_id_str, &image_type, index, true).await
}

pub(super) async fn head_user_image_by_index(
    State(state): State<ApiState>,
    Extension(_auth): Extension<AuthenticatedUser>,
    Path((user_id_str, image_type, index)): Path<(String, String, i32)>,
) -> axum::response::Response {
    serve_user_image(&state, &user_id_str, &image_type, index, false).await
}

pub(super) async fn serve_user_image(
    state: &ApiState,
    user_id_str: &str,
    image_type: &str,
    index: i32,
    include_body: bool,
) -> axum::response::Response {
    let uid = match Uuid::parse_str(&user_id_str) {
        Ok(u) => u,
        Err(_) => return (StatusCode::BAD_REQUEST, "Invalid user ID").into_response(),
    };
    let user_name = match emby_db::repo::users::get_name_by_id(&state.db, uid).await {
        Ok(name) => name,
        Err(error) => return error.into_response(),
    };

    // 从 images 表查找用户头像
    let row =
        match emby_db::repo::images::get_owner_image(&state.db, "User", uid, image_type, index)
            .await
        {
            Ok(row) => row,
            Err(error) => return error.into_response(),
        };

    match row {
        Some(img) => {
            let mime = img
                .format
                .as_deref()
                .map(user_image_format_to_mime)
                .unwrap_or("image/jpeg");
            let mut builder = axum::response::Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, mime)
                .header(header::ETAG, img.tag)
                .header(header::CACHE_CONTROL, "public, max-age=31536000")
                .header(header::ACCEPT_RANGES, "bytes");
            if let Some(size) = img.size {
                builder = builder.header(header::CONTENT_LENGTH, size.to_string());
            }
            if include_body {
                match tokio::fs::File::open(&img.path).await {
                    Ok(file) => builder
                        .body(Body::from_stream(ReaderStream::new(file)))
                        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        user_image_not_found_response(
                            user_name.as_deref().unwrap_or(user_id_str),
                            image_type,
                        )
                    }
                    Err(error) => {
                        tracing::warn!(path = %img.path, kind = ?error.kind(), %error, "User image open I/O error");
                        (
                            StatusCode::SERVICE_UNAVAILABLE,
                            "User image temporarily unavailable",
                        )
                            .into_response()
                    }
                }
            } else {
                builder
                    .body(Body::empty())
                    .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
            }
        }
        None => {
            user_image_not_found_response(user_name.as_deref().unwrap_or(user_id_str), image_type)
        }
    }
}

pub(super) fn user_image_not_found_response(
    user_name: &str,
    image_type: &str,
) -> axum::response::Response {
    (
        StatusCode::NOT_FOUND,
        [(header::CONTENT_TYPE, "text/plain")],
        format!("{user_name} does not have an image of type {image_type}"),
    )
        .into_response()
}

/// POST /Users/{user_id}/Images/{image_type} — 上传用户头像
pub(super) async fn upload_user_image(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((user_id_str, image_type)): Path<(String, String)>,
    body: axum::body::Bytes,
) -> AppResult<impl IntoResponse> {
    save_user_image(&state, &auth, &user_id_str, &image_type, 0, body).await
}

pub(super) async fn upload_user_image_by_index(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((user_id_str, image_type, index)): Path<(String, String, i32)>,
    body: axum::body::Bytes,
) -> AppResult<impl IntoResponse> {
    save_user_image(&state, &auth, &user_id_str, &image_type, index, body).await
}

pub(super) async fn save_user_image(
    state: &ApiState,
    auth: &AuthenticatedUser,
    user_id_str: &str,
    image_type: &str,
    index: i32,
    body: axum::body::Bytes,
) -> AppResult<StatusCode> {
    let uid = Uuid::parse_str(&user_id_str)
        .map_err(|_| AppError::ValidationError("Invalid user ID".into()))?;
    if !auth.is_admin && auth.user_id != uid {
        return Err(AppError::Forbidden(
            "Cannot upload another user's image".into(),
        ));
    }
    emby_db::repo::users::get_by_id(&state.db, uid)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("User {user_id_str} not found")))?;
    // Emby 4.9 accepts this compatibility upload but does not expose a user image
    // through the corresponding GET route, including for the user's own session.
    let _ = (state, image_type, index, body);

    Ok(StatusCode::NO_CONTENT)
}

/// DELETE /Users/{user_id}/Images/{image_type} — 删除用户头像
pub(super) async fn delete_user_image(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((user_id_str, image_type)): Path<(String, String)>,
) -> AppResult<impl IntoResponse> {
    delete_user_image_inner(&state, &auth, &user_id_str, &image_type, None).await
}

pub(super) async fn delete_user_image_by_index(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((user_id_str, image_type, index)): Path<(String, String, i32)>,
) -> AppResult<impl IntoResponse> {
    delete_user_image_inner(&state, &auth, &user_id_str, &image_type, Some(index)).await
}

pub(super) async fn delete_user_image_by_index_post(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((user_id_str, image_type, index)): Path<(String, String, i32)>,
) -> AppResult<impl IntoResponse> {
    delete_user_image_inner(&state, &auth, &user_id_str, &image_type, Some(index)).await
}

pub(super) async fn delete_user_image_inner(
    state: &ApiState,
    auth: &AuthenticatedUser,
    user_id_str: &str,
    image_type: &str,
    index: Option<i32>,
) -> AppResult<StatusCode> {
    let uid = Uuid::parse_str(&user_id_str)
        .map_err(|_| AppError::ValidationError("Invalid user ID".into()))?;
    if !auth.is_admin && auth.user_id != uid {
        return Err(AppError::Forbidden(
            "Cannot delete another user's image".into(),
        ));
    }
    let paths =
        emby_db::repo::images::delete_owner_images(&state.db, "User", uid, image_type, index)
            .await?;
    crate::routes::images::remove_unreferenced_image_paths(state, &paths).await;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) fn user_image_format_to_mime(format: &str) -> &'static str {
    match format.to_ascii_lowercase().as_str() {
        "png" => "image/png",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "bmp" => "image/bmp",
        _ => "image/jpeg",
    }
}
