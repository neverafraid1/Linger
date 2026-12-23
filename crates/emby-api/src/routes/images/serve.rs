use super::*;

pub(super) async fn list_item_images(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
) -> AppResult<impl IntoResponse> {
    let request_id = match resolve_media_resource_id_cached(&state.inner, &id).await? {
        Some(owner_id) => owner_id,
        None => return list_person_images(&state, auth.user_id, &id).await,
    };
    let owner = require_image_owner_access(&state, auth.user_id, request_id).await?;
    let rows = emby_db::repo::images::list_owner_images_ordered(
        &state.db,
        owner.storage_type,
        owner.storage_id,
    )
    .await?;

    let mut items = Vec::with_capacity(rows.len());
    for row in rows {
        match tokio::fs::metadata(&row.path).await {
            Ok(metadata) if metadata.is_file() => {
                let mut item = serde_json::Map::new();
                let includes_index = image_info_includes_index(&row.image_type);
                item.insert("ImageType".into(), Value::String(row.image_type.clone()));
                if includes_index {
                    item.insert("ImageIndex".into(), json!(row.image_index));
                }
                item.insert("Path".into(), Value::String(row.path.clone()));
                if let Some(filename) = local_image_filename(&row.path) {
                    item.insert("Filename".into(), Value::String(filename));
                }
                if let Some((width, height)) = image_info_dimensions(&row).await {
                    item.insert("Height".into(), json!(height));
                    item.insert("Width".into(), json!(width));
                }
                // Emby exposes ImageInfo.Size as its DTO default here, rather
                // than the byte length from the filesystem.
                item.insert("Size".into(), json!(0));
                items.push(Value::Object(item));
            }
            Ok(_) => cleanup_missing_image_record(&state, owner.storage_type, &row).await,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                cleanup_missing_image_record(&state, owner.storage_type, &row).await;
            }
            Err(error) => {
                tracing::warn!(path = %row.path, %error, "Cannot inspect stored image path");
                items.push(json!({
                    "ImageType": row.image_type,
                    "Path": row.path,
                    "Size": row.size.unwrap_or(0),
                }));
            }
        }
    }
    if items.is_empty() && owner.storage_type == "Library" {
        Ok(Json(vec![json!({
            "ImageType": "Primary",
            "Path": format!("/Items/{request_id}/Images/Primary"),
            "Size": 0,
        })]))
    } else {
        Ok(Json(items))
    }
}

pub(super) fn image_info_includes_index(image_type: &str) -> bool {
    image_type.eq_ignore_ascii_case("Backdrop")
}

pub(super) fn local_image_filename(path: &str) -> Option<String> {
    (!path.starts_with("http://") && !path.starts_with("https://"))
        .then(|| FsPath::new(path).file_name()?.to_str().map(str::to_owned))
        .flatten()
}

pub(super) async fn image_info_dimensions(row: &emby_db::models::ImageRow) -> Option<(i32, i32)> {
    match (row.width, row.height) {
        (Some(width), Some(height)) if width > 0 && height > 0 => Some((width, height)),
        _ => {
            let path = PathBuf::from(&row.path);
            tokio::task::spawn_blocking(move || {
                image::image_dimensions(path)
                    .ok()
                    .and_then(|(width, height)| {
                        Some((i32::try_from(width).ok()?, i32::try_from(height).ok()?))
                    })
            })
            .await
            .ok()
            .flatten()
        }
    }
}

pub(super) async fn get_item_image(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    headers: HeaderMap,
    Path((id, image_type)): Path<(String, String)>,
    Query(q): Query<ImageQuery>,
) -> Response {
    serve_image(&state, auth.user_id, &id, &image_type, 0, q, &headers).await
}

pub(super) async fn head_item_image(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    headers: HeaderMap,
    Path((id, image_type)): Path<(String, String)>,
    Query(q): Query<ImageQuery>,
) -> Response {
    serve_image_head(&state, auth.user_id, &id, &image_type, 0, q, &headers).await
}

pub(super) async fn get_item_image_by_index(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    headers: HeaderMap,
    Path((id, image_type, index)): Path<(String, String, i32)>,
    Query(q): Query<ImageQuery>,
) -> Response {
    serve_image(&state, auth.user_id, &id, &image_type, index, q, &headers).await
}

pub(super) async fn head_item_image_by_index(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    headers: HeaderMap,
    Path((id, image_type, index)): Path<(String, String, i32)>,
    Query(q): Query<ImageQuery>,
) -> Response {
    serve_image_head(&state, auth.user_id, &id, &image_type, index, q, &headers).await
}

pub(super) async fn get_item_image_with_params(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    headers: HeaderMap,
    Path((id, image_type, index, _tag, format, max_width, max_height, _pct, _unplayed)): Path<(
        String,
        String,
        i32,
        String,
        String,
        String,
        String,
        String,
        String,
    )>,
    Query(q): Query<ImageQuery>,
) -> Response {
    serve_image(
        &state,
        auth.user_id,
        &id,
        &image_type,
        index,
        q.with_path_options(format, max_width, max_height),
        &headers,
    )
    .await
}

pub(super) async fn head_item_image_with_params(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    headers: HeaderMap,
    Path((id, image_type, index, _tag, format, max_width, max_height, _pct, _unplayed)): Path<(
        String,
        String,
        i32,
        String,
        String,
        String,
        String,
        String,
        String,
    )>,
    Query(q): Query<ImageQuery>,
) -> Response {
    serve_image_head(
        &state,
        auth.user_id,
        &id,
        &image_type,
        index,
        q.with_path_options(format, max_width, max_height),
        &headers,
    )
    .await
}

pub(super) async fn get_item_image_with_played_percentage(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    headers: HeaderMap,
    Path((id, image_type, index, _tag, format, max_width, max_height, _pct, _unplayed, _played)): Path<(
        String,
        String,
        i32,
        String,
        String,
        String,
        String,
        String,
        String,
        String,
    )>,
    Query(q): Query<ImageQuery>,
) -> Response {
    serve_image(
        &state,
        auth.user_id,
        &id,
        &image_type,
        index,
        q.with_path_options(format, max_width, max_height),
        &headers,
    )
    .await
}

pub(super) async fn head_item_image_with_played_percentage(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    headers: HeaderMap,
    Path((id, image_type, index, _tag, format, max_width, max_height, _pct, _unplayed, _played)): Path<(
        String,
        String,
        i32,
        String,
        String,
        String,
        String,
        String,
        String,
        String,
    )>,
    Query(q): Query<ImageQuery>,
) -> Response {
    serve_image_head(
        &state,
        auth.user_id,
        &id,
        &image_type,
        index,
        q.with_path_options(format, max_width, max_height),
        &headers,
    )
    .await
}

pub(super) async fn serve_image(
    state: &ApiState,
    user_id: Uuid,
    id: &str,
    image_type: &str,
    index: i32,
    q: ImageQuery,
    request_headers: &HeaderMap,
) -> Response {
    let q = q.normalized();
    let item_id = match resolve_media_resource_id_cached(&state.inner, id).await {
        Ok(Some(item_id)) => item_id,
        Ok(None) => {
            return serve_unresolved_item_image(state, user_id, id, true, &q, request_headers)
                .await;
        }
        Err(error) => return error.into_response(),
    };

    let owner = match require_image_owner_access(state, user_id, item_id).await {
        Ok(owner) => owner,
        Err(error) => return error.into_response(),
    };

    if owner.is_item() && image_type.eq_ignore_ascii_case("Chapter") {
        match serve_chapter_image(state, user_id, item_id, index, &q, request_headers, true).await {
            Ok(Some(response)) => return response,
            Ok(None) => {}
            Err(error) => return error.into_response(),
        }
    }

    let image_type = canonical_image_type(image_type);
    let image_type = image_type.as_str();
    let row = match emby_db::repo::images::get_owner_image(
        &state.db,
        owner.storage_type,
        owner.storage_id,
        image_type,
        index,
    )
    .await
    {
        Ok(row) => row,
        Err(error) => return error.into_response(),
    };

    match row {
        Some(img) => {
            if let Some(response) = not_modified_image_response(request_headers, &img.tag) {
                return response;
            }
            let source_mime = img
                .format
                .as_deref()
                .map(format_to_mime)
                .unwrap_or("image/jpeg");
            if !q.needs_render() {
                let file = match tokio::fs::File::open(&img.path).await {
                    Ok(file) => file,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        cleanup_missing_image_record(state, owner.storage_type, &img).await;
                        return missing_owned_image_response(state, owner, id, image_type, true)
                            .await;
                    }
                    Err(error) => {
                        return crate::media_io::image_unavailable_response(
                            &img.path, "open", &error,
                        );
                    }
                };
                // Images written by Linlang record their immutable byte length
                // with the content tag. Reusing it avoids a second filesystem
                // metadata lookup for the common poster GET path. Older rows
                // without a size retain the validation and fallback behavior.
                let content_length = match img.size.filter(|size| *size >= 0) {
                    Some(size) => size as u64,
                    None => match file.metadata().await {
                        Ok(metadata) if metadata.is_file() => metadata.len(),
                        Ok(_) => {
                            cleanup_missing_image_record(state, owner.storage_type, &img).await;
                            return missing_owned_image_response(
                                state, owner, id, image_type, true,
                            )
                            .await;
                        }
                        Err(error) => {
                            return crate::media_io::image_unavailable_response(
                                &img.path, "fstat", &error,
                            );
                        }
                    },
                };
                return Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, source_mime)
                    .header(header::ETAG, quoted_etag(&img.tag))
                    .header(header::CACHE_CONTROL, IMAGE_CACHE_CONTROL)
                    .header(header::ACCEPT_RANGES, "bytes")
                    .header(header::CONTENT_LENGTH, content_length.to_string())
                    .body(Body::from_stream(ReaderStream::new(file)))
                    .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
            }

            // Do not read (and subsequently decode) the original poster when
            // its requested representation is already on disk.  A virtualized
            // library revisits the same image URLs frequently while scrolling;
            // checking the rendered cache first keeps that hot path to one
            // small filesystem read instead of a potentially huge allocation.
            if let Some((data, mime)) =
                read_cached_rendered_image_for_source(state, &img.tag, source_mime, &q).await
            {
                return Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, mime)
                    .header(header::ETAG, quoted_etag(&img.tag))
                    .header(header::CACHE_CONTROL, IMAGE_CACHE_CONTROL)
                    .header(header::ACCEPT_RANGES, "bytes")
                    .header(header::CONTENT_LENGTH, data.len().to_string())
                    .body(Body::from(data))
                    .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
            }

            let source_path = FsPath::new(&img.path);
            match crate::media_io::probe_local_file(source_path).await {
                crate::media_io::LocalFileProbe::File(_) => {}
                crate::media_io::LocalFileProbe::Missing => {
                    cleanup_missing_image_record(state, owner.storage_type, &img).await;
                    return missing_owned_image_response(state, owner, id, image_type, true).await;
                }
                crate::media_io::LocalFileProbe::Unavailable(error) => {
                    return crate::media_io::image_unavailable_response(
                        &img.path, "metadata", &error,
                    );
                }
            }
            match render_cached_stored_image_from_path(
                state,
                user_id,
                &img.tag,
                source_path,
                source_mime,
                &q,
            )
            .await
            {
                Ok((data, mime)) => {
                    let etag = img.tag.clone();
                    Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_TYPE, mime)
                        .header(header::ETAG, quoted_etag(&etag))
                        .header(header::CACHE_CONTROL, IMAGE_CACHE_CONTROL)
                        .header(header::ACCEPT_RANGES, "bytes")
                        .body(Body::from(data))
                        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
                }
                Err(error) => crate::media_io::image_render_error_response(&img.path, error),
            }
        }
        None if owner.storage_type == "Library" => fallback_library_image_response(
            state,
            item_id,
            image_type,
            index,
            true,
            &q,
            request_headers,
        )
        .await
        .unwrap_or_else(|| missing_image_response(id, image_type, true)),
        None => missing_owned_image_response(state, owner, id, image_type, true).await,
    }
}

pub(super) async fn serve_unresolved_item_image(
    state: &ApiState,
    user_id: Uuid,
    id: &str,
    include_body: bool,
    q: &ImageQuery,
    request_headers: &HeaderMap,
) -> Response {
    let response = serve_person_image(state, user_id, id, include_body, q, request_headers).await;
    if response.status() == StatusCode::NOT_FOUND {
        return unresolved_item_image_response(id, include_body);
    }
    response
}

pub(super) async fn serve_image_head(
    state: &ApiState,
    user_id: Uuid,
    id: &str,
    image_type: &str,
    index: i32,
    q: ImageQuery,
    request_headers: &HeaderMap,
) -> Response {
    let q = q.normalized();
    let item_id = match resolve_media_resource_id_cached(&state.inner, id).await {
        Ok(Some(item_id)) => item_id,
        Ok(None) => {
            return serve_unresolved_item_image(state, user_id, id, false, &q, request_headers)
                .await;
        }
        Err(error) => return error.into_response(),
    };

    let owner = match require_image_owner_access(state, user_id, item_id).await {
        Ok(owner) => owner,
        Err(error) => return error.into_response(),
    };

    if owner.is_item() && image_type.eq_ignore_ascii_case("Chapter") {
        match serve_chapter_image(state, user_id, item_id, index, &q, request_headers, false).await
        {
            Ok(Some(response)) => return response,
            Ok(None) => {}
            Err(error) => return error.into_response(),
        }
    }

    let image_type = canonical_image_type(image_type);
    let image_type = image_type.as_str();
    let row = match emby_db::repo::images::get_owner_image(
        &state.db,
        owner.storage_type,
        owner.storage_id,
        image_type,
        index,
    )
    .await
    {
        Ok(row) => row,
        Err(error) => return error.into_response(),
    };

    match row {
        Some(img) => {
            if let Some(response) = not_modified_image_response(request_headers, &img.tag) {
                return response;
            }
            if q.needs_render() {
                let source_mime = img
                    .format
                    .as_deref()
                    .map(format_to_mime)
                    .unwrap_or("image/jpeg");
                if let Some((data, mime)) =
                    read_cached_rendered_image_for_source(state, &img.tag, source_mime, &q).await
                {
                    return Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_TYPE, mime)
                        .header(header::ETAG, quoted_etag(&img.tag))
                        .header(header::CACHE_CONTROL, IMAGE_CACHE_CONTROL)
                        .header(header::ACCEPT_RANGES, "bytes")
                        .header(header::CONTENT_LENGTH, data.len().to_string())
                        .body(Body::empty())
                        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
                }
                let source_path = FsPath::new(&img.path);
                match crate::media_io::probe_local_file(source_path).await {
                    crate::media_io::LocalFileProbe::File(_) => {}
                    crate::media_io::LocalFileProbe::Missing => {
                        cleanup_missing_image_record(state, owner.storage_type, &img).await;
                        return missing_owned_image_response(state, owner, id, image_type, false)
                            .await;
                    }
                    crate::media_io::LocalFileProbe::Unavailable(error) => {
                        return crate::media_io::image_unavailable_response(
                            &img.path,
                            "head_metadata",
                            &error,
                        );
                    }
                }
                let (data, mime) = match render_cached_stored_image_from_path(
                    state,
                    user_id,
                    &img.tag,
                    source_path,
                    source_mime,
                    &q,
                )
                .await
                {
                    Ok(rendered) => rendered,
                    Err(error) => {
                        return crate::media_io::image_render_error_response(&img.path, error);
                    }
                };
                return Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, mime)
                    .header(header::ETAG, quoted_etag(&img.tag))
                    .header(header::CACHE_CONTROL, IMAGE_CACHE_CONTROL)
                    .header(header::ACCEPT_RANGES, "bytes")
                    .header(header::CONTENT_LENGTH, data.len().to_string())
                    .body(Body::empty())
                    .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
            }
            match crate::media_io::probe_local_file(FsPath::new(&img.path)).await {
                crate::media_io::LocalFileProbe::File(_) => {}
                crate::media_io::LocalFileProbe::Missing => {
                    cleanup_missing_image_record(state, owner.storage_type, &img).await;
                    return missing_owned_image_response(state, owner, id, image_type, false).await;
                }
                crate::media_io::LocalFileProbe::Unavailable(error) => {
                    return crate::media_io::image_unavailable_response(
                        &img.path,
                        "head_metadata",
                        &error,
                    );
                }
            }
            let mime = img
                .format
                .as_deref()
                .map(format_to_mime)
                .unwrap_or("image/jpeg");
            let mut builder = Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, mime)
                .header(header::ETAG, quoted_etag(&img.tag))
                .header(header::CACHE_CONTROL, IMAGE_CACHE_CONTROL)
                .header(header::ACCEPT_RANGES, "bytes");
            if let Some(size) = img.size {
                builder = builder.header(header::CONTENT_LENGTH, size.to_string());
            }
            builder
                .body(Body::empty())
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
        None if owner.storage_type == "Library" => fallback_library_image_response(
            state,
            item_id,
            image_type,
            index,
            false,
            &q,
            request_headers,
        )
        .await
        .unwrap_or_else(|| missing_image_response(id, image_type, false)),
        None => missing_owned_image_response(state, owner, id, image_type, false).await,
    }
}

pub(super) struct ChapterImageAsset {
    pub(super) path: PathBuf,
    pub(super) tag: String,
}

pub(super) async fn serve_chapter_image(
    state: &ApiState,
    user_id: Uuid,
    item_id: Uuid,
    index: i32,
    q: &ImageQuery,
    request_headers: &HeaderMap,
    include_body: bool,
) -> AppResult<Option<Response>> {
    let Some(asset) = chapter_image_asset(state, item_id, index).await? else {
        return Ok(None);
    };
    if let Some(response) = not_modified_image_response(request_headers, &asset.tag) {
        return Ok(Some(response));
    }

    if !q.needs_render() {
        let asset_path_display = asset.path.to_string_lossy();
        if !include_body {
            let metadata = match crate::media_io::probe_local_file(&asset.path).await {
                crate::media_io::LocalFileProbe::File(metadata) => metadata,
                crate::media_io::LocalFileProbe::Missing => return Ok(None),
                crate::media_io::LocalFileProbe::Unavailable(error) => {
                    return Ok(Some(crate::media_io::image_unavailable_response(
                        &asset_path_display,
                        "chapter_metadata",
                        &error,
                    )));
                }
            };
            return Ok(Some(
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "image/jpeg")
                    .header(header::ETAG, quoted_etag(&asset.tag))
                    .header(header::CACHE_CONTROL, IMAGE_CACHE_CONTROL)
                    .header(header::ACCEPT_RANGES, "bytes")
                    .header(header::CONTENT_LENGTH, metadata.len().to_string())
                    .body(Body::empty())
                    .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()),
            ));
        }
        let file = match tokio::fs::File::open(&asset.path).await {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Ok(Some(crate::media_io::image_unavailable_response(
                    &asset_path_display,
                    "chapter_open",
                    &error,
                )));
            }
        };
        let metadata = match file.metadata().await {
            Ok(metadata) if metadata.is_file() => metadata,
            Ok(_) => return Ok(None),
            Err(error) => {
                return Ok(Some(crate::media_io::image_unavailable_response(
                    &asset_path_display,
                    "chapter_fstat",
                    &error,
                )));
            }
        };
        return Ok(Some(
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "image/jpeg")
                .header(header::ETAG, quoted_etag(&asset.tag))
                .header(header::CACHE_CONTROL, IMAGE_CACHE_CONTROL)
                .header(header::ACCEPT_RANGES, "bytes")
                .header(header::CONTENT_LENGTH, metadata.len().to_string())
                .body(Body::from_stream(ReaderStream::new(file)))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()),
        ));
    }

    if let Some((data, mime)) =
        read_cached_rendered_image_for_source(state, &asset.tag, "image/jpeg", q).await
    {
        let mut builder = Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, mime)
            .header(header::ETAG, quoted_etag(&asset.tag))
            .header(header::CACHE_CONTROL, IMAGE_CACHE_CONTROL)
            .header(header::ACCEPT_RANGES, "bytes");
        if !include_body {
            builder = builder.header(header::CONTENT_LENGTH, data.len().to_string());
        }
        return Ok(Some(
            if include_body {
                builder.body(Body::from(data))
            } else {
                builder.body(Body::empty())
            }
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()),
        ));
    }

    let (data, mime) = match render_cached_stored_image_from_path(
        state,
        user_id,
        &asset.tag,
        &asset.path,
        "image/jpeg",
        q,
    )
    .await
    {
        Ok(rendered) => rendered,
        Err(error) => {
            return Ok(Some(crate::media_io::image_render_error_response(
                &asset.path.to_string_lossy(),
                error,
            )));
        }
    };
    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, mime)
        .header(header::ETAG, quoted_etag(&asset.tag))
        .header(header::CACHE_CONTROL, IMAGE_CACHE_CONTROL)
        .header(header::ACCEPT_RANGES, "bytes");
    if !include_body {
        builder = builder.header(header::CONTENT_LENGTH, data.len().to_string());
    }
    Ok(Some(
        builder
            .body(if include_body {
                Body::from(data)
            } else {
                Body::empty()
            })
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()),
    ))
}

pub(super) async fn chapter_image_asset(
    state: &ApiState,
    item_id: Uuid,
    index: i32,
) -> AppResult<Option<ChapterImageAsset>> {
    let Some(index) = usize::try_from(index).ok() else {
        return Ok(None);
    };
    let Some(item) = emby_db::repo::items::get_by_id(&state.db, item_id).await? else {
        return Ok(None);
    };
    let Some(chapter) = item
        .chapters
        .as_array()
        .and_then(|chapters| chapters.get(index))
    else {
        return Ok(None);
    };
    let Some(path) = chapter
        .get("ImagePath")
        .and_then(Value::as_str)
        .filter(|path| !path.is_empty())
    else {
        return Ok(None);
    };
    let path = PathBuf::from(path);
    let chapter_cache_dir = state
        .config
        .cache_dir
        .join("chapters")
        .join(item_id.to_string());
    if !path.starts_with(&chapter_cache_dir) {
        tracing::warn!(item_id = %item_id, path = %path.display(), "Ignoring chapter image outside its cache directory");
        return Ok(None);
    }
    let tag = chapter
        .get("ImageTag")
        .and_then(Value::as_str)
        .filter(|tag| !tag.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| stable_tag(&path.to_string_lossy()));
    Ok(Some(ChapterImageAsset { path, tag }))
}

pub(super) fn missing_image_response(
    owner_id: &str,
    image_type: &str,
    include_body: bool,
) -> Response {
    let message = format!("{owner_id} does not have an image of type {image_type}");
    if include_body {
        return plain_image_error_response(StatusCode::NOT_FOUND, message, true);
    }

    // HEAD preserves the representation length of the equivalent GET while
    // omitting its body.
    Response::builder()
        .status(StatusCode::NOT_FOUND)
        .header(header::CONTENT_TYPE, "text/plain")
        .header(header::CONTENT_LENGTH, message.len().to_string())
        .body(Body::empty())
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

pub(super) async fn missing_owned_image_response(
    state: &ApiState,
    owner: ImageOwner,
    owner_id_text: &str,
    image_type: &str,
    include_body: bool,
) -> Response {
    let item_type = if let Some(item_id) = owner.item_id {
        match emby_db::repo::items::get_by_id(&state.db, item_id).await {
            Ok(Some(item)) => Some(item.r#type),
            Ok(None) => None,
            Err(error) => return error.into_response(),
        }
    } else {
        None
    };

    missing_owned_image_response_for_type(
        owner.response_type(),
        item_type.as_deref(),
        owner_id_text,
        image_type,
        include_body,
    )
}

pub(super) fn missing_owned_image_response_for_type(
    owner_type: &str,
    item_type: Option<&str>,
    owner_id: &str,
    image_type: &str,
    include_body: bool,
) -> Response {
    // Emby treats a Season folder with no artwork as an ordinary missing
    // image, while a playable item or empty collection keeps its historical
    // null-reference response for a missing Primary image.
    if owner_type == "Item"
        && item_type.is_some_and(|item_type| item_type.eq_ignore_ascii_case("Season"))
    {
        return missing_image_response(owner_id, image_type, include_body);
    }
    if image_type.eq_ignore_ascii_case("Primary") {
        unresolved_item_image_response(owner_id, include_body)
    } else {
        missing_image_response(owner_id, image_type, include_body)
    }
}

pub(super) fn unresolved_item_image_response(id: &str, include_body: bool) -> Response {
    let message = if id.parse::<i64>().is_ok() || Uuid::parse_str(id).is_ok() {
        "Object reference not set to an instance of an object.".to_string()
    } else {
        "Unrecognized Guid format.".to_string()
    };
    plain_image_error_response(StatusCode::INTERNAL_SERVER_ERROR, message, include_body)
}

pub(super) fn plain_image_error_response(
    status: StatusCode,
    message: String,
    include_body: bool,
) -> Response {
    let builder = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "text/plain")
        .header(header::CONTENT_LENGTH, message.len().to_string());
    if include_body {
        builder
            .body(Body::from(message))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
    } else {
        builder
            .body(Body::empty())
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
    }
}
