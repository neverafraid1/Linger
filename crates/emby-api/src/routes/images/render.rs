use super::*;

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

pub(crate) fn quoted_etag(tag: &str) -> String {
    format!("\"{tag}\"")
}

pub(crate) fn not_modified_image_response(headers: &HeaderMap, tag: &str) -> Option<Response> {
    let expected = quoted_etag(tag);
    let matches = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value
                .split(',')
                .map(str::trim)
                .any(|candidate| candidate == "*" || candidate == expected)
        });
    matches.then(|| {
        Response::builder()
            .status(StatusCode::NOT_MODIFIED)
            .header(header::ETAG, expected)
            .body(Body::empty())
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
    })
}

#[derive(Clone, Copy)]
pub(super) enum RenderImageFormat {
    Jpeg,
    Png,
    WebP,
}

impl RenderImageFormat {
    pub(super) fn from_request(requested: Option<&str>, source_mime: &str) -> Self {
        match requested
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(|value| value.to_ascii_lowercase())
            .as_deref()
        {
            Some("png") => Self::Png,
            Some("webp") => Self::WebP,
            Some("jpg" | "jpeg") => Self::Jpeg,
            _ => match format_from_content_type(source_mime) {
                Some("png") => Self::Png,
                Some("webp") => Self::WebP,
                _ => Self::Jpeg,
            },
        }
    }

    pub(super) fn mime(self) -> &'static str {
        match self {
            Self::Jpeg => "image/jpeg",
            Self::Png => "image/png",
            Self::WebP => "image/webp",
        }
    }
}

/// Emby uses Width/Height as an exact output box and MaxWidth/MaxHeight as
/// aspect-preserving limits. Rendering here keeps the same rule for item,
/// library, and person images rather than making the clients resize originals.
pub(crate) fn render_image_bytes(
    source: Vec<u8>,
    source_mime: &str,
    q: &ImageQuery,
) -> Result<(Vec<u8>, String), image::ImageError> {
    let q = q.clone().normalized();
    if !q.needs_render() {
        return Ok((source, source_mime.to_string()));
    }

    let mut image = decode_image_with_limits(&source)?;
    match (q.width, q.height) {
        (Some(width), Some(height)) => {
            image = image.resize_to_fill(width, height, FilterType::Lanczos3);
        }
        _ => {
            let width = q.width.or(q.max_width).unwrap_or(image.width());
            let height = q.height.or(q.max_height).unwrap_or(image.height());
            image = image.resize(width, height, FilterType::Lanczos3);
        }
    }

    let format = RenderImageFormat::from_request(q.format.as_deref(), source_mime);
    let mut output = Vec::new();
    match format {
        RenderImageFormat::Jpeg => {
            let quality = q.quality.unwrap_or(90).clamp(1, 100) as u8;
            image::codecs::jpeg::JpegEncoder::new_with_quality(&mut output, quality)
                .encode_image(&image)?;
        }
        RenderImageFormat::Png => {
            image.write_to(
                &mut std::io::Cursor::new(&mut output),
                image::ImageFormat::Png,
            )?;
        }
        RenderImageFormat::WebP => {
            image.write_to(
                &mut std::io::Cursor::new(&mut output),
                image::ImageFormat::WebP,
            )?;
        }
    }
    Ok((output, format.mime().to_string()))
}

pub(crate) async fn read_image_source_for_render(path: &FsPath) -> std::io::Result<Vec<u8>> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || read_image_source_for_render_blocking(&path))
        .await
        .map_err(|error| std::io::Error::other(format!("Image read task failed: {error}")))?
}

pub(super) fn read_image_source_for_render_blocking(path: &FsPath) -> std::io::Result<Vec<u8>> {
    let mut file = std::fs::File::open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() > MAX_STORED_IMAGE_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "image source exceeds the 64 MiB render limit",
        ));
    }
    let capacity = usize::try_from(metadata.len()).unwrap_or(MAX_STORED_IMAGE_BYTES as usize);
    let mut data = Vec::with_capacity(capacity);
    file.read_to_end(&mut data)?;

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
            std::io::ErrorKind::InvalidData,
            "image source exceeds the 64 MiB render limit",
        ));
    }
    Ok(data)
}

pub(super) fn rendered_image_cache_path(
    state: &ApiState,
    source_tag: &str,
    source_mime: &str,
    q: &ImageQuery,
) -> PathBuf {
    let q = q.clone().normalized();
    let format = RenderImageFormat::from_request(q.format.as_deref(), source_mime);
    let extension = match format {
        RenderImageFormat::Jpeg => "jpg",
        RenderImageFormat::Png => "png",
        RenderImageFormat::WebP => "webp",
    };
    // The source tag changes whenever the original bytes change. Hash it once
    // more so database-provided tags never become cache path components.
    let source_key = stable_tag(source_tag);
    state
        .config
        .cache_dir
        .join("images")
        .join("rendered")
        .join(format!(
            "{source_key}_{}-{}-{}-{}-{}.{}",
            q.width.unwrap_or(0),
            q.height.unwrap_or(0),
            q.max_width.unwrap_or(0),
            q.max_height.unwrap_or(0),
            q.quality.unwrap_or(0),
            extension,
        ))
}

/// Looks up a rendered variant for a known source MIME type so a cached
/// explicit format (e.g. `?format=jpg`) never cross-contaminates a default
/// request for a different source format (e.g. a transparent PNG logo).
pub(super) async fn read_cached_rendered_image_for_source(
    state: &ApiState,
    source_tag: &str,
    source_mime: &str,
    q: &ImageQuery,
) -> Option<(Vec<u8>, String)> {
    if !q.needs_render() {
        return None;
    }
    let path = rendered_image_cache_path(state, source_tag, source_mime, q);
    let data = tokio::fs::read(path).await.ok()?;
    let mime = RenderImageFormat::from_request(q.format.as_deref(), source_mime)
        .mime()
        .to_string();
    Some((data, mime))
}

/// Looks up a rendered variant when the remote source MIME is not yet known.
/// Only unambiguous requests with an explicit `format` can safely bypass the
/// upstream MIME check; requests without `format` wait for the persisted local
/// copy (which carries the exact source MIME) to avoid format cross-contamination.
pub(super) async fn read_cached_rendered_image_for_unknown_remote(
    state: &ApiState,
    source_tag: &str,
    q: &ImageQuery,
) -> Option<(Vec<u8>, String)> {
    if !q.needs_render() || !image_format_is_supported(q.format.as_deref()) {
        return None;
    }
    read_cached_rendered_image_for_source(state, source_tag, "image/jpeg", q).await
}

pub(crate) async fn render_cached_stored_image(
    state: &ApiState,
    source_tag: &str,
    source: Vec<u8>,
    source_mime: &str,
    q: &ImageQuery,
) -> Result<(Vec<u8>, String), image::ImageError> {
    if !q.needs_render() {
        return Ok((source, source_mime.to_string()));
    }

    let q = q.clone().normalized();
    let target_mime = RenderImageFormat::from_request(q.format.as_deref(), source_mime)
        .mime()
        .to_string();
    let cache_path = rendered_image_cache_path(state, source_tag, source_mime, &q);
    if let Ok(data) = tokio::fs::read(&cache_path).await {
        return Ok((data, target_mime));
    }

    // Coalesce identical variant misses BEFORE acquiring a scarce global decode
    // lane so duplicate concurrent requests wait on the per-variant lock and
    // hit the warm disk cache instead of starving unrelated artwork.
    let render_lock = state.rendered_image_lock(cache_path.to_string_lossy().into_owned());
    let _render_guard = render_lock.lock().await;
    if let Ok(data) = tokio::fs::read(&cache_path).await {
        return Ok((data, target_mime));
    }

    let _render_permit = state
        .acquire_image_render_permit()
        .await
        .map_err(|error| image::ImageError::IoError(std::io::Error::other(error.to_string())))?;
    render_and_cache_bytes(source, source_mime, &q, &cache_path).await
}

/// Read and render a disk-backed image in one bounded lane.
///
/// Lock order is strictly: per-variant `rendered_image_lock` -> global
/// `ImageRenderPermit` -> read source file -> decode & write cache. This
/// prevents concurrent requests for the same cold poster from occupying every
/// global lane or reading duplicate full-size copies into RAM.
pub(super) async fn render_cached_stored_image_from_path(
    state: &ApiState,
    user_id: Uuid,
    source_tag: &str,
    path: &FsPath,
    source_mime: &str,
    q: &ImageQuery,
) -> Result<(Vec<u8>, String), image::ImageError> {
    if !q.needs_render() {
        let source = read_image_source_for_render(path)
            .await
            .map_err(image::ImageError::IoError)?;
        return Ok((source, source_mime.to_string()));
    }

    let q = q.clone().normalized();
    let target_mime = RenderImageFormat::from_request(q.format.as_deref(), source_mime)
        .mime()
        .to_string();
    let cache_path = rendered_image_cache_path(state, source_tag, source_mime, &q);
    if let Ok(data) = tokio::fs::read(&cache_path).await {
        return Ok((data, target_mime));
    }

    let render_lock = state.rendered_image_lock(cache_path.to_string_lossy().into_owned());
    let _render_guard = render_lock.lock().await;
    if let Ok(data) = tokio::fs::read(&cache_path).await {
        return Ok((data, target_mime));
    }

    let _render_permit = state
        .acquire_image_render_permit_for_user(user_id)
        .await
        .map_err(|error| image::ImageError::IoError(std::io::Error::other(error.to_string())))?;
    let source = read_image_source_for_render(path)
        .await
        .map_err(image::ImageError::IoError)?;
    render_and_cache_bytes(source, source_mime, &q, &cache_path).await
}

async fn render_and_cache_bytes(
    source: Vec<u8>,
    source_mime: &str,
    q: &ImageQuery,
    cache_path: &FsPath,
) -> Result<(Vec<u8>, String), image::ImageError> {
    let render_mime = source_mime.to_string();
    let render_query = q.clone();
    let rendered = tokio::task::spawn_blocking(move || {
        render_image_bytes(source, &render_mime, &render_query)
    })
    .await
    .unwrap_or_else(|error| Err(image::ImageError::IoError(std::io::Error::other(error))));

    if let Ok((data, _)) = &rendered {
        write_rendered_cache_file(cache_path, data).await;
    }
    rendered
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
    Library(Uuid),
    Person(String),
}

/// Generate fallback artwork in the same bounded, coalesced cache lane as
/// stored artwork.  Placeholder generation itself encodes PNG data, so it
/// must not run on an async request worker during a cold-library burst.
pub(super) async fn render_cached_placeholder_image(
    state: &ApiState,
    source_tag: &str,
    placeholder: PlaceholderImage,
    q: &ImageQuery,
) -> Result<(Vec<u8>, String), image::ImageError> {
    let q = q.clone().normalized();
    let target_mime = RenderImageFormat::from_request(q.format.as_deref(), "image/png")
        .mime()
        .to_string();
    let cache_path = rendered_image_cache_path(state, source_tag, "image/png", &q);
    if let Ok(data) = tokio::fs::read(&cache_path).await {
        return Ok((data, target_mime));
    }

    let render_lock = state.rendered_image_lock(cache_path.to_string_lossy().into_owned());
    let _render_guard = render_lock.lock().await;
    if let Ok(data) = tokio::fs::read(&cache_path).await {
        return Ok((data, target_mime));
    }
    let _render_permit = state
        .acquire_image_render_permit()
        .await
        .map_err(|error| image::ImageError::IoError(std::io::Error::other(error.to_string())))?;
    let render_query = q.clone();
    let rendered = tokio::task::spawn_blocking(move || {
        let source = match placeholder {
            PlaceholderImage::Library(library_id) => build_library_placeholder_png(library_id),
            PlaceholderImage::Person(seed) => build_person_placeholder_png(&seed),
        };
        render_image_bytes(source, "image/png", &render_query)
    })
    .await
    .unwrap_or_else(|error| Err(image::ImageError::IoError(std::io::Error::other(error))));

    if let Ok((data, _)) = &rendered {
        write_rendered_cache_file(&cache_path, data).await;
    }

    rendered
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
    if let Some((_, payload)) = encoded.split_once(',') {
        if encoded
            .get(..encoded.find(',').unwrap_or(0))
            .is_some_and(|prefix| prefix.contains(";base64"))
        {
            encoded = payload.trim();
        }
    }
    let normalized: String = encoded.chars().filter(|c| !c.is_whitespace()).collect();
    match general_purpose::STANDARD.decode(normalized.as_bytes()) {
        Ok(decoded) if has_image_signature(&decoded) => Ok(decoded),
        _ => Err(AppError::ValidationError(
            "Invalid or unsupported image payload".into(),
        )),
    }
}

#[derive(Clone)]
pub struct LibraryImageInfo {
    pub tag: String,
}

pub async fn library_image_metadata(
    state: &ApiState,
    library_id: Uuid,
    image_type: &str,
) -> AppResult<Option<LibraryImageInfo>> {
    let row =
        emby_db::repo::images::get_owner_image(&state.db, "Library", library_id, image_type, 0)
            .await?;
    if let Some(row) = row {
        return Ok(Some(LibraryImageInfo { tag: row.tag }));
    }
    if image_type.eq_ignore_ascii_case("Primary")
        && emby_db::repo::libraries::get_by_id(&state.db, library_id)
            .await?
            .is_some()
    {
        return Ok(Some(LibraryImageInfo {
            tag: library_fallback_primary_image_tag(library_id),
        }));
    }
    Ok(None)
}

/// Resolves primary image tags for a known set of library rows in one query.
/// Root and Views responses frequently contain every accessible library; doing
/// the single-library lookup for each entry turns those requests into N+1
/// database reads. Every supplied ID is already known to be a library, so the
/// same generated fallback tag used by `library_image_metadata` is valid when
/// no explicit image row exists.
pub async fn library_primary_image_tags(
    state: &ApiState,
    library_ids: &[Uuid],
) -> AppResult<std::collections::HashMap<Uuid, String>> {
    if library_ids.is_empty() {
        return Ok(std::collections::HashMap::new());
    }
    let rows =
        emby_db::repo::images::list_owner_primary_tags(&state.db, "Library", library_ids, false)
            .await?;
    let mut tags: std::collections::HashMap<Uuid, String> = rows.into_iter().collect();
    for library_id in library_ids {
        tags.entry(*library_id)
            .or_insert_with(|| library_fallback_primary_image_tag(*library_id));
    }
    Ok(tags)
}

pub(super) async fn fallback_library_image_response(
    state: &ApiState,
    library_id: Uuid,
    image_type: &str,
    index: i32,
    include_body: bool,
    q: &ImageQuery,
    request_headers: &HeaderMap,
) -> Option<Response> {
    if index != 0 || !image_type.eq_ignore_ascii_case("Primary") {
        return None;
    }
    let tag = library_fallback_primary_image_tag(library_id);
    if let Some(response) = not_modified_image_response(request_headers, &tag) {
        return Some(response);
    }
    let (data, mime) = match render_cached_placeholder_image(
        state,
        &tag,
        PlaceholderImage::Library(library_id),
        q,
    )
    .await
    {
        Ok(rendered) => rendered,
        Err(error) => {
            tracing::warn!(%error, "Cannot render library placeholder image");
            return Some(
                (StatusCode::INTERNAL_SERVER_ERROR, "Failed to render image").into_response(),
            );
        }
    };
    let builder = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, mime)
        .header(header::ETAG, quoted_etag(&tag))
        .header(header::CACHE_CONTROL, IMAGE_CACHE_CONTROL)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_LENGTH, data.len().to_string());
    if include_body {
        Some(
            builder
                .body(Body::from(data))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()),
        )
    } else {
        Some(
            builder
                .body(Body::empty())
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()),
        )
    }
}

pub(super) fn library_fallback_primary_image_tag(library_id: Uuid) -> String {
    stable_tag(&format!("library-primary:{library_id}"))
}

pub(super) fn build_library_placeholder_png(library_id: Uuid) -> Vec<u8> {
    let bytes = library_id.as_bytes();
    let width = 512;
    let height = 288;
    let base = [
        36 + (bytes[0] % 80),
        48 + (bytes[5] % 80),
        60 + (bytes[10] % 80),
    ];
    let accent = [
        96 + (bytes[3] % 120),
        96 + (bytes[8] % 120),
        96 + (bytes[13] % 120),
    ];
    let img = image::ImageBuffer::from_fn(width, height, |x, y| {
        let mix = (((x * 255) / width + (y * 255) / height) / 2) as u8;
        let band = if x > width / 7 && x < width / 7 + 18 {
            34
        } else {
            0
        };
        image::Rgba([
            base[0].saturating_add(((accent[0] as u16 * mix as u16) / 512) as u8),
            base[1].saturating_add(((accent[1] as u16 * mix as u16) / 512) as u8),
            base[2].saturating_add(((accent[2] as u16 * mix as u16) / 512) as u8),
            255u8.saturating_sub(band),
        ])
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
