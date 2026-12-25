//! Content-addressed artwork storage and ownership.

use emby_core::{
    error::{AppError, AppResult},
    state::AppState,
};
use emby_metadata::images::{
    MAX_STORED_IMAGE_BYTES, StoredImageBlob, decode_image_with_limits,
    read_image_dimensions_with_limits,
};
use image::GenericImageView;
use uuid::Uuid;

pub type ImageDimensions = (Option<i32>, Option<i32>);

/// Interactive callers schedule decodes on their shared render queue. Acquire
/// a slot only after the content tag check has ruled out an unchanged image.
pub trait ImageStoreContext: Sync {
    fn app_state(&self) -> &AppState;
    fn validate_image(
        &self,
        body: &[u8],
    ) -> impl Future<Output = AppResult<ImageDimensions>> + Send;
}

impl ImageStoreContext for AppState {
    fn app_state(&self) -> &AppState {
        self
    }

    async fn validate_image(&self, body: &[u8]) -> AppResult<ImageDimensions> {
        validate_and_measure_image(body, ()).await
    }
}

/// Normalize standard Emby image type names to canonical PascalCase so
/// case-insensitive URL/query parameters (e.g. `primary`, `LOGO`) never
/// create duplicate DB rows or miss exact-case lookups.
pub fn canonical_image_type(image_type: &str) -> String {
    let trimmed = image_type.trim();
    match trimmed.to_ascii_lowercase().as_str() {
        "primary" => "Primary".into(),
        "art" => "Art".into(),
        "backdrop" => "Backdrop".into(),
        "banner" => "Banner".into(),
        "logo" => "Logo".into(),
        "thumb" => "Thumb".into(),
        "disc" => "Disc".into(),
        "box" => "Box".into(),
        "boxrear" => "BoxRear".into(),
        "menu" => "Menu".into(),
        "chapter" => "Chapter".into(),
        "screenshot" => "Screenshot".into(),
        "profile" => "Profile".into(),
        _ => trimmed.to_string(),
    }
}

/// Dropping the request detaches a blocking task. Its decode slot must stay
/// occupied until the worker has released the image buffers.
pub fn spawn_image_task<T: Send + 'static>(
    permit: impl Send + 'static,
    work: impl FnOnce() -> T + Send + 'static,
) -> tokio::task::JoinHandle<T> {
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        work()
    })
}

pub async fn validate_and_measure_image(
    body: &[u8],
    permit: impl Send + 'static,
) -> AppResult<ImageDimensions> {
    if body.is_empty() {
        return Err(AppError::ValidationError("Image payload is empty".into()));
    }
    let image_body = body.to_vec();
    let decoded = spawn_image_task(permit, move || {
        decode_image_with_limits(&image_body).map(|image| image.dimensions())
    })
    .await
    .map_err(|error| AppError::InternalError(format!("Image dimension task failed: {error}")))?;
    let (width, height) =
        decoded.map_err(|_| AppError::ValidationError("Invalid or corrupt image data".into()))?;
    Ok((i32::try_from(width).ok(), i32::try_from(height).ok()))
}

fn measure_imported_image_header(body: &[u8]) -> AppResult<ImageDimensions> {
    let (width, height) = read_image_dimensions_with_limits(body)
        .map_err(|_| AppError::ValidationError("Invalid or corrupt image data".into()))?;
    Ok((i32::try_from(width).ok(), i32::try_from(height).ok()))
}

fn validate_image_payload(body: &[u8]) -> AppResult<()> {
    if body.is_empty() {
        return Err(AppError::ValidationError("Image payload is empty".into()));
    }
    if body.len() as u64 > MAX_STORED_IMAGE_BYTES {
        return Err(AppError::ValidationError(
            "Image exceeds the 64 MiB storage limit".into(),
        ));
    }
    Ok(())
}

async fn store_changed_image(
    context: &impl ImageStoreContext,
    cache_dir: &std::path::Path,
    existing: Option<&(String, String)>,
    body: &[u8],
    content_type: Option<&str>,
    header_only: bool,
) -> AppResult<Option<(StoredImageBlob, ImageDimensions)>> {
    if let Some((path, tag)) = existing
        && *tag == emby_metadata::images::image_content_tag(body)
        && tokio::fs::metadata(path)
            .await
            .is_ok_and(|metadata| metadata.is_file())
    {
        return Ok(None);
    }
    // Validate & measure before persisting the blob so corrupt payloads never
    // produce orphaned files or invalid database image rows.
    let dimensions = if header_only {
        measure_imported_image_header(body)?
    } else {
        context.validate_image(body).await?
    };
    let format = content_type
        .and_then(format_from_content_type)
        .unwrap_or_else(|| infer_image_format(body));
    let stored =
        emby_metadata::images::store_image_blob(cache_dir, body, content_type, Some(format))
            .await?;
    Ok(Some((stored, dimensions)))
}

pub async fn save_image_bytes(
    context: &impl ImageStoreContext,
    owner_type: &'static str,
    owner_id: i64,
    image_type: &str,
    index: impl Into<Option<i32>>,
    body: &[u8],
    content_type: Option<&str>,
) -> AppResult<()> {
    save_image_bytes_inner(
        context,
        owner_type,
        owner_id,
        image_type,
        index.into(),
        body,
        content_type,
        false,
    )
    .await
}

/// Fast path for bulk Emby migration artwork: validates image headers and
/// reads dimensions without decompressing full RGB pixels or contending with
/// the interactive `image_render_concurrency` lane limit.
pub async fn save_imported_image_bytes(
    state: &AppState,
    owner_type: &'static str,
    owner_id: i64,
    image_type: &str,
    index: impl Into<Option<i32>>,
    body: &[u8],
    content_type: Option<&str>,
) -> AppResult<()> {
    save_image_bytes_inner(
        state,
        owner_type,
        owner_id,
        image_type,
        index.into(),
        body,
        content_type,
        true,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn save_image_bytes_inner(
    context: &impl ImageStoreContext,
    owner_type: &'static str,
    owner_id: i64,
    image_type: &str,
    index: Option<i32>,
    body: &[u8],
    content_type: Option<&str>,
    header_only: bool,
) -> AppResult<()> {
    validate_image_payload(body)?;
    let state = context.app_state();
    let image_type = canonical_image_type(image_type);
    let image_type = image_type.as_str();
    let index = index.or_else(|| (image_type != "Backdrop").then_some(0));
    if owner_type == "Person" && (!image_type.eq_ignore_ascii_case("Primary") || index != Some(0)) {
        return Err(AppError::ValidationError(
            "Only Primary image index 0 is supported for Person".into(),
        ));
    }
    let (owner_type, owner_id) = image_storage_owner(state, owner_type, owner_id).await?;
    let existing = match index {
        Some(index) if owner_type != "Person" => {
            emby_db::repo::images::get_owner_image_path_and_tag(
                &state.db, owner_type, owner_id, image_type, index,
            )
            .await?
        }
        _ => None,
    };
    let Some((stored, (width, height))) = store_changed_image(
        context,
        &state.config.cache_dir,
        existing.as_ref(),
        body,
        content_type,
        header_only,
    )
    .await?
    else {
        return Ok(());
    };
    let image_path_string = stored.path.to_string_lossy().into_owned();
    let old_path = if owner_type == "Person" {
        emby_db::repo::people::set_local_image_by_id(
            &state.db,
            owner_id,
            &image_path_string,
            &stored.tag,
        )
        .await?
    } else {
        emby_db::repo::images::upsert_owner_image(
            &state.db,
            owner_type,
            owner_id,
            image_type,
            index,
            &image_path_string,
            &stored.tag,
            width,
            height,
            stored.size,
            &stored.format,
        )
        .await?;
        existing.map(|(path, _)| path)
    };
    if let Some(old_path) = old_path.filter(|path| path != &image_path_string) {
        remove_unreferenced_image_paths(state, &[old_path]).await;
    }
    if !header_only {
        state.invalidate_media_read_cache().await;
    }
    Ok(())
}

pub async fn save_user_image_bytes(
    context: &impl ImageStoreContext,
    user_id: Uuid,
    image_type: &str,
    index: impl Into<Option<i32>>,
    body: &[u8],
    content_type: Option<&str>,
) -> AppResult<()> {
    validate_image_payload(body)?;
    let state = context.app_state();
    let image_type = canonical_image_type(image_type);
    let image_type = image_type.as_str();
    let index = index.into().unwrap_or(0);
    let existing =
        emby_db::repo::images::get_user_image_path_and_tag(&state.db, user_id, image_type, index)
            .await?;
    let Some((stored, (width, height))) = store_changed_image(
        context,
        &state.config.cache_dir,
        existing.as_ref(),
        body,
        content_type,
        false,
    )
    .await?
    else {
        return Ok(());
    };
    let image_path_string = stored.path.to_string_lossy().into_owned();
    emby_db::repo::images::upsert_user_image(
        &state.db,
        user_id,
        image_type,
        Some(index),
        &image_path_string,
        &stored.tag,
        width,
        height,
        stored.size,
        &stored.format,
    )
    .await?;
    if let Some((old_path, _)) = existing
        && old_path != image_path_string
    {
        remove_unreferenced_image_paths(state, &[old_path]).await;
    }
    Ok(())
}

pub async fn delete_image_rows(
    state: &AppState,
    owner_type: &'static str,
    owner_id: i64,
    image_type: &str,
    index: Option<i32>,
) -> AppResult<()> {
    if owner_type == "Person" {
        if image_type.eq_ignore_ascii_case("Primary") && index.unwrap_or(0) == 0 {
            if let Some(old_path) =
                emby_db::repo::people::clear_local_image_by_id(&state.db, owner_id).await?
            {
                remove_unreferenced_image_paths(state, &[old_path]).await;
            }
            state.invalidate_media_read_cache().await;
        }
        return Ok(());
    }
    let image_type = canonical_image_type(image_type);
    let (owner_type, owner_id) = image_storage_owner(state, owner_type, owner_id).await?;
    let paths = emby_db::repo::images::delete_owner_images(
        &state.db,
        owner_type,
        owner_id,
        &image_type,
        index,
    )
    .await?;
    remove_unreferenced_image_paths(state, &paths).await;
    state.invalidate_media_read_cache().await;
    Ok(())
}

/// Removes cached artwork only after every database owner has released the
/// path. Emby imports are content-addressed, so one file can be referenced by
/// several entities and by a canonical person record at the same time.
pub async fn remove_unreferenced_image_paths(state: &AppState, paths: &[String]) {
    if let Err(error) = emby_metadata::images::remove_unreferenced_image_paths(
        &state.db,
        &state.config.cache_dir,
        paths,
    )
    .await
    {
        tracing::warn!(%error, "Cannot identify unreferenced cached artwork");
    }
}

async fn image_storage_owner(
    state: &AppState,
    owner_type: &'static str,
    owner_id: i64,
) -> AppResult<(&'static str, i64)> {
    if owner_type != "Item" {
        return Ok((owner_type, owner_id));
    }
    let entity_id = emby_db::repo::items::entity_id_for_version(&state.db, owner_id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("Item {owner_id} not found")))?;
    Ok(("Entity", entity_id))
}

pub async fn cleanup_missing_image_record(
    state: &AppState,
    owner_type: &'static str,
    image: &emby_db::models::ImageRow,
) {
    match emby_db::repo::images::delete_missing_file_record(
        &state.db,
        image.id,
        &image.path,
        owner_type,
        image.item_id,
    )
    .await
    {
        Ok(true) => state.invalidate_media_read_cache().await,
        Ok(false) => {}
        Err(error) => {
            tracing::warn!(
                image_id = %image.id,
                path = %image.path,
                %error,
                "Cannot remove stale image record"
            );
        }
    }
}

pub fn format_from_content_type(content_type: &str) -> Option<&'static str> {
    let content_type = content_type.to_ascii_lowercase();
    if content_type.contains("png") {
        Some("png")
    } else if content_type.contains("webp") {
        Some("webp")
    } else if content_type.contains("gif") {
        Some("gif")
    } else if content_type.contains("bmp") {
        Some("bmp")
    } else if content_type.contains("jpeg") || content_type.contains("jpg") {
        Some("jpg")
    } else {
        None
    }
}

pub fn infer_image_format(body: &[u8]) -> &'static str {
    if body.starts_with(&[0x89, b'P', b'N', b'G']) {
        "png"
    } else if body.starts_with(b"RIFF") && body.get(8..12) == Some(b"WEBP") {
        "webp"
    } else if body.starts_with(b"GIF8") {
        "gif"
    } else if body.starts_with(b"BM") {
        "bmp"
    } else {
        "jpg"
    }
}
