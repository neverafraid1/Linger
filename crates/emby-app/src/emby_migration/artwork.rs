use super::*;
use crate::image_store::save_imported_image_bytes;

pub(super) async fn import_artwork(
    state: &AppState,
    source: &SourceEmby,
    source_item: &Value,
    owner_type: &'static str,
    owner_id: i64,
    imported_images: &Arc<ImportedImageCache>,
) -> AppResult<()> {
    let source_id = string_field(source_item, "Id")
        .ok_or_else(|| AppError::ValidationError("Source item has no Id".into()))?;
    let mut first_error = None;
    for (image_type, index) in image_descriptors(source_item) {
        let key = (owner_type.to_owned(), owner_id, image_type.clone(), index);
        let image_lock = imported_images.locks.lock_for(key.clone());
        let _image_guard = image_lock.lock().await;
        if imported_images.completed.lock().await.contains(&key) {
            continue;
        }
        let result = async {
            if let Some(image) = source
                .image("Items", &source_id, &image_type, index)
                .await?
            {
                save_imported_image_bytes(
                    state,
                    owner_type,
                    owner_id,
                    &image_type,
                    index,
                    &image.bytes,
                    image.content_type.as_deref(),
                )
                .await?;
            }
            Ok::<(), AppError>(())
        }
        .await;
        if let Err(error) = result {
            if first_error.is_none() {
                first_error = Some(error);
            }
            continue;
        }
        // Mark a missing image as completed too: the source explicitly
        // advertised the tag but returned 404, and retrying it for every
        // physical version would only multiply the same failed request.
        imported_images.completed.lock().await.insert(key);
    }
    match first_error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

pub fn image_descriptors(item: &Value) -> Vec<(String, i32)> {
    let mut descriptors = Vec::new();
    if let Some(tags) = item.get("ImageTags").and_then(Value::as_object) {
        descriptors.extend(
            tags.iter()
                .filter(|(_, tag)| tag.as_str().is_some_and(|value| !value.is_empty()))
                .map(|(image_type, _)| (image_type.clone(), 0)),
        );
    }
    if let Some(backdrops) = item.get("BackdropImageTags").and_then(Value::as_array) {
        for (index, tag) in backdrops.iter().enumerate() {
            if tag.as_str().is_some_and(|value| !value.is_empty())
                && let Ok(index) = i32::try_from(index)
            {
                descriptors.push(("Backdrop".into(), index));
            }
        }
    }
    if let Some(chapters) = item.get("Chapters").and_then(Value::as_array) {
        for (index, chapter) in chapters.iter().enumerate() {
            if chapter
                .get("ImageTag")
                .and_then(Value::as_str)
                .is_some_and(|value| !value.is_empty())
                && let Ok(index) = i32::try_from(index)
            {
                descriptors.push(("Chapter".into(), index));
            }
        }
    }
    descriptors.sort();
    descriptors.dedup();
    descriptors
}

pub(super) async fn import_library_artwork(
    state: &AppState,
    source: &SourceEmby,
    source_library: &SourceLibrary,
    library_id: i64,
) -> AppResult<()> {
    if let Some(image) = source
        .image(
            "Items",
            source_library
                .primary_image_item_id
                .as_deref()
                .unwrap_or(&source_library.item_id),
            "Primary",
            0,
        )
        .await?
    {
        save_imported_image_bytes(
            state,
            "Library",
            library_id,
            "Primary",
            0,
            &image.bytes,
            image.content_type.as_deref(),
        )
        .await?;
    }
    Ok(())
}

/// Shared cancellation-aware primary-artwork import stage for both media
/// libraries and the system `boxsets` collection library. Returns `false` when
/// cancelled so the caller exits immediately without marking the library done.
pub(super) async fn import_library_artwork_stage(
    state: &AppState,
    source: &SourceEmby,
    source_library: &SourceLibrary,
    library_id: i64,
    library_failed: &mut bool,
    cancel_rx: &mut ImportCancellation,
    reporter: &mut ProgressReporter<'_>,
) -> bool {
    let artwork = import_library_artwork(state, source, source_library, library_id);
    let Some(result) = until_cancelled(cancel_rx, artwork).await else {
        return false;
    };
    if let Err(error) = result {
        reporter
            .progress
            .record_library_failure("artwork", source_library, &error);
        *library_failed = true;
        reporter.progress.enter_phase(
            "artwork",
            Some(&source_library.name),
            Some("Library"),
            format!("媒体库 {} 的封面导入失败：{}", source_library.name, error),
        );
        tracing::warn!(
            library = %source_library.name,
            %error,
            "Emby import could not import library artwork"
        );
        reporter.report_progress(true).await;
    }
    true
}
