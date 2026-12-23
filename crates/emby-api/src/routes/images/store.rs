use super::*;

pub(super) async fn validate_and_measure_image(
    state: &ApiState,
    body: &[u8],
) -> AppResult<(Option<i32>, Option<i32>)> {
    if body.is_empty() {
        return Err(AppError::ValidationError("Image payload is empty".into()));
    }
    let _render_permit = state
        .acquire_image_render_permit()
        .await
        .map_err(|error| AppError::InternalError(error.to_string()))?;
    let image_body = body.to_vec();
    let decoded = tokio::task::spawn_blocking(move || {
        decode_image_with_limits(&image_body).map(|image| image.dimensions())
    })
    .await
    .map_err(|error| AppError::InternalError(format!("Image dimension task failed: {error}")))?;
    let (width, height) =
        decoded.map_err(|_| AppError::ValidationError("Invalid or corrupt image data".into()))?;
    Ok((i32::try_from(width).ok(), i32::try_from(height).ok()))
}

fn measure_imported_image_header(body: &[u8]) -> AppResult<(Option<i32>, Option<i32>)> {
    let (width, height) = read_image_dimensions_with_limits(body)
        .map_err(|_| AppError::ValidationError("Invalid or corrupt image data".into()))?;
    Ok((i32::try_from(width).ok(), i32::try_from(height).ok()))
}

pub(crate) async fn save_image_bytes(
    state: &ApiState,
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
        false,
    )
    .await
}

/// Fast path for bulk Emby migration artwork: validates image headers and
/// reads dimensions without decompressing full RGB pixels or contending with
/// the interactive `image_render_concurrency` lane limit.
pub(crate) async fn save_imported_image_bytes(
    state: &ApiState,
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
    state: &ApiState,
    owner_type: &'static str,
    owner_id: i64,
    image_type: &str,
    index: Option<i32>,
    body: &[u8],
    content_type: Option<&str>,
    header_only: bool,
) -> AppResult<()> {
    if body.is_empty() {
        return Err(AppError::ValidationError("Image payload is empty".into()));
    }
    if body.len() as u64 > MAX_STORED_IMAGE_BYTES {
        return Err(AppError::ValidationError(
            "Image exceeds the 64 MiB storage limit".into(),
        ));
    }
    let image_type = canonical_image_type(image_type);
    let image_type = image_type.as_str();
    let index = index.or_else(|| (image_type != "Backdrop").then_some(0));
    if owner_type == "Person" && (!image_type.eq_ignore_ascii_case("Primary") || index != Some(0)) {
        return Err(AppError::ValidationError(
            "Only Primary image index 0 is supported for Person".into(),
        ));
    }
    let (owner_type, owner_id) = image_storage_owner(state, owner_type, owner_id).await?;
    let format = content_type
        .and_then(format_from_content_type)
        .unwrap_or_else(|| infer_image_format(body));
    let existing = match index {
        Some(index) if owner_type != "Person" => {
            emby_db::repo::images::get_owner_image_path_and_tag(
                &state.db, owner_type, owner_id, image_type, index,
            )
            .await?
        }
        _ => None,
    };
    if let Some((path, tag)) = &existing
        && *tag == emby_metadata::images::image_content_tag(body)
        && tokio::fs::metadata(path)
            .await
            .is_ok_and(|metadata| metadata.is_file())
    {
        return Ok(());
    }
    // Validate & measure before persisting the blob so corrupt payloads never
    // produce orphaned files or invalid database image rows.
    let (width, height) = if header_only {
        measure_imported_image_header(body)?
    } else {
        validate_and_measure_image(state, body).await?
    };
    let stored = emby_metadata::images::store_image_blob(
        &state.config.cache_dir,
        body,
        content_type,
        Some(format),
    )
    .await?;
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

pub(crate) async fn save_user_image_bytes(
    state: &ApiState,
    user_id: Uuid,
    image_type: &str,
    index: impl Into<Option<i32>>,
    body: &[u8],
    content_type: Option<&str>,
) -> AppResult<()> {
    if body.is_empty() {
        return Err(AppError::ValidationError("Image payload is empty".into()));
    }
    if body.len() as u64 > MAX_STORED_IMAGE_BYTES {
        return Err(AppError::ValidationError(
            "Image exceeds the 64 MiB storage limit".into(),
        ));
    }
    let image_type = canonical_image_type(image_type);
    let image_type = image_type.as_str();
    let index = index.into().unwrap_or(0);
    let format = content_type
        .and_then(format_from_content_type)
        .unwrap_or_else(|| infer_image_format(body));
    let existing =
        emby_db::repo::images::get_user_image_path_and_tag(&state.db, user_id, image_type, index)
            .await?;
    if let Some((path, tag)) = &existing
        && *tag == emby_metadata::images::image_content_tag(body)
        && tokio::fs::metadata(path)
            .await
            .is_ok_and(|metadata| metadata.is_file())
    {
        return Ok(());
    }
    let (width, height) = validate_and_measure_image(state, body).await?;
    let stored = emby_metadata::images::store_image_blob(
        &state.config.cache_dir,
        body,
        content_type,
        Some(format),
    )
    .await?;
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

pub(super) async fn delete_image_rows(
    state: &ApiState,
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
pub(crate) async fn remove_unreferenced_image_paths(state: &ApiState, paths: &[String]) {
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

pub(super) async fn image_storage_owner(
    state: &ApiState,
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

pub(super) async fn cleanup_missing_image_record(
    state: &ApiState,
    owner_type: &'static str,
    image: &emby_db::models::ImageRow,
) {
    if let Err(error) = emby_db::repo::images::delete_missing_file_record(
        &state.db,
        image.id,
        &image.path,
        owner_type,
        image.item_id,
    )
    .await
    {
        tracing::warn!(
            image_id = %image.id,
            path = %image.path,
            %error,
            "Cannot remove stale image record"
        );
    }
}

pub(super) fn format_from_content_type(content_type: &str) -> Option<&'static str> {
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

pub(super) use crate::routes::library::stable_tag;

pub(super) fn infer_image_format(body: &[u8]) -> &'static str {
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

pub(super) async fn resolve_image_owner_result(state: &ApiState, id: i64) -> AppResult<ImageOwner> {
    let not_found = || AppError::NotFound(format!("Item or library {id} not found"));
    match resolve_media_resource_kind_cached(&state.inner, id).await? {
        Some(emby_core::state::MediaResourceKind::MediaVersion) => {
            let item = emby_db::repo::items::get_by_id(&state.db, id)
                .await?
                .ok_or_else(not_found)?;
            Ok(ImageOwner {
                storage_type: "Entity",
                storage_id: item.entity_id,
                item_id: Some(id),
            })
        }
        Some(emby_core::state::MediaResourceKind::Library) => Ok(ImageOwner {
            storage_type: "Library",
            storage_id: id,
            item_id: None,
        }),
        Some(emby_core::state::MediaResourceKind::Collection) => Ok(ImageOwner {
            storage_type: "Collection",
            storage_id: id,
            item_id: None,
        }),
        Some(emby_core::state::MediaResourceKind::Genre) => Ok(ImageOwner {
            storage_type: "Genre",
            storage_id: id,
            item_id: None,
        }),
        Some(emby_core::state::MediaResourceKind::Person) => Ok(ImageOwner {
            storage_type: "Person",
            storage_id: id,
            item_id: None,
        }),
        Some(emby_core::state::MediaResourceKind::Playlist) | None => Err(not_found()),
    }
}

pub(super) async fn resolve_image_owner_from_str(
    state: &ApiState,
    id: &str,
) -> AppResult<ImageOwner> {
    if let Some(parsed) = parse_media_id(id) {
        return resolve_image_owner_result(state, parsed).await;
    }
    if let Some(person) = emby_db::repo::people::get_by_identity(&state.db, id).await? {
        return Ok(ImageOwner {
            storage_type: "Person",
            storage_id: person.id,
            item_id: None,
        });
    }
    Err(AppError::ValidationError("Invalid item ID".into()))
}

pub(super) fn parse_image_owner_id(id: &str) -> AppResult<i64> {
    parse_media_id(id).ok_or_else(|| AppError::ValidationError("Invalid item ID".into()))
}

pub(super) async fn require_image_owner_access(
    state: &ApiState,
    user_id: Uuid,
    id: i64,
) -> AppResult<ImageOwner> {
    let not_found = || AppError::NotFound(format!("Item or library {id} not found"));
    let kind = resolve_media_resource_kind_cached(&state.inner, id).await?;

    match kind {
        Some(emby_core::state::MediaResourceKind::MediaVersion) => {
            let item = emby_db::repo::items::get_by_id(&state.db, id)
                .await?
                .ok_or_else(not_found)?;
            if can_access_library(state, user_id, item.library_id).await? {
                Ok(ImageOwner {
                    storage_type: "Entity",
                    storage_id: item.entity_id,
                    item_id: Some(id),
                })
            } else {
                Err(not_found())
            }
        }
        Some(emby_core::state::MediaResourceKind::Library) => {
            if can_access_library(state, user_id, id).await? {
                Ok(ImageOwner {
                    storage_type: "Library",
                    storage_id: id,
                    item_id: None,
                })
            } else {
                Err(not_found())
            }
        }
        Some(emby_core::state::MediaResourceKind::Collection) => {
            let collection = emby_db::repo::collections::get_by_id(&state.db, id)
                .await?
                .ok_or_else(not_found)?;
            if user_id.is_nil()
                || collection.user_id.is_none()
                || collection.user_id == Some(user_id)
            {
                Ok(ImageOwner {
                    storage_type: "Collection",
                    storage_id: id,
                    item_id: None,
                })
            } else {
                Err(not_found())
            }
        }
        Some(emby_core::state::MediaResourceKind::Genre) => Ok(ImageOwner {
            storage_type: "Genre",
            storage_id: id,
            item_id: None,
        }),
        Some(
            emby_core::state::MediaResourceKind::Playlist
            | emby_core::state::MediaResourceKind::Person,
        )
        | None => Err(not_found()),
    }
}
