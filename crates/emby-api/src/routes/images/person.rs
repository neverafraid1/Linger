use super::*;
use emby_app::image_store::ImageStoreContext;
use emby_db::repo::people::{self, ConditionalLocalImageUpdate};

pub(super) async fn list_person_images(
    state: &ApiState,
    user_id: Uuid,
    person_id: &str,
) -> AppResult<Json<Vec<Value>>> {
    let Some(source) = find_person_image_source(state, user_id, person_id).await? else {
        return Err(AppError::NotFound(format!("Item {person_id} not found")));
    };
    let path = match source {
        PersonImageSource::Remote(portrait) => portrait.image_url,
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
    // A stale download releases its lock before we resolve the current portrait.
    // Bound retries if another writer keeps changing the remote source.
    for _ in 0..2 {
        let source = match find_person_image_source(state, user_id, person_id).await {
            Ok(Some(source)) => source,
            Ok(None) => return (StatusCode::NOT_FOUND, "Image not found").into_response(),
            Err(error) => return error.into_response(),
        };
        let remote = match source {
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
            PersonImageSource::Remote(portrait) => portrait,
        };
        match serve_remote_portrait(state, &remote, include_body, q, request_headers).await {
            Ok(Some(response)) => return response,
            Ok(None) => continue,
            Err(error) => return error.into_response(),
        }
    }
    (
        StatusCode::SERVICE_UNAVAILABLE,
        "Portrait changed during download",
    )
        .into_response()
}

/// Preserve the nullable database values separately from any derived cache tag.
struct RemotePortrait {
    identity_key: Option<String>,
    image_path: Option<String>,
    image_url: String,
    primary_image_tag: Option<String>,
}

impl RemotePortrait {
    fn cache_tag(&self) -> String {
        // A tag belonging to a missing local file cannot identify remote bytes.
        self.primary_image_tag
            .as_ref()
            .filter(|_| self.image_path.is_none())
            .cloned()
            .unwrap_or_else(|| stable_tag(&self.image_url))
    }

    async fn is_current(&self, state: &ApiState) -> AppResult<bool> {
        let Some(key) = self.identity_key.as_deref() else {
            return Ok(true);
        };
        let current = people::get_by_identity(&state.db, key).await?;
        Ok(current.is_some_and(|row| {
            row.image_path == self.image_path
                && row.image_url.as_deref() == Some(self.image_url.as_str())
                && row.primary_image_tag == self.primary_image_tag
        }))
    }

    /// Return the published content tag, or None if a newer portrait won.
    async fn publish(
        &self,
        state: &ApiState,
        bytes: &[u8],
        mime: &str,
    ) -> AppResult<Option<String>> {
        let Some(identity_key) = self.identity_key.as_deref() else {
            return Ok(Some(self.cache_tag()));
        };
        let format = format_from_content_type(mime).unwrap_or_else(|| infer_image_format(bytes));
        let stored = emby_metadata::images::store_image_blob(
            &state.config.cache_dir,
            bytes,
            Some(mime),
            Some(format),
        )
        .await?;
        let path = stored.path.to_string_lossy().into_owned();
        let result = people::set_local_image_if_unchanged(
            &state.db,
            identity_key,
            self.image_path.as_deref(),
            Some(self.image_url.as_str()),
            self.primary_image_tag.as_deref(),
            &path,
            &stored.tag,
        )
        .await?;
        match result {
            ConditionalLocalImageUpdate::Updated(previous) => {
                if let Some(old_path) = previous.filter(|old| old != &path) {
                    remove_unreferenced_image_paths(state, &[old_path]).await;
                }
                Ok(Some(stored.tag))
            }
            ConditionalLocalImageUpdate::Stale => {
                // Shared blobs are reclaimed by the pruner after its grace
                // period. Never unlink a path another writer may be adopting.
                remove_unreferenced_image_paths(state, &[path]).await;
                Ok(None)
            }
        }
    }
}

/// None asks the caller to resolve a newer source after dropping the download lock.
async fn serve_remote_portrait(
    state: &ApiState,
    remote: &RemotePortrait,
    include_body: bool,
    q: &ImageQuery,
    request_headers: &HeaderMap,
) -> AppResult<Option<Response>> {
    let tag = remote.cache_tag();
    if let Some(response) = not_modified_image_response(request_headers, &tag) {
        return Ok(Some(response));
    }
    if let Some((data, mime)) = read_cached_rendered_image_for_unknown_remote(state, &tag, q).await
    {
        return Ok(Some(image_bytes_response(data, &mime, &tag, include_body)));
    }

    // Transformed HEAD requests need the original bytes as well.
    let needs_bytes = include_body || q.needs_render();
    let download_lock =
        needs_bytes.then(|| state.remote_image_download_lock(remote_person_download_key(&tag, q)));
    let (_download_guard, waited) = match download_lock.as_ref() {
        None => (None, false),
        Some(lock) => match lock.try_lock() {
            Ok(guard) => (Some(guard), false),
            Err(_) => (Some(lock.lock().await), true),
        },
    };
    // A preceding download publishes under the content tag. Its waiter must
    // reload that local portrait before looking up the old remote tag again.
    if waited && !remote.is_current(state).await? {
        return Ok(None);
    }
    if waited
        && let Some((data, mime)) =
            read_cached_rendered_image_for_unknown_remote(state, &tag, q).await
    {
        return Ok(Some(image_bytes_response(data, &mime, &tag, include_body)));
    }

    let download_permit = state.acquire_remote_image_download_permit().await?;
    let method = if needs_bytes {
        reqwest::Method::GET
    } else {
        reqwest::Method::HEAD
    };
    let response = request_portrait(state, method, &remote.image_url).await?;
    let mime = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("image/jpeg")
        .to_owned();
    if !needs_bytes {
        let length = response
            .headers()
            .get(reqwest::header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<u64>().ok());
        return Ok(Some(
            image_response_builder(&mime, &tag, length)
                .body(Body::empty())
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()),
        ));
    }

    let bytes = read_remote_image_bytes(response).await.map_err(|error| {
        tracing::warn!(%error, "Failed to read remote person image");
        AppError::plain_text_status(502, "Failed to read remote image")
    })?;
    drop(download_permit);
    state.validate_image(&bytes).await.map_err(|error| {
        tracing::warn!(%error, "Rejecting invalid or corrupt remote person portrait");
        AppError::plain_text_status(502, "Invalid remote image")
    })?;

    let tag = match remote.publish(state, &bytes, &mime).await {
        Ok(Some(content_tag)) => content_tag,
        Ok(None) => return Ok(None),
        Err(error) => {
            tracing::warn!(person = ?remote.identity_key, %error, "Cannot cache remote portrait");
            tag
        }
    };
    let (data, mime) = render_cached_stored_image(state, &tag, bytes, &mime, q)
        .await
        .map_err(|error| {
            tracing::warn!(%error, "Cannot render remote person image");
            AppError::plain_text_status(502, "Failed to render remote image")
        })?;
    Ok(Some(image_bytes_response(data, &mime, &tag, include_body)))
}

async fn request_portrait(
    state: &ApiState,
    method: reqwest::Method,
    url: &str,
) -> AppResult<reqwest::Response> {
    match send_remote_image_request(state, method, url).await {
        Ok(response) if response.status().is_success() => return Ok(response),
        Ok(response) if response.status() == reqwest::StatusCode::NOT_FOUND => {
            return Err(AppError::plain_text_status(404, "Image not found"));
        }
        Ok(response) => {
            tracing::warn!(status = %response.status(), "Remote portrait request failed");
        }
        Err(error @ AppError::ValidationError(_)) => return Err(error),
        Err(error) => tracing::warn!(%error, "Failed to fetch remote person image"),
    }
    Err(AppError::plain_text_status(
        502,
        "Failed to fetch remote image",
    ))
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

enum PersonImageSource {
    Local { path: String, tag: String },
    Remote(RemotePortrait),
    Placeholder { tag: String },
}

async fn find_person_image_source(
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
                // When a remote fallback exists, replace the missing path and
                // tag together at publication using this exact observation.
                if record.image_url.is_none()
                    && let Some(identity_key) = record.person.id.as_deref()
                    && let Err(error) =
                        people::clear_missing_local_image(&state.db, identity_key, path).await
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
        return Ok(Some(PersonImageSource::Remote(RemotePortrait {
            identity_key: record.person.id,
            image_path: record.image_path,
            image_url,
            primary_image_tag: record.person.primary_image_tag,
        })));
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
    let fs_path = FsPath::new(path);
    let source_mime = fs_path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(format_to_mime)
        .unwrap_or("image/jpeg");
    serve_local_image_file(
        state,
        user_id,
        fs_path,
        tag,
        source_mime,
        include_body,
        q,
        request_headers,
    )
    .await
    .unwrap_or_else(|| (StatusCode::NOT_FOUND, "Image not found").into_response())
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
    image_bytes_response(data, &mime, tag, include_body)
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
