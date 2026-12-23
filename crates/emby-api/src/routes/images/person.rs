use super::*;

pub(super) async fn list_person_images(
    state: &ApiState,
    user_id: Uuid,
    person_id: &str,
) -> AppResult<Json<Vec<Value>>> {
    let Some(source) = find_person_image_source(state, user_id, person_id).await? else {
        return Err(AppError::NotFound(format!("Item {person_id} not found")));
    };
    let path = match source {
        PersonImageSource::Remote { image_url, .. } => image_url,
        PersonImageSource::Local { .. } | PersonImageSource::Placeholder { .. } => {
            format!("/Items/{person_id}/Images/Primary")
        }
    };
    Ok(Json(vec![json!({
        "ImageType": "Primary",
        "Path": path,
        "Size": 0,
    })]))
}

pub(crate) async fn serve_person_image(
    state: &ApiState,
    user_id: Uuid,
    person_id: &str,
    include_body: bool,
    q: &ImageQuery,
    request_headers: &HeaderMap,
) -> Response {
    let source = match find_person_image_source(state, user_id, person_id).await {
        Ok(Some(source)) => source,
        Ok(None) => return (StatusCode::NOT_FOUND, "Image not found").into_response(),
        Err(error) => return error.into_response(),
    };

    let (identity_key, image_url, tag) = match source {
        PersonImageSource::Local { path, tag } => {
            return serve_local_person_image(
                state,
                user_id,
                &path,
                &tag,
                include_body,
                q,
                request_headers,
            )
            .await;
        }
        PersonImageSource::Remote {
            identity_key,
            image_url,
            tag,
        } => (identity_key, image_url, tag),
        PersonImageSource::Placeholder { tag } => {
            return person_placeholder_image_response(
                state,
                person_id,
                &tag,
                include_body,
                q,
                request_headers,
            )
            .await;
        }
    };

    if let Some(response) = not_modified_image_response(request_headers, &tag) {
        return response;
    }

    // Remote person images are normally requested with a size constraint.
    // Once that variant has been rendered, serving it directly avoids first
    // downloading the upstream original again on every client cache miss.
    if let Some((data, mime)) = read_cached_rendered_image_for_unknown_remote(state, &tag, q).await
    {
        return remote_person_image_response(data, mime, &tag, include_body);
    }

    // Coalesce a cold miss for the same representation. The rendered-image
    // cache has its own lock for CPU work, but the source download happens
    // before that lock and otherwise fans out once per concurrent client.
    let download_lock = (include_body || q.needs_render())
        .then(|| state.remote_image_download_lock(remote_person_download_key(&tag, q)));
    let _download_guard = match download_lock.as_ref() {
        Some(lock) => Some(lock.lock().await),
        None => None,
    };
    if let Some((data, mime)) = read_cached_rendered_image_for_unknown_remote(state, &tag, q).await
    {
        return remote_person_image_response(data, mime, &tag, include_body);
    }

    let download_permit = match state.acquire_remote_image_download_permit().await {
        Ok(permit) => permit,
        Err(error) => return error.into_response(),
    };

    // A transformed HEAD must describe the transformed bytes, so it needs the
    // same source payload that GET uses.
    let method = if include_body || q.needs_render() {
        reqwest::Method::GET
    } else {
        reqwest::Method::HEAD
    };

    match send_remote_image_request(state, method, &image_url).await {
        Ok(resp) if resp.status().is_success() => {
            let source_mime = resp
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("image/jpeg")
                .to_string();
            let content_length = resp
                .headers()
                .get(reqwest::header::CONTENT_LENGTH)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            let data = if include_body || q.needs_render() {
                match read_remote_image_bytes(resp).await {
                    Ok(bytes) => {
                        drop(download_permit);
                        // Validate decoded image payload BEFORE persisting to
                        // disk or PostgreSQL so HTTP 200 HTML/error pages never
                        // poison `people.image_path` permanently.
                        if let Err(error) = validate_and_measure_image(state, &bytes).await {
                            tracing::warn!(
                                url = %image_url,
                                %error,
                                "Rejecting invalid or corrupt remote person portrait"
                            );
                            return (StatusCode::BAD_GATEWAY, "Invalid remote image")
                                .into_response();
                        }
                        if let Some(identity_key) = identity_key.as_deref() {
                            let format = format_from_content_type(&source_mime)
                                .unwrap_or_else(|| infer_image_format(&bytes));
                            let content_tag = emby_metadata::images::image_content_tag(&bytes);
                            match emby_metadata::images::store_image_blob(
                                &state.config.cache_dir,
                                &bytes,
                                Some(&source_mime),
                                Some(format),
                            )
                            .await
                            {
                                Ok(stored) => {
                                    let path_str = stored.path.to_string_lossy().into_owned();
                                    match emby_db::repo::people::set_local_image(
                                        &state.db,
                                        identity_key,
                                        &path_str,
                                        &content_tag,
                                    )
                                    .await
                                    {
                                        Ok(Some(old_path)) if old_path != path_str => {
                                            remove_unreferenced_image_paths(state, &[old_path])
                                                .await;
                                        }
                                        Ok(_) => {}
                                        Err(error) => {
                                            tracing::warn!(
                                                person = identity_key,
                                                %error,
                                                "Cannot persist downloaded person portrait path"
                                            );
                                        }
                                    }
                                }
                                Err(error) => {
                                    tracing::warn!(
                                        person = identity_key,
                                        %error,
                                        "Cannot cache downloaded person portrait blob locally"
                                    );
                                }
                            }
                        }
                        match render_cached_stored_image(state, &tag, bytes, &source_mime, q).await
                        {
                            Ok(rendered) => Some(rendered),
                            Err(error) => {
                                tracing::warn!(%error, "Cannot render remote person image");
                                return (StatusCode::BAD_GATEWAY, "Failed to render remote image")
                                    .into_response();
                            }
                        }
                    }
                    Err(error) => {
                        tracing::warn!(url = %image_url, %error, "Failed to read remote person image");
                        return (StatusCode::BAD_GATEWAY, "Failed to read remote image")
                            .into_response();
                    }
                }
            } else {
                None
            };
            let (content_type, content_length) = match &data {
                Some((data, mime)) => (mime.clone(), Some(data.len().to_string())),
                None => (source_mime, content_length),
            };
            let mut builder = Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, content_type)
                .header(header::ETAG, quoted_etag(&tag))
                .header(header::CACHE_CONTROL, IMAGE_CACHE_CONTROL)
                .header(header::ACCEPT_RANGES, "bytes");
            if let Some(len) = content_length {
                builder = builder.header(header::CONTENT_LENGTH, len);
            }
            if include_body {
                builder
                    .body(Body::from(data.map(|(data, _)| data).unwrap_or_default()))
                    .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
            } else {
                builder
                    .body(Body::empty())
                    .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
            }
        }
        Ok(resp) if resp.status() == reqwest::StatusCode::NOT_FOUND => {
            (StatusCode::NOT_FOUND, "Image not found").into_response()
        }
        Ok(resp) => {
            tracing::warn!(url = %image_url, status = %resp.status(), "Remote person image returned error status");
            (StatusCode::BAD_GATEWAY, "Failed to fetch remote image").into_response()
        }
        Err(error @ AppError::ValidationError(_)) => error.into_response(),
        Err(error) => {
            tracing::warn!(url = %image_url, %error, "Failed to fetch remote person image");
            (StatusCode::BAD_GATEWAY, "Failed to fetch remote image").into_response()
        }
    }
}

pub(super) fn remote_person_download_key(tag: &str, q: &ImageQuery) -> String {
    stable_tag(&format!(
        "remote-person:{tag}:{}:{}:{}:{}:{}:{}",
        q.width.unwrap_or(0),
        q.height.unwrap_or(0),
        q.max_width.unwrap_or(0),
        q.max_height.unwrap_or(0),
        q.quality.unwrap_or(0),
        q.format.as_deref().unwrap_or_default(),
    ))
}

pub(super) fn remote_person_image_response(
    data: Vec<u8>,
    mime: String,
    tag: &str,
    include_body: bool,
) -> Response {
    let builder = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, mime)
        .header(header::ETAG, quoted_etag(tag))
        .header(header::CACHE_CONTROL, IMAGE_CACHE_CONTROL)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_LENGTH, data.len().to_string());
    if include_body {
        builder
            .body(Body::from(data))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
    } else {
        builder
            .body(Body::empty())
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
    }
}

pub(super) enum PersonImageSource {
    Local {
        path: String,
        tag: String,
    },
    Remote {
        identity_key: Option<String>,
        image_url: String,
        tag: String,
    },
    Placeholder {
        tag: String,
    },
}

pub(super) async fn find_person_image_source(
    state: &ApiState,
    user_id: Uuid,
    person_id: &str,
) -> AppResult<Option<PersonImageSource>> {
    let Some(record) = find_person_record_for_user(state, user_id, person_id).await? else {
        return Ok(None);
    };
    if let (Some(path), Some(tag)) = (
        record.image_path.as_deref(),
        record.person.primary_image_tag.as_deref(),
    ) {
        match crate::media_io::probe_local_file(FsPath::new(path)).await {
            crate::media_io::LocalFileProbe::File(_) => {
                return Ok(Some(PersonImageSource::Local {
                    path: path.to_owned(),
                    tag: tag.to_owned(),
                }));
            }
            crate::media_io::LocalFileProbe::Missing => {
                if let Some(identity_key) = record.person.id.as_deref()
                    && let Err(error) = emby_db::repo::people::clear_missing_local_image(
                        &state.db,
                        identity_key,
                        path,
                    )
                    .await
                {
                    tracing::warn!(person = identity_key, %error, "Cannot clear missing person image reference");
                }
            }
            crate::media_io::LocalFileProbe::Unavailable(error) => {
                tracing::warn!(
                    path,
                    kind = ?error.kind(),
                    %error,
                    "Person image path temporarily unavailable; preserving database reference"
                );
                return Err(AppError::PlainText {
                    status: StatusCode::SERVICE_UNAVAILABLE,
                    message: "Image temporarily unavailable".into(),
                });
            }
        }
    }
    if let Some(image_url) = record.image_url {
        let tag = record
            .person
            .primary_image_tag
            .unwrap_or_else(|| stable_tag(&image_url));
        return Ok(Some(PersonImageSource::Remote {
            identity_key: record.person.id,
            image_url,
            tag,
        }));
    }

    let seed = record
        .person
        .id
        .as_deref()
        .or(record.person.name.as_deref())
        .unwrap_or(person_id);
    Ok(Some(PersonImageSource::Placeholder {
        tag: stable_tag(&format!("person-primary:{seed}")),
    }))
}

pub(super) async fn serve_local_person_image(
    state: &ApiState,
    user_id: Uuid,
    path: &str,
    tag: &str,
    include_body: bool,
    q: &ImageQuery,
    request_headers: &HeaderMap,
) -> Response {
    if let Some(response) = not_modified_image_response(request_headers, tag) {
        return response;
    }
    let source_mime = FsPath::new(path)
        .extension()
        .and_then(|extension| extension.to_str())
        .map(format_to_mime)
        .unwrap_or("image/jpeg");
    if !q.needs_render() {
        if !include_body {
            let size = match crate::media_io::probe_local_file(FsPath::new(path)).await {
                crate::media_io::LocalFileProbe::File(metadata) => metadata.len(),
                crate::media_io::LocalFileProbe::Missing => {
                    return (StatusCode::NOT_FOUND, "Image not found").into_response();
                }
                crate::media_io::LocalFileProbe::Unavailable(error) => {
                    return crate::media_io::image_unavailable_response(path, "metadata", &error);
                }
            };
            return Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, source_mime)
                .header(header::ETAG, quoted_etag(tag))
                .header(header::CACHE_CONTROL, IMAGE_CACHE_CONTROL)
                .header(header::ACCEPT_RANGES, "bytes")
                .header(header::CONTENT_LENGTH, size.to_string())
                .body(Body::empty())
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
        }
        let file = match tokio::fs::File::open(path).await {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return (StatusCode::NOT_FOUND, "Image not found").into_response();
            }
            Err(error) => {
                tracing::warn!(path, kind = ?error.kind(), %error, "Person image open I/O error");
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Image temporarily unavailable",
                )
                    .into_response();
            }
        };
        let size = match file.metadata().await {
            Ok(metadata) if metadata.is_file() => metadata.len(),
            Ok(_) => return (StatusCode::NOT_FOUND, "Image not found").into_response(),
            Err(error) => {
                tracing::warn!(path, kind = ?error.kind(), %error, "Person image fstat I/O error");
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Image temporarily unavailable",
                )
                    .into_response();
            }
        };
        return Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, source_mime)
            .header(header::ETAG, quoted_etag(tag))
            .header(header::CACHE_CONTROL, IMAGE_CACHE_CONTROL)
            .header(header::ACCEPT_RANGES, "bytes")
            .header(header::CONTENT_LENGTH, size.to_string())
            .body(Body::from_stream(ReaderStream::new(file)))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    }
    if let Some((data, mime)) =
        read_cached_rendered_image_for_source(state, tag, source_mime, q).await
    {
        let builder = Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, mime)
            .header(header::ETAG, quoted_etag(tag))
            .header(header::CACHE_CONTROL, IMAGE_CACHE_CONTROL)
            .header(header::ACCEPT_RANGES, "bytes")
            .header(header::CONTENT_LENGTH, data.len().to_string());
        return if include_body {
            builder
                .body(Body::from(data))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
        } else {
            builder
                .body(Body::empty())
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
        };
    }
    let (data, mime) = match render_cached_stored_image_from_path(
        state,
        user_id,
        tag,
        FsPath::new(path),
        source_mime,
        q,
    )
    .await
    {
        Ok(rendered) => rendered,
        Err(error) => return crate::media_io::image_render_error_response(path, error),
    };
    let builder = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, mime)
        .header(header::ETAG, quoted_etag(tag))
        .header(header::CACHE_CONTROL, IMAGE_CACHE_CONTROL)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_LENGTH, data.len().to_string());
    if include_body {
        builder
            .body(Body::from(data))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
    } else {
        builder
            .body(Body::empty())
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
    }
}

pub(super) async fn person_placeholder_image_response(
    state: &ApiState,
    _person_id: &str,
    tag: &str,
    include_body: bool,
    q: &ImageQuery,
    request_headers: &HeaderMap,
) -> Response {
    if let Some(response) = not_modified_image_response(request_headers, tag) {
        return response;
    }
    let (data, mime) = match render_cached_placeholder_image(
        state,
        tag,
        PlaceholderImage::Person(tag.to_string()),
        q,
    )
    .await
    {
        Ok(rendered) => rendered,
        Err(error) => {
            tracing::warn!(%error, "Cannot render person placeholder image");
            return (StatusCode::INTERNAL_SERVER_ERROR, "Failed to render image").into_response();
        }
    };
    let builder = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, mime)
        .header(header::ETAG, quoted_etag(tag))
        .header(header::CACHE_CONTROL, IMAGE_CACHE_CONTROL)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_LENGTH, data.len().to_string());
    if include_body {
        builder
            .body(Body::from(data))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
    } else {
        builder
            .body(Body::empty())
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
    }
}

pub(super) fn build_person_placeholder_png(seed: &str) -> Vec<u8> {
    let tag = stable_tag(seed);
    let bytes = tag.as_bytes();
    let width = 300;
    let height = 450;
    let color = |idx: usize, base: u8, span: u8| {
        base.saturating_add(bytes.get(idx).copied().unwrap_or(b'0') % span)
    };
    let base = [color(0, 42, 62), color(5, 48, 58), color(10, 56, 54)];
    let accent = [color(3, 112, 90), color(8, 118, 86), color(13, 126, 78)];
    let img = image::ImageBuffer::from_fn(width, height, |x, y| {
        let mix = (((x * 255) / width + (y * 255) / height) / 2) as u8;
        let center_x = width / 2;
        let head_center_y = height / 3;
        let dx = x.abs_diff(center_x);
        let dy = y.abs_diff(head_center_y);
        let head = dx * dx + dy * dy < 54 * 54;
        let body = y > height / 2 && x > width / 5 && x < width - width / 5;
        let mut px = [
            base[0].saturating_add(((accent[0] as u16 * mix as u16) / 640) as u8),
            base[1].saturating_add(((accent[1] as u16 * mix as u16) / 640) as u8),
            base[2].saturating_add(((accent[2] as u16 * mix as u16) / 640) as u8),
            255,
        ];
        if head || body {
            px[0] = px[0].saturating_add(32);
            px[1] = px[1].saturating_add(32);
            px[2] = px[2].saturating_add(32);
        }
        image::Rgba(px)
    });
    let mut cursor = std::io::Cursor::new(Vec::new());
    if image::DynamicImage::ImageRgba8(img)
        .write_to(&mut cursor, image::ImageFormat::Png)
        .is_ok()
    {
        return cursor.into_inner();
    }
    Vec::new()
}
