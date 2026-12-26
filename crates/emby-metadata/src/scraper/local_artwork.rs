use super::*;
use emby_scanner::scanner::named_image_type;

#[allow(clippy::too_many_arguments)]
pub(super) async fn apply_local_images(
    pool: &PgPool,
    item_id: i64,
    media_type: MediaType,
    media_path: Option<&Path>,
    local_image_paths: &[PathBuf],
    replace_local_image_paths: &[PathBuf],
    image_tags: &mut HashMap<String, String>,
    backdrop_tags: &mut Vec<String>,
) -> bool {
    if local_image_paths.is_empty() {
        return false;
    }
    let entity_id = match entity_id_for_version(pool, item_id).await {
        Ok(Some(entity_id)) => entity_id,
        Ok(None) => {
            warn!(%item_id, "Cannot attach local images to a missing media version");
            return false;
        }
        Err(error) => {
            warn!(%error, %item_id, "Cannot resolve local image owner");
            return false;
        }
    };
    let mut changed = false;
    for path in local_image_paths {
        let Some(image_type) = local_image_type(media_type, media_path, path) else {
            continue;
        };
        let replace_slot = replace_local_image_paths.iter().any(|p| p == path);
        let backdrop = image_type == "Backdrop";
        let existing_tag = if backdrop {
            backdrop_tags.first().map(String::as_str)
        } else {
            image_tags.get(image_type).map(String::as_str)
        };
        if !replace_slot && existing_tag.is_some() {
            continue;
        }
        let tag = compute_tag(path).await;
        if replace_slot && existing_tag == Some(tag.as_str()) {
            // File content hash is unchanged (e.g. mtime-only touch); skip DB write.
            continue;
        }
        let image = StagedImage {
            image_type: image_type.to_owned(),
            image_index: 0,
            path: path.to_string_lossy().into_owned(),
            tag: tag.clone(),
            width: None,
            height: None,
            size: tokio::fs::metadata(path)
                .await
                .ok()
                .and_then(|m| i64::try_from(m.len()).ok()),
            format: path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("jpg")
                .to_lowercase(),
        };
        let slot = (!backdrop || replace_slot).then_some(0);
        if let Err(error) = upsert_owned_image(pool, "Entity", entity_id, slot, &image).await {
            warn!("Failed to store local {image_type} image for item {item_id}: {error}");
            continue;
        }
        if backdrop {
            if backdrop_tags.is_empty() {
                backdrop_tags.push(tag);
            } else {
                backdrop_tags[0] = tag;
            }
        } else {
            image_tags.insert(image_type.to_string(), tag);
        }
        changed = true;
    }
    changed
}

pub fn local_image_type(
    media_type: MediaType,
    media_path: Option<&Path>,
    image_path: &Path,
) -> Option<&'static str> {
    let stem = image_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let media_stem = media_path
        .and_then(|p| p.file_stem())
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase());

    if media_stem.as_deref() == Some(stem.as_str()) {
        return Some("Primary");
    }

    if let Some(media_stem) = media_stem
        && let Some(suffix) = stem.strip_prefix(&media_stem)
        && let Some(suffix) = suffix.strip_prefix(['-', '.'])
    {
        let image_type = named_image_type(suffix);
        if media_type == MediaType::Episode && image_type == Some("Thumb") {
            return Some("Primary");
        }
        return image_type;
    }
    named_image_type(&stem)
}

pub(super) fn local_artwork_destination(
    media_path: &Path,
    item_type: &str,
    image_type: &str,
    image_index: i32,
    format: &str,
    is_directory: bool,
    shared_movie_folder: bool,
) -> Option<PathBuf> {
    let ext = format.trim().trim_start_matches('.');
    let ext = if ext.is_empty() { "jpg" } else { ext };
    if item_type.eq_ignore_ascii_case("Episode") {
        let parent = media_path.parent()?;
        if image_type.eq_ignore_ascii_case("Primary") {
            let stem = media_path.file_stem()?.to_str()?;
            return Some(parent.join(format!("{stem}-thumb.{ext}")));
        }
        return None;
    }
    let is_folder_target = is_directory
        || item_type.eq_ignore_ascii_case("Series")
        || item_type.eq_ignore_ascii_case("Season");
    let target_dir = if is_folder_target {
        media_path
    } else {
        media_path.parent()?
    };
    let base_name = match image_type {
        "Primary" => format!("poster.{ext}"),
        "Backdrop" => {
            if image_index <= 0 {
                format!("fanart.{ext}")
            } else {
                format!("fanart{image_index}.{ext}")
            }
        }
        "Logo" => format!("clearlogo.{ext}"),
        "Thumb" => format!("landscape.{ext}"),
        "Banner" => format!("banner.{ext}"),
        "Disc" => format!("disc.{ext}"),
        "Art" => format!("clearart.{ext}"),
        _ => return None,
    };
    let file_name = if !is_folder_target && shared_movie_folder {
        let stem = media_path.file_stem()?.to_str()?;
        format!("{stem}-{base_name}")
    } else {
        base_name
    };
    Some(target_dir.join(file_name))
}

async fn parent_has_multiple_videos(media_path: &Path) -> bool {
    let Some(parent) = media_path.parent() else {
        return false;
    };
    let Ok(mut entries) = tokio::fs::read_dir(parent).await else {
        return false;
    };
    let mut video_count = 0usize;
    while let Ok(Some(entry)) = entries.next_entry().await {
        if emby_scanner::formats::is_media_file(&entry.path()) {
            video_count += 1;
            if video_count >= 2 {
                return true;
            }
        }
    }
    false
}

pub(super) async fn save_local_artwork_copy(
    media_path: Option<&Path>,
    item_type: &str,
    image_type: &str,
    image_index: i32,
    blob_path: &Path,
    format: &str,
    overwrite: bool,
) {
    let Some(media_path) = media_path else {
        return;
    };
    let is_directory = tokio::fs::metadata(media_path)
        .await
        .map(|meta| meta.is_dir())
        .unwrap_or(false);
    let shared_movie_folder = if !is_directory
        && !item_type.eq_ignore_ascii_case("Series")
        && !item_type.eq_ignore_ascii_case("Season")
        && !item_type.eq_ignore_ascii_case("Episode")
    {
        parent_has_multiple_videos(media_path).await
    } else {
        false
    };
    let Some(dest) = local_artwork_destination(
        media_path,
        item_type,
        image_type,
        image_index,
        format,
        is_directory,
        shared_movie_folder,
    ) else {
        return;
    };
    if !overwrite && tokio::fs::try_exists(&dest).await.unwrap_or(false) {
        return;
    }
    let bytes = match tokio::fs::read(blob_path).await {
        Ok(bytes) => bytes,
        Err(error) => {
            warn!(
                src = %blob_path.display(),
                %error,
                "Cannot read cached artwork blob for local folder export"
            );
            return;
        }
    };
    write_artwork_copy(&dest, &bytes, overwrite).await;
}

async fn record_artwork_self_write(dest: &Path, bytes: &[u8]) {
    emby_scanner::record_recent_linlang_write(dest, bytes);
    if let Ok(Ok(canonical)) = tokio::time::timeout(
        std::time::Duration::from_millis(100),
        tokio::fs::canonicalize(dest),
    )
    .await
        && canonical != dest
    {
        emby_scanner::record_recent_linlang_write(&canonical, bytes);
    }
}

async fn fallback_create_new_artwork(dest: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use tokio::io::AsyncWriteExt;
    match tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dest)
        .await
    {
        Ok(mut file) => {
            let write_result = async {
                file.write_all(bytes).await?;
                file.flush().await
            }
            .await;
            drop(file);
            match write_result {
                Ok(()) => {
                    record_artwork_self_write(dest, bytes).await;
                    Ok(())
                }
                Err(error) => {
                    emby_scanner::remove_recent_linlang_write(dest);
                    let _ = tokio::fs::remove_file(dest).await;
                    Err(error)
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => {
            emby_scanner::remove_recent_linlang_write(dest);
            Err(error)
        }
    }
}

async fn write_artwork_copy_no_clobber(dest: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use tokio::io::AsyncWriteExt;
    if tokio::fs::try_exists(dest).await.unwrap_or(false) {
        return Ok(());
    }
    let file_name = dest
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("artwork");
    let temp_path = dest.with_file_name(format!(
        ".{file_name}.linlang-{}.tmp",
        uuid::Uuid::new_v4().simple()
    ));
    let stage_result = async {
        let mut file = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)
            .await?;
        file.write_all(bytes).await?;
        file.flush().await
    }
    .await;
    if let Err(error) = stage_result {
        let _ = tokio::fs::remove_file(&temp_path).await;
        return Err(error);
    }

    emby_scanner::record_recent_linlang_write(dest, bytes);
    let link_result = tokio::fs::hard_link(&temp_path, dest).await;
    let _ = tokio::fs::remove_file(&temp_path).await;

    match link_result {
        Ok(()) => {
            record_artwork_self_write(dest, bytes).await;
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::Unsupported
                    | std::io::ErrorKind::PermissionDenied
                    | std::io::ErrorKind::InvalidInput
            ) =>
        {
            fallback_create_new_artwork(dest, bytes).await
        }
        Err(error) => {
            emby_scanner::remove_recent_linlang_write(dest);
            Err(error)
        }
    }
}

pub(super) async fn write_artwork_copy(dest: &Path, bytes: &[u8], overwrite: bool) {
    if overwrite {
        if let Err(error) = emby_scanner::atomic_write_bytes(dest, bytes, "artwork").await {
            warn!(
                dest = %dest.display(),
                %error,
                "Cannot overwrite local artwork copy alongside media file"
            );
        }
        return;
    }
    if let Err(error) = write_artwork_copy_no_clobber(dest, bytes).await {
        warn!(
            dest = %dest.display(),
            %error,
            "Cannot save local artwork copy alongside media file"
        );
    }
}

/// 计算图片文件的 tag
const MAX_LOCAL_IMAGE_HASH_BYTES: u64 = 32 * 1024 * 1024;

pub(super) async fn compute_tag(path: &Path) -> String {
    use sha2::{Digest, Sha256};
    use tokio::io::AsyncReadExt;

    if let Ok(mut file) = tokio::fs::File::open(path).await
        && let Ok(meta) = file.metadata().await
        && meta.is_file()
        && meta.len() > 0
        && meta.len() <= MAX_LOCAL_IMAGE_HASH_BYTES
    {
        let mut hasher = Sha256::new();
        let mut buf = vec![0_u8; 16 * 1024];
        let mut read_ok = true;
        loop {
            match file.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => hasher.update(&buf[..n]),
                Err(_) => {
                    read_ok = false;
                    break;
                }
            }
        }
        if read_ok {
            let digest = hasher.finalize();
            return hex::encode(&digest[..8]);
        }
    }

    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut h = DefaultHasher::new();
    path.hash(&mut h);
    if let Ok(meta) = tokio::fs::metadata(path).await {
        meta.len().hash(&mut h);
        if let Ok(modified) = meta.modified()
            && let Ok(elapsed) = modified.duration_since(std::time::UNIX_EPOCH)
        {
            elapsed.as_nanos().hash(&mut h);
        }
    }
    format!("{:016x}", h.finish())
}
