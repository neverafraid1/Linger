use super::*;
use crate::media_io::{LocalFileProbe, image_unavailable_response, probe_local_file};
use bytes::Bytes;
use emby_app::image_store::ImageStoreContext;
use emby_db::repo::people::{self, ConditionalLocalImageUpdate};

pub(super) async fn list_person_images(
    state: &ApiState,
    user_id: Uuid,
    person_id: &str,
) -> AppResult<Json<Vec<Value>>> {
    let Some(record) = find_person_record_for_user(state, user_id, person_id).await? else {
        return Err(AppError::NotFound(format!("Item {person_id} not found")));
    };
    let mut path = record.image_url;
    if let (Some(local), Some(_)) = (&record.image_path, &record.person.primary_image_tag) {
        match probe_local_file(FsPath::new(local)).await {
            LocalFileProbe::File(_) => path = None,
            LocalFileProbe::Missing if path.is_none() => {
                clear_missing_portrait(state, record.person.id.as_deref(), local).await;
            }
            LocalFileProbe::Missing => {}
            LocalFileProbe::Unavailable(error) => {
                tracing::warn!(path = %local, %error, "Cannot inspect person image");
                return Err(AppError::plain_text_status(
                    503,
                    "Image temporarily unavailable",
                ));
            }
        }
    }
    let path = path.unwrap_or_else(|| format!("/Items/{person_id}/Images/Primary"));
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
        let record = match find_person_record_for_user(state, user_id, person_id).await {
            Ok(Some(record)) => record,
            Ok(None) => return (StatusCode::NOT_FOUND, "Image not found").into_response(),
            Err(error) => return error.into_response(),
        };
        if let (Some(path), Some(tag)) = (
            record.image_path.as_deref(),
            record.person.primary_image_tag.as_deref(),
        ) {
            let file = FsPath::new(path);
            let mime = file
                .extension()
                .and_then(|extension| extension.to_str())
                .map(format_to_mime)
                .unwrap_or("image/jpeg");
            let outcome = serve_local_image_file(
                state,
                user_id,
                file,
                tag,
                mime,
                include_body,
                q,
                request_headers,
            )
            .await;
            match outcome {
                LocalImageOutcome::Served(response) => return response,
                LocalImageOutcome::Unavailable(error) => {
                    return image_unavailable_response(path, "portrait_read", &error);
                }
                LocalImageOutcome::Missing if record.image_url.is_none() => {
                    clear_missing_portrait(state, record.person.id.as_deref(), path).await;
                }
                LocalImageOutcome::Missing => {}
            }
        }

        let Some(image_url) = record.image_url else {
            let seed = record
                .person
                .id
                .as_deref()
                .or(record.person.name.as_deref())
                .unwrap_or(person_id);
            let tag = stable_tag(&format!("person-primary:{seed}"));
            return person_placeholder_image_response(
                state,
                user_id,
                &tag,
                include_body,
                q,
                request_headers,
            )
            .await;
        };
        // Keep the exact missing path and tag for compare-and-set publication.
        let remote = RemotePortrait {
            identity_key: record.person.id,
            image_path: record.image_path,
            image_url,
            primary_image_tag: record.person.primary_image_tag,
        };
        match serve_remote_portrait(state, user_id, &remote, include_body, q, request_headers).await
        {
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

async fn clear_missing_portrait(state: &ApiState, identity: Option<&str>, path: &str) {
    if let Some(key) = identity
        && let Err(error) = people::clear_missing_local_image(&state.db, key, path).await
    {
        tracing::warn!(person = key, %error, "Cannot clear missing person image reference");
    }
}

/// Preserve the nullable database values separately from any derived cache tag.
pub(super) struct RemotePortrait {
    pub(super) identity_key: Option<String>,
    pub(super) image_path: Option<String>,
    pub(super) image_url: String,
    pub(super) primary_image_tag: Option<String>,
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

    /// Return false if a newer portrait won and the caller must reload it.
    async fn publish(&self, state: &ApiState, bytes: &[u8], mime: &str) -> AppResult<bool> {
        let Some(identity_key) = self.identity_key.as_deref() else {
            return Ok(true);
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
                Ok(true)
            }
            ConditionalLocalImageUpdate::Stale => {
                // Shared blobs are reclaimed by the pruner after its grace
                // period. Never unlink a path another writer may be adopting.
                remove_unreferenced_image_paths(state, &[path]).await;
                Ok(false)
            }
        }
    }
}

/// None asks the caller to resolve a newer source after dropping the download lock.
async fn serve_remote_portrait(
    state: &ApiState,
    user_id: Uuid,
    remote: &RemotePortrait,
    include_body: bool,
    q: &ImageQuery,
    request_headers: &HeaderMap,
) -> AppResult<Option<Response>> {
    let tag = remote.cache_tag();
    let cache_control = image_cache_control_for_query(q, &tag);
    let transform = query_has_dimension_bounds(q) || q.format.is_some() || q.quality.is_some();
    let needs_bytes = include_body || transform;
    if !transform
        && remote.image_path.is_none()
        && remote.primary_image_tag.is_some()
        && let Some(response) =
            not_modified_image_response_with_cache_control(request_headers, &tag, cache_control)
    {
        return Ok(Some(response));
    }

    let download_guard = if needs_bytes {
        let download_lock = state.remote_image_download_lock(remote_person_download_key(remote));
        let guard = download_lock.lock_owned().await;
        // Another request may have finished before we reached the lock, even
        // restoring a shared blob without changing any of the database fields.
        if !remote.is_current(state).await? {
            return Ok(None);
        }
        if let Some(path) = remote.image_path.as_deref()
            && matches!(
                probe_local_file(FsPath::new(path)).await,
                LocalFileProbe::File(_)
            )
        {
            return Ok(None);
        }
        Some(guard)
    } else {
        None
    };

    let download_permit = state.acquire_remote_image_download_permit().await?;
    let method = if needs_bytes {
        reqwest::Method::GET
    } else {
        reqwest::Method::HEAD
    };
    let response = request_portrait(state, method, &remote.image_url).await?;
    if !needs_bytes {
        return Ok(Some(portrait_head_response(&response, &tag, cache_control)));
    }

    let bytes = read_remote_image_bytes(response).await.map_err(|error| {
        tracing::warn!(%error, "Failed to read remote person image");
        AppError::plain_text_status(502, "Failed to read remote image")
    })?;
    drop(download_permit);
    let (width, height) = state.validate_image(&bytes).await.map_err(|error| {
        tracing::warn!(%error, "Rejecting invalid or corrupt remote person portrait");
        AppError::plain_text_status(502, "Invalid remote image")
    })?;

    // Fresh bytes retain their content identity even when publication fails.
    let content_tag = emby_metadata::images::image_content_tag(&bytes);
    let mime = format_to_mime(infer_image_format(&bytes));
    match remote.publish(state, &bytes, mime).await {
        Ok(true) => {}
        Ok(false) => return Ok(None),
        Err(error) => {
            tracing::warn!(person = ?remote.identity_key, %error, "Cannot cache remote portrait");
        }
    }
    let dims = positive_dimensions(width, height);
    if let Some(dims) = dims {
        state.cache_image_dimensions(content_tag.clone(), dims);
    }
    drop(download_guard);

    let plan = plan_render(dims, mime, q).unwrap_or(RenderPlan::Original);
    let etag_tag = effective_etag_tag(&content_tag, plan);
    let cache_control = image_cache_control_for_query(q, &content_tag);
    if let Some(response) =
        not_modified_image_response_with_cache_control(request_headers, &etag_tag, cache_control)
    {
        return Ok(Some(response));
    }
    let Some(key) = canonical_v2_cache_key(&content_tag, plan) else {
        return Ok(Some(image_bytes_response(
            Bytes::from(bytes),
            mime,
            &etag_tag,
            cache_control,
            include_body,
        )));
    };
    let result = render_or_fetch_cached_variant(
        state,
        user_id,
        key,
        plan.output_mime(mime),
        include_body,
        None,
        move || render_bytes_with_plan(bytes, mime, plan),
    )
    .await;
    Ok(Some(match result {
        Ok(hit) => hit.into_image_response(&etag_tag, cache_control, include_body),
        Err(error) => shared_render_error_response("remote portrait", error),
    }))
}

fn portrait_head_response(
    response: &reqwest::Response,
    tag: &str,
    cache_control: &'static str,
) -> Response {
    let mime = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("image/jpeg");
    let length = response
        .headers()
        .get(reqwest::header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok());
    image_response_builder(mime, tag, cache_control, length)
        .body(Body::empty())
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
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

pub(super) fn remote_person_download_key(remote: &RemotePortrait) -> String {
    let identity = remote.identity_key.as_deref().unwrap_or(&remote.image_url);
    stable_tag(&format!("remote-person:{identity}:{}", remote.image_url))
}

async fn person_placeholder_image_response(
    state: &ApiState,
    user_id: Uuid,
    tag: &str,
    include_body: bool,
    q: &ImageQuery,
    request_headers: &HeaderMap,
) -> Response {
    render_cached_placeholder_image(
        state,
        user_id,
        PlaceholderImage::Person(tag.to_owned()),
        tag,
        q,
        request_headers,
        include_body,
    )
    .await
}
