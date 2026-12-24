use super::*;
use crate::media_io::{LocalFileProbe, probe_local_file};
use emby_db::models::ImageRow;

pub(super) async fn list_item_images(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
) -> AppResult<impl IntoResponse> {
    let Some(request_id) = parse_media_id(&id) else {
        return list_person_images(&state, auth.user_id, &id).await;
    };
    if resolve_media_resource_kind_cached(&state.inner, request_id).await?
        == Some(emby_core::state::MediaResourceKind::Person)
    {
        return list_person_images(&state, auth.user_id, &id).await;
    }
    let owner = require_image_owner_access(&state, auth.user_id, request_id).await?;
    let rows = listed_owner_images(&state, owner).await?;
    let mut items = Vec::with_capacity(rows.len());
    for image in rows {
        items.push(image.info().await);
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

struct ListedImage {
    row: ImageRow,
    available: bool,
}

impl ListedImage {
    async fn info(&self) -> Value {
        let row = &self.row;
        // Emby exposes ImageInfo.Size as its DTO default for readable artwork.
        let mut item = json!({
            "ImageType": row.image_type,
            "Path": row.path,
            "Size": if self.available { 0 } else { row.size.unwrap_or(0) },
        });
        if image_info_includes_index(&row.image_type) {
            item["ImageIndex"] = json!(row.image_index);
        }
        if !self.available {
            return item;
        }
        if let Some(filename) = local_image_filename(&row.path) {
            item["Filename"] = Value::String(filename);
        }
        if let Some((width, height)) = image_info_dimensions(row).await {
            item["Height"] = json!(height);
            item["Width"] = json!(width);
        }
        item
    }
}

async fn inspect_owner_images(
    state: &ApiState,
    owner: ImageOwner,
) -> AppResult<(Vec<ListedImage>, Vec<ImageRow>)> {
    let rows = emby_db::repo::images::list_owner_images_ordered(
        &state.db,
        owner.storage_type,
        owner.storage_id,
    )
    .await?;
    let mut listed = Vec::with_capacity(rows.len());
    let mut missing = Vec::new();
    for row in rows {
        let available = match probe_local_file(FsPath::new(&row.path)).await {
            LocalFileProbe::File(_) => true,
            LocalFileProbe::Missing => {
                missing.push(row);
                continue;
            }
            LocalFileProbe::Unavailable(error) => {
                tracing::warn!(path = %row.path, %error, "Cannot inspect stored image path");
                false
            }
        };
        listed.push(ListedImage { row, available });
    }
    Ok((listed, missing))
}

async fn listed_owner_images(state: &ApiState, owner: ImageOwner) -> AppResult<Vec<ListedImage>> {
    let (listed, missing) = inspect_owner_images(state, owner).await?;
    if missing.is_empty() {
        return Ok(listed);
    }

    let mut removed = false;
    for row in missing {
        match emby_db::repo::images::delete_missing_file_record(
            &state.db,
            row.id,
            &row.path,
            owner.storage_type,
            owner.storage_id,
        )
        .await
        {
            Ok(deleted) => removed |= deleted,
            Err(error) => {
                tracing::warn!(image_id = row.id, %error, "Cannot remove stale image record");
            }
        }
    }
    if removed {
        state.invalidate_media_read_cache().await;
    }
    // Deletion compacts indexes. Even a failed comparison can mean another
    // request already deleted or replaced the row, so read one final snapshot.
    let (current, _) = inspect_owner_images(state, owner).await?;
    Ok(current)
}

pub(super) fn image_info_includes_index(image_type: &str) -> bool {
    image_type.eq_ignore_ascii_case("Backdrop")
}

pub(super) fn local_image_filename(path: &str) -> Option<String> {
    (!path.starts_with("http://") && !path.starts_with("https://"))
        .then(|| FsPath::new(path).file_name()?.to_str().map(str::to_owned))
        .flatten()
}

pub(super) async fn image_info_dimensions(row: &ImageRow) -> Option<(i32, i32)> {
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

pub(super) async fn serve_item_image(
    method: Method,
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    headers: HeaderMap,
    Path((id, image_type)): Path<(String, String)>,
    Query(q): Query<ImageQuery>,
) -> Response {
    serve_image(
        &state,
        auth.user_id,
        &id,
        &image_type,
        0,
        q,
        &headers,
        method != Method::HEAD,
    )
    .await
}

pub(super) async fn serve_item_image_by_index(
    method: Method,
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    headers: HeaderMap,
    Path((id, image_type, index)): Path<(String, String, i32)>,
    Query(q): Query<ImageQuery>,
) -> Response {
    serve_image(
        &state,
        auth.user_id,
        &id,
        &image_type,
        index,
        q,
        &headers,
        method != Method::HEAD,
    )
    .await
}

type ImageParamsPath = (
    String,
    String,
    i32,
    String,
    String,
    String,
    String,
    String,
    String,
);

type ImagePlayedPercentagePath = (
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
);

pub(super) async fn serve_item_image_with_params(
    method: Method,
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    headers: HeaderMap,
    Path((id, image_type, index, _tag, format, max_width, max_height, _pct, _unplayed)): Path<
        ImageParamsPath,
    >,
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
        method != Method::HEAD,
    )
    .await
}

pub(super) async fn serve_item_image_with_played_percentage(
    method: Method,
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    headers: HeaderMap,
    Path((id, image_type, index, _tag, format, max_width, max_height, _pct, _unplayed, _played)): Path<
        ImagePlayedPercentagePath,
    >,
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
        method != Method::HEAD,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn serve_image(
    state: &ApiState,
    user_id: Uuid,
    id: &str,
    image_type: &str,
    index: i32,
    q: ImageQuery,
    request_headers: &HeaderMap,
    include_body: bool,
) -> Response {
    let q = q.normalized();
    let Some(item_id) = parse_media_id(id) else {
        return serve_unresolved_item_image(state, user_id, id, include_body, &q, request_headers)
            .await;
    };
    match resolve_media_resource_kind_cached(&state.inner, item_id).await {
        Ok(Some(emby_core::state::MediaResourceKind::Person)) | Ok(None) => {
            return serve_unresolved_item_image(
                state,
                user_id,
                id,
                include_body,
                &q,
                request_headers,
            )
            .await;
        }
        Ok(Some(_)) => {}
        Err(error) => return error.into_response(),
    }

    let owner = match require_image_owner_access(state, user_id, item_id).await {
        Ok(owner) => owner,
        Err(error) => return error.into_response(),
    };

    if owner.is_item() && image_type.eq_ignore_ascii_case("Chapter") {
        match serve_chapter_image(
            state,
            user_id,
            item_id,
            index,
            &q,
            request_headers,
            include_body,
        )
        .await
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
            let source_mime = img
                .format
                .as_deref()
                .map(format_to_mime)
                .unwrap_or("image/jpeg");
            let source_path = FsPath::new(&img.path);
            if !q.needs_render() {
                if !include_body {
                    let metadata = match crate::media_io::probe_local_file(source_path).await {
                        crate::media_io::LocalFileProbe::File(metadata) => metadata,
                        crate::media_io::LocalFileProbe::Missing => {
                            cleanup_missing_image_record(state, owner.storage_type, &img).await;
                            return missing_owned_image_response(
                                state, owner, id, image_type, false,
                            )
                            .await;
                        }
                        crate::media_io::LocalFileProbe::Unavailable(error) => {
                            return crate::media_io::image_unavailable_response(
                                &img.path,
                                "head_metadata",
                                &error,
                            );
                        }
                    };
                    let content_length = img
                        .size
                        .filter(|size| *size >= 0)
                        .map(|size| size as u64)
                        .unwrap_or_else(|| metadata.len());
                    return image_response_builder(source_mime, &img.tag, Some(content_length))
                        .body(Body::empty())
                        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
                }
                let file = match tokio::fs::File::open(source_path).await {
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
                return image_response_builder(source_mime, &img.tag, Some(content_length))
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
                return image_bytes_response(data, &mime, &img.tag, include_body);
            }

            match crate::media_io::probe_local_file(source_path).await {
                crate::media_io::LocalFileProbe::File(_) => {}
                crate::media_io::LocalFileProbe::Missing => {
                    cleanup_missing_image_record(state, owner.storage_type, &img).await;
                    return missing_owned_image_response(
                        state,
                        owner,
                        id,
                        image_type,
                        include_body,
                    )
                    .await;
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
                Ok((data, mime)) => image_bytes_response(data, &mime, &img.tag, include_body),
                Err(error) => crate::media_io::image_render_error_response(&img.path, error),
            }
        }
        None if owner.storage_type == "Library" => fallback_library_image_response(
            state,
            item_id,
            image_type,
            index,
            include_body,
            &q,
            request_headers,
        )
        .await
        .unwrap_or_else(|| missing_image_response(id, image_type, include_body)),
        None => missing_owned_image_response(state, owner, id, image_type, include_body).await,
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

#[allow(clippy::too_many_arguments)]
pub(super) async fn serve_local_image_file(
    state: &ApiState,
    user_id: Uuid,
    path: &FsPath,
    tag: &str,
    source_mime: &str,
    include_body: bool,
    q: &ImageQuery,
    request_headers: &HeaderMap,
) -> Option<Response> {
    if let Some(response) = not_modified_image_response(request_headers, tag) {
        return Some(response);
    }
    let path_display = path.to_string_lossy();
    if !q.needs_render() {
        if !include_body {
            let metadata = match crate::media_io::probe_local_file(path).await {
                crate::media_io::LocalFileProbe::File(metadata) => metadata,
                crate::media_io::LocalFileProbe::Missing => return None,
                crate::media_io::LocalFileProbe::Unavailable(error) => {
                    return Some(crate::media_io::image_unavailable_response(
                        &path_display,
                        "metadata",
                        &error,
                    ));
                }
            };
            return Some(
                image_response_builder(source_mime, tag, Some(metadata.len()))
                    .body(Body::empty())
                    .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()),
            );
        }
        let file = match tokio::fs::File::open(path).await {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
            Err(error) => {
                return Some(crate::media_io::image_unavailable_response(
                    &path_display,
                    "open",
                    &error,
                ));
            }
        };
        let metadata = match file.metadata().await {
            Ok(metadata) if metadata.is_file() => metadata,
            Ok(_) => return None,
            Err(error) => {
                return Some(crate::media_io::image_unavailable_response(
                    &path_display,
                    "fstat",
                    &error,
                ));
            }
        };
        return Some(
            image_response_builder(source_mime, tag, Some(metadata.len()))
                .body(Body::from_stream(ReaderStream::new(file)))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()),
        );
    }
    if let Some((data, mime)) =
        read_cached_rendered_image_for_source(state, tag, source_mime, q).await
    {
        return Some(image_bytes_response(data, &mime, tag, include_body));
    }
    match render_cached_stored_image_from_path(state, user_id, tag, path, source_mime, q).await {
        Ok((data, mime)) => Some(image_bytes_response(data, &mime, tag, include_body)),
        Err(error) => Some(crate::media_io::image_render_error_response(
            &path_display,
            error,
        )),
    }
}

pub(super) struct ChapterImageAsset {
    pub(super) path: PathBuf,
    pub(super) tag: String,
}

pub(super) async fn serve_chapter_image(
    state: &ApiState,
    user_id: Uuid,
    item_id: i64,
    index: i32,
    q: &ImageQuery,
    request_headers: &HeaderMap,
    include_body: bool,
) -> AppResult<Option<Response>> {
    let Some(asset) = chapter_image_asset(state, item_id, index).await? else {
        return Ok(None);
    };
    Ok(serve_local_image_file(
        state,
        user_id,
        &asset.path,
        &asset.tag,
        "image/jpeg",
        include_body,
        q,
        request_headers,
    )
    .await)
}

pub(super) async fn chapter_image_asset(
    state: &ApiState,
    item_id: i64,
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
    plain_image_error_response(
        StatusCode::NOT_FOUND,
        format!("{owner_id} does not have an image of type {image_type}"),
        include_body,
    )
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
    let message = if is_well_formed_media_id(id) {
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
