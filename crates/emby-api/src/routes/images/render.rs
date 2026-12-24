use super::*;
use crate::media_io::image_unavailable_response;
use crate::state::{CachedRenderedImage, InflightRenderJob, InflightRenderJoin, SharedRenderError};
use bytes::Bytes;
use std::io::ErrorKind;

pub(crate) fn format_to_mime(format: &str) -> &'static str {
    match format.to_lowercase().as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "bmp" => "image/bmp",
        _ => "image/jpeg",
    }
}

pub(super) fn quoted_etag(tag: &str) -> String {
    format!("\"{tag}\"")
}

pub(super) fn image_response_builder(
    content_type: &str,
    etag_tag: &str,
    cache_control: &'static str,
    content_length: Option<u64>,
) -> axum::http::response::Builder {
    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::ETAG, quoted_etag(etag_tag))
        .header(header::CACHE_CONTROL, cache_control)
        .header(header::ACCEPT_RANGES, "bytes");
    if let Some(len) = content_length {
        builder = builder.header(header::CONTENT_LENGTH, len.to_string());
    }
    builder
}

pub(super) fn image_bytes_response(
    data: Bytes,
    mime: &str,
    etag_tag: &str,
    cache_control: &'static str,
    include_body: bool,
) -> Response {
    image_response_builder(mime, etag_tag, cache_control, Some(data.len() as u64))
        .body(if include_body {
            Body::from(data)
        } else {
            Body::empty()
        })
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

// runtime-guard: allow-blocking(spawn_blocking-image-reader)
pub(super) fn read_image_source_for_render_blocking(path: &FsPath) -> std::io::Result<Vec<u8>> {
    let mut file = std::fs::File::open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(std::io::Error::new(
            ErrorKind::NotFound,
            "image path is not a regular file",
        ));
    }
    if metadata.len() > MAX_STORED_IMAGE_BYTES {
        return Err(std::io::Error::new(
            ErrorKind::InvalidData,
            "image source exceeds the 64 MiB render limit",
        ));
    }
    let capacity = usize::try_from(metadata.len()).unwrap_or(MAX_STORED_IMAGE_BYTES as usize);
    let mut data = Vec::with_capacity(capacity);
    // The file may grow between metadata and the read.
    (&mut file)
        .take(MAX_STORED_IMAGE_BYTES + 1)
        .read_to_end(&mut data)?;

    // Source artwork can total many gigabytes.  A resize needs the bytes only
    // for this request, so do not let a fast scroll pin every full-resolution
    // original in the container's page cache.  The rendered thumbnail and
    // client cache remain available for subsequent requests.
    #[cfg(target_os = "linux")]
    unsafe {
        let _ = libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED);
    }

    if data.len() as u64 > MAX_STORED_IMAGE_BYTES {
        return Err(std::io::Error::new(
            ErrorKind::InvalidData,
            "image source exceeds the 64 MiB render limit",
        ));
    }
    Ok(data)
}

pub(super) fn rendered_image_cache_path(state: &ApiState, canonical_key: &str) -> PathBuf {
    state
        .config
        .cache_dir
        .join("images")
        .join("rendered")
        .join(canonical_key)
}

#[derive(Debug)]
pub(super) enum CachedVariantHit {
    Bytes(CachedRenderedImage),
    HeadOnly {
        content_length: u64,
        mime: &'static str,
    },
}

impl CachedVariantHit {
    pub(super) fn into_image_response(
        self,
        etag_tag: &str,
        cache_control: &'static str,
        include_body: bool,
    ) -> Response {
        match self {
            Self::Bytes(cached) => image_bytes_response(
                cached.bytes,
                cached.mime,
                etag_tag,
                cache_control,
                include_body,
            ),
            Self::HeadOnly {
                content_length,
                mime,
            } => image_response_builder(mime, etag_tag, cache_control, Some(content_length))
                .body(Body::empty())
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()),
        }
    }
}

fn shared_render_error(error: image::ImageError) -> SharedRenderError {
    let image::ImageError::IoError(error) = error else {
        return SharedRenderError::Failed(error.to_string());
    };
    match error.kind() {
        ErrorKind::NotFound => SharedRenderError::NotFound,
        ErrorKind::InvalidData | ErrorKind::Other => {
            SharedRenderError::InvalidData(error.to_string())
        }
        kind => SharedRenderError::Unavailable {
            kind,
            message: error.to_string(),
        },
    }
}

pub(super) fn shared_render_error_response(path: &str, error: SharedRenderError) -> Response {
    match error {
        SharedRenderError::NotFound => (StatusCode::NOT_FOUND, "Image not found").into_response(),
        SharedRenderError::Unavailable { kind, message } => {
            image_unavailable_response(path, "render_read", &std::io::Error::new(kind, message))
        }
        SharedRenderError::InvalidData(message) | SharedRenderError::Failed(message) => {
            tracing::warn!(path, error = %message, "Cannot render image");
            (StatusCode::INTERNAL_SERVER_ERROR, "Failed to render image").into_response()
        }
    }
}

impl RenderPlan {
    pub(super) fn output_mime(self, original: &'static str) -> &'static str {
        match self {
            Self::Original => original,
            Self::EncodeOnly { format, .. } | Self::Resize { format, .. } => format.mime(),
        }
    }
}

type RenderResult = Result<(Vec<u8>, &'static str), image::ImageError>;

pub(super) async fn render_or_fetch_cached_variant(
    state: &ApiState,
    user_id: Uuid,
    canonical_key: String,
    expected_mime: &'static str,
    include_body: bool,
    render_fn: impl FnOnce() -> RenderResult + Send + 'static,
) -> Result<CachedVariantHit, SharedRenderError> {
    if let Some(cached) = state.get_cached_rendered_image(&canonical_key) {
        return Ok(CachedVariantHit::Bytes(cached));
    }
    let disk_path = rendered_image_cache_path(state, &canonical_key);
    if !include_body {
        if let Ok(meta) = tokio::fs::metadata(&disk_path).await
            && meta.is_file()
        {
            return Ok(CachedVariantHit::HeadOnly {
                content_length: meta.len(),
                mime: expected_mime,
            });
        }
    } else if let Ok(data) = tokio::fs::read(&disk_path).await {
        let cached = CachedRenderedImage {
            bytes: Bytes::from(data),
            mime: expected_mime,
        };
        state.insert_cached_rendered_image(canonical_key, cached.clone());
        return Ok(CachedVariantHit::Bytes(cached));
    }

    // Only the HTTP future holds a waiter. The owner outlives its initiating
    // request once it starts, including when the result is too large for RAM.
    let (job, _waiter) = match state.join_or_start_inflight_render(canonical_key.clone()) {
        InflightRenderJoin::Leader { job, waiter, entry } => {
            let state = state.clone();
            let owner = job.clone();
            tokio::spawn(async move {
                run_inflight_render(
                    &state,
                    user_id,
                    &owner,
                    canonical_key,
                    &disk_path,
                    render_fn,
                )
                .await;
                drop(entry);
            });
            (job, waiter)
        }
        InflightRenderJoin::Follower { job, waiter } => (job, waiter),
    };
    job.wait_result().await.map(CachedVariantHit::Bytes)
}

async fn run_inflight_render(
    state: &ApiState,
    user_id: Uuid,
    job: &InflightRenderJob,
    canonical_key: String,
    disk_path: &FsPath,
    render_fn: impl FnOnce() -> RenderResult + Send + 'static,
) {
    let permit = tokio::select! {
        biased;
        permit = state.acquire_image_render_permit_for_user(user_id) => permit,
        _ = job.wait_until_cancelled() => return,
    };
    let permit = match permit {
        Ok(permit) => permit,
        Err(error) => {
            job.finish(Err(SharedRenderError::Failed(error.to_string())));
            return;
        }
    };
    if !job.begin_running() {
        return;
    }
    let result = emby_app::image_store::spawn_image_task(permit, render_fn)
        .await
        .map_err(|error| SharedRenderError::Failed(error.to_string()))
        .and_then(|result| result.map_err(shared_render_error));
    match result {
        Ok((bytes, mime)) => {
            let cached = CachedRenderedImage {
                bytes: Bytes::from(bytes),
                mime,
            };
            state.insert_cached_rendered_image(canonical_key, cached.clone());
            job.finish(Ok(cached.clone()));

            let _disk_permit = state.acquire_rendered_image_disk_write_permit().await;
            write_rendered_cache_file(disk_path, &cached.bytes).await;
        }
        Err(error) => job.finish(Err(error)),
    }
}

async fn write_rendered_cache_file(cache_path: &FsPath, data: &[u8]) {
    let Some(parent) = cache_path.parent() else {
        return;
    };
    if let Err(error) = tokio::fs::create_dir_all(parent).await {
        tracing::warn!(path = %parent.display(), %error, "Cannot create rendered image cache directory");
        return;
    }
    let temporary = parent.join(format!(".{}.tmp", Uuid::new_v4()));
    if let Err(error) = tokio::fs::write(&temporary, data).await {
        let _ = tokio::fs::remove_file(&temporary).await;
        tracing::warn!(path = %temporary.display(), %error, "Cannot write temporary rendered image cache file");
        return;
    }
    if let Err(error) = tokio::fs::rename(&temporary, cache_path).await {
        let _ = tokio::fs::remove_file(&temporary).await;
        tracing::warn!(path = %cache_path.display(), %error, "Cannot commit rendered image cache file");
    }
}

pub(super) enum PlaceholderImage {
    Library(i64),
    Person(String),
}

pub(super) async fn render_cached_placeholder_image(
    state: &ApiState,
    user_id: Uuid,
    placeholder: PlaceholderImage,
    tag: &str,
    q: &ImageQuery,
    request_headers: &HeaderMap,
    include_body: bool,
) -> Response {
    let dims = match placeholder {
        PlaceholderImage::Library(_) => (512, 288),
        PlaceholderImage::Person(_) => (300, 450),
    };
    let plan = plan_render(Some(dims), "image/png", q).unwrap_or(RenderPlan::Original);
    let etag_tag = effective_etag_tag(tag, plan);
    let cache_control = image_cache_control(q.tag.as_deref(), tag);
    if let Some(response) =
        not_modified_image_response_with_cache_control(request_headers, &etag_tag, cache_control)
    {
        return response;
    }
    let key = canonical_placeholder_v2_cache_key(tag, plan);
    let mime = plan.output_mime("image/png");
    let result =
        render_or_fetch_cached_variant(state, user_id, key, mime, include_body, move || {
            let image = match placeholder {
                PlaceholderImage::Library(id) => build_library_placeholder_image(id),
                PlaceholderImage::Person(seed) => build_person_placeholder_image(&seed),
            };
            render_dynamic_image_with_plan(image, plan)
        })
        .await;
    match result {
        Ok(hit) => hit.into_image_response(&etag_tag, cache_control, include_body),
        Err(error) => shared_render_error_response("placeholder", error),
    }
}

pub(super) fn has_image_signature(body: &[u8]) -> bool {
    body.starts_with(&[0xff, 0xd8, 0xff])
        || body.starts_with(&[0x89, b'P', b'N', b'G'])
        || body.starts_with(b"GIF8")
        || (body.starts_with(b"RIFF") && body.get(8..12) == Some(b"WEBP"))
        || body.starts_with(b"BM")
}

pub(super) fn decode_uploaded_image_body(body: &[u8]) -> AppResult<Vec<u8>> {
    if body.is_empty() {
        return Err(AppError::ValidationError("Image payload is empty".into()));
    }
    if has_image_signature(body) {
        return Ok(body.to_vec());
    }
    let text = std::str::from_utf8(body)
        .map_err(|_| AppError::ValidationError("Invalid or unsupported image payload".into()))?;
    let mut encoded = text.trim();
    if let Some((_, payload)) = encoded.split_once(',')
        && encoded
            .get(..encoded.find(',').unwrap_or(0))
            .is_some_and(|prefix| prefix.contains(";base64"))
    {
        encoded = payload.trim();
    }
    let normalized: String = encoded.chars().filter(|c| !c.is_whitespace()).collect();
    match general_purpose::STANDARD.decode(normalized.as_bytes()) {
        Ok(decoded) if has_image_signature(&decoded) => Ok(decoded),
        _ => Err(AppError::ValidationError(
            "Invalid or unsupported image payload".into(),
        )),
    }
}

/// Resolves primary image tags for a known set of library rows in one query.
/// Root and Views responses frequently contain every accessible library; doing
/// the single-library lookup for each entry turns those requests into N+1
/// database reads. Every supplied ID is already known to be a library, so the
/// deterministic fallback tag is valid when no explicit image row exists.
pub async fn library_primary_image_tags(
    state: &ApiState,
    library_ids: &[i64],
) -> AppResult<std::collections::HashMap<i64, String>> {
    if library_ids.is_empty() {
        return Ok(std::collections::HashMap::new());
    }
    let rows =
        emby_db::repo::images::list_owner_primary_tags(&state.db, "Library", library_ids, false)
            .await?;
    let mut tags: std::collections::HashMap<i64, String> = rows.into_iter().collect();
    for library_id in library_ids {
        tags.entry(*library_id)
            .or_insert_with(|| library_fallback_primary_image_tag(*library_id));
    }
    Ok(tags)
}

pub(super) async fn fallback_library_image_response(
    state: &ApiState,
    user_id: Uuid,
    library_id: i64,
    include_body: bool,
    q: &ImageQuery,
    request_headers: &HeaderMap,
) -> Response {
    let tag = library_fallback_primary_image_tag(library_id);
    render_cached_placeholder_image(
        state,
        user_id,
        PlaceholderImage::Library(library_id),
        &tag,
        q,
        request_headers,
        include_body,
    )
    .await
}

pub(super) fn library_fallback_primary_image_tag(library_id: i64) -> String {
    stable_tag(&format!("library-primary:{library_id}"))
}
