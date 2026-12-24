//! Image download and local cache management.

use std::path::{Path, PathBuf};

use emby_core::error::{AppError, AppResult};
use image::GenericImageView;
use reqwest::Client;
use sha2::{Digest, Sha256};
use tracing::{debug, warn};
use uuid::Uuid;

const MAX_IMAGE_BYTES: usize = 32 * 1024 * 1024;

pub const MAX_STORED_IMAGE_BYTES: u64 = 64 * 1024 * 1024;
pub const MAX_RENDER_DIMENSION: u32 = 8192;
// Posters are decoded at their source resolution before they can be resized.
// Keep one deliberately generous lane, but never let a quick media-library
// scroll retain multiple 256 MiB allocator arenas in the server process.
const MAX_IMAGE_DECODE_ALLOC: u64 = 128 * 1024 * 1024;

fn image_limits() -> image::Limits {
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_RENDER_DIMENSION);
    limits.max_image_height = Some(MAX_RENDER_DIMENSION);
    limits.max_alloc = Some(MAX_IMAGE_DECODE_ALLOC);
    limits
}

pub fn decode_image_with_limits(source: &[u8]) -> Result<image::DynamicImage, image::ImageError> {
    if source.len() as u64 > MAX_STORED_IMAGE_BYTES {
        return Err(image::ImageError::IoError(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "image source exceeds the 64 MiB render limit",
        )));
    }
    let mut reader = image::ImageReader::new(std::io::Cursor::new(source)).with_guessed_format()?;
    reader.limits(image_limits());
    reader.decode()
}

/// Reads image dimensions from format headers without decompressing full pixel
/// buffers, while rejecting unknown formats, zero dimensions, and images
/// exceeding `MAX_STORED_IMAGE_BYTES` or `MAX_RENDER_DIMENSION`.
pub fn read_image_dimensions_with_limits(source: &[u8]) -> Result<(u32, u32), image::ImageError> {
    validate_image_header_source_len(source.len() as u64)?;
    read_image_dimensions(std::io::Cursor::new(source))
}

/// Read a stored image's header on a blocking worker without decoding its pixels.
// runtime-guard: allow-blocking(spawn_blocking-image-header-reader)
pub fn read_image_dimensions_from_file_with_limits(
    path: &Path,
) -> Result<(u32, u32), image::ImageError> {
    let file = std::fs::File::open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(image::ImageError::IoError(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "image path is not a regular file",
        )));
    }
    validate_image_header_source_len(metadata.len())?;
    read_image_dimensions(std::io::BufReader::new(file))
}

fn validate_image_header_source_len(len: u64) -> Result<(), image::ImageError> {
    if len == 0 {
        return Err(image::ImageError::IoError(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "image source is empty",
        )));
    }
    if len > MAX_STORED_IMAGE_BYTES {
        return Err(image::ImageError::IoError(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "image source exceeds the 64 MiB render limit",
        )));
    }
    Ok(())
}

fn read_image_dimensions(
    reader: impl std::io::BufRead + std::io::Seek,
) -> Result<(u32, u32), image::ImageError> {
    let mut reader = image::ImageReader::new(reader).with_guessed_format()?;
    if reader.format().is_none() {
        return Err(image::ImageError::Unsupported(
            image::error::UnsupportedError::from_format_and_kind(
                image::error::ImageFormatHint::Unknown,
                image::error::UnsupportedErrorKind::Format(image::error::ImageFormatHint::Unknown),
            ),
        ));
    }
    reader.limits(image_limits());
    let (width, height) = reader.into_dimensions()?;
    if width == 0 || height == 0 || width > MAX_RENDER_DIMENSION || height > MAX_RENDER_DIMENSION {
        return Err(image::ImageError::IoError(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "image dimensions exceed limits",
        )));
    }
    Ok((width, height))
}

#[derive(Debug, Clone)]
pub struct StoredImageBlob {
    pub path: PathBuf,
    pub tag: String,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub size: i64,
    pub format: String,
    pub already_existed: bool,
}

/// Stable content identity shared by scraper, upload, and Emby import paths.
pub fn image_content_tag(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// Store original image bytes once for the whole installation. Database rows
/// remain the source of ownership; the blob path is deliberately independent
/// of an item/person ID so identical artwork can be shared safely.
pub async fn store_image_blob(
    cache_dir: &Path,
    bytes: &[u8],
    content_type: Option<&str>,
    format_hint: Option<&str>,
) -> AppResult<StoredImageBlob> {
    let tag = image_content_tag(bytes);
    let format = normalized_image_format(content_type, format_hint, bytes).to_string();
    let directory = cache_dir.join("images").join("blobs").join(&tag[..2]);
    tokio::fs::create_dir_all(&directory)
        .await
        .map_err(|error| {
            AppError::IoError(std::io::Error::new(
                error.kind(),
                format!("Cannot create image blob directory: {error}"),
            ))
        })?;
    let path = directory.join(format!("{tag}.{format}"));
    let already_existed = tokio::fs::metadata(&path)
        .await
        .is_ok_and(|metadata| metadata.is_file());
    if already_existed {
        // Refresh mtime when reusing an existing blob so the daily orphan
        // pruner's grace window never unlinks a blob that was just re-referenced
        // after its snapshot query completed.
        let touch_path = path.clone();
        let _ = tokio::task::spawn_blocking(move || {
            // runtime-guard: allow-blocking(spawn_blocking-blob-mtime)
            if let Ok(file) = std::fs::OpenOptions::new().write(true).open(&touch_path) {
                let _ = file.set_modified(std::time::SystemTime::now());
            }
        })
        .await;
    } else {
        let temporary = directory.join(format!(".{tag}.{}.tmp", Uuid::new_v4()));
        tokio::fs::write(&temporary, bytes).await.map_err(|error| {
            AppError::IoError(std::io::Error::new(
                error.kind(),
                format!("Cannot write image blob: {error}"),
            ))
        })?;
        if let Err(error) = tokio::fs::rename(&temporary, &path).await {
            let _ = tokio::fs::remove_file(&temporary).await;
            // A concurrent writer can publish the same content first.
            if !tokio::fs::metadata(&path)
                .await
                .is_ok_and(|metadata| metadata.is_file())
            {
                return Err(AppError::IoError(std::io::Error::new(
                    error.kind(),
                    format!("Cannot publish image blob: {error}"),
                )));
            }
        }
    }
    Ok(StoredImageBlob {
        path,
        tag,
        width: None,
        height: None,
        size: i64::try_from(bytes.len())
            .map_err(|_| AppError::ValidationError("Image is too large".into()))?,
        format,
        already_existed,
    })
}

/// Remove managed cache files after all database owners release their paths.
/// Looking up live references at deletion time avoids a mutable refcount that
/// could drift after crashes, restores, or manual database maintenance.
#[expect(
    clippy::cognitive_complexity,
    reason = "subproject-3: separate image reference checks and removal"
)]
pub async fn remove_unreferenced_image_paths(
    pool: &sqlx::PgPool,
    cache_dir: &Path,
    paths: &[String],
) -> Result<u64, sqlx::Error> {
    if paths.is_empty() {
        return Ok(0);
    }
    let unreferenced: Vec<String> = sqlx::query_scalar(
        r#"SELECT DISTINCT candidate.path
           FROM UNNEST($1::text[]) AS candidate(path)
           WHERE NULLIF(candidate.path, '') IS NOT NULL
             AND NOT EXISTS (SELECT 1 FROM images image WHERE image.path = candidate.path)
             AND NOT EXISTS (
                 SELECT 1 FROM user_images user_image
                  WHERE user_image.path = candidate.path
             )
             AND NOT EXISTS (
                 SELECT 1 FROM people person
                  WHERE person.image_path = candidate.path
                    AND person.image_path IS NOT NULL
                    AND person.image_path <> ''
             )"#,
    )
    .bind(paths)
    .fetch_all(pool)
    .await?;
    let cache_root = match tokio::fs::canonicalize(cache_dir).await {
        Ok(root) => root,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => {
            warn!(
                cache_dir = %cache_dir.display(),
                %error,
                "Cannot resolve artwork cache directory for cleanup"
            );
            return Ok(0);
        }
    };
    let shared_blob_roots = [
        cache_root.join("images").join("blobs"),
        cache_root.join("emby-import-images"),
    ];
    let mut removed = 0;
    for path in unreferenced {
        let path = match tokio::fs::canonicalize(&path).await {
            Ok(resolved) => resolved,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                warn!(path, %error, "Cannot resolve unreferenced artwork path");
                continue;
            }
        };
        if !path.starts_with(&cache_root) {
            warn!(path = %path.display(), "Refusing to delete artwork outside cache directory");
            continue;
        }
        // Shared content-addressed paths are reclaimed by the daily worker
        // after a grace period. Immediate unlinking could race a concurrent
        // owner that has observed the blob but has not committed its row yet.
        if shared_blob_roots.iter().any(|root| path.starts_with(root)) {
            continue;
        }
        match tokio::fs::remove_file(&path).await {
            Ok(()) => removed += 1,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                warn!(path = %path.display(), %error, "Failed to delete unreferenced artwork")
            }
        }
    }
    Ok(removed)
}

/// Download a remote image and place its content-addressed blob in the cache.
pub async fn download_image(
    client: &Client,
    url: &str,
    cache_dir: &Path,
) -> AppResult<StoredImageBlob> {
    debug!("Downloading image: {url}");
    let mut resp =
        client.get(url).send().await.map_err(|e| {
            AppError::InternalError(format!("Image download failed for '{url}': {e}"))
        })?;

    if !resp.status().is_success() {
        return Err(AppError::InternalError(format!(
            "Image download returned HTTP {} for '{url}'",
            resp.status()
        )));
    }

    if resp
        .content_length()
        .is_some_and(|size| size > MAX_IMAGE_BYTES as u64)
    {
        return Err(AppError::ValidationError(format!(
            "Remote image exceeds the {} MiB limit",
            MAX_IMAGE_BYTES / 1024 / 1024
        )));
    }
    let content_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let mut bytes = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| AppError::InternalError(format!("Image read failed: {e}")))?
    {
        if bytes
            .len()
            .checked_add(chunk.len())
            .is_none_or(|size| size > MAX_IMAGE_BYTES)
        {
            return Err(AppError::ValidationError(format!(
                "Remote image exceeds the {} MiB limit",
                MAX_IMAGE_BYTES / 1024 / 1024
            )));
        }
        bytes.extend_from_slice(&chunk);
    }

    let (bytes, (width, height)) = tokio::task::spawn_blocking(move || {
        let dimensions = decode_image_with_limits(&bytes)
            .map_err(|_| AppError::ValidationError("Invalid or corrupt remote image".into()))?
            .dimensions();
        Ok::<_, AppError>((bytes, dimensions))
    })
    .await
    .map_err(|error| AppError::InternalError(format!("Image validation failed: {error}")))??;
    let format_hint = image_extension(url);
    let mut stored = store_image_blob(
        cache_dir,
        &bytes,
        content_type.as_deref(),
        Some(format_hint),
    )
    .await?;
    stored.width = Some(width);
    stored.height = Some(height);
    debug!(path = %stored.path.display(), reused = stored.already_existed, "Stored image blob");
    Ok(stored)
}

fn image_extension(url: &str) -> &'static str {
    let extension = reqwest::Url::parse(url).ok().and_then(|url| {
        Path::new(url.path())
            .extension()
            .and_then(|extension| extension.to_str())
            .map(str::to_ascii_lowercase)
    });
    match extension.as_deref() {
        Some("jpeg") => "jpeg",
        Some("png") => "png",
        Some("webp") => "webp",
        Some("gif") => "gif",
        Some("bmp") => "bmp",
        Some("tif") => "tif",
        Some("tiff") => "tiff",
        _ => "jpg",
    }
}

fn normalized_image_format(
    content_type: Option<&str>,
    format_hint: Option<&str>,
    bytes: &[u8],
) -> &'static str {
    // Prefer file signatures so inconsistent upstream Content-Type headers do
    // not create two physical paths for identical bytes.
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return "png";
    }
    if bytes.starts_with(b"\xff\xd8\xff") {
        return "jpg";
    }
    if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        return "webp";
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return "gif";
    }
    if bytes.starts_with(b"BM") {
        return "bmp";
    }
    let content_type = content_type.unwrap_or_default().to_ascii_lowercase();
    if content_type.contains("png") {
        return "png";
    }
    if content_type.contains("webp") {
        return "webp";
    }
    if content_type.contains("gif") {
        return "gif";
    }
    if content_type.contains("bmp") {
        return "bmp";
    }
    if content_type.contains("tiff") {
        return "tiff";
    }
    if content_type.contains("jpeg") || content_type.contains("jpg") {
        return "jpg";
    }
    match format_hint
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "png" => "png",
        "webp" => "webp",
        "gif" => "gif",
        "bmp" => "bmp",
        "tif" | "tiff" => "tiff",
        _ => "jpg",
    }
}

#[cfg(test)]
mod tests {
    use super::{
        MAX_RENDER_DIMENSION, MAX_STORED_IMAGE_BYTES, image_content_tag, image_extension,
        read_image_dimensions_from_file_with_limits, read_image_dimensions_with_limits,
        store_image_blob,
    };

    #[test]
    fn rejects_non_images_and_truncated_payloads() {
        for bytes in [
            b"".as_slice(),
            b"<html>error</html>",
            b"\x89PNG\r\n\x1a\nbroken",
            b"\xff\xd8\xff",
        ] {
            assert!(super::decode_image_with_limits(bytes).is_err());
        }
    }

    #[test]
    fn image_extension_uses_only_a_safe_url_path_extension() {
        assert_eq!(
            image_extension("https://example.test/poster.PNG?token=a.b"),
            "png"
        );
        assert_eq!(image_extension("https://example.test/image"), "jpg");
        assert_eq!(
            image_extension("https://example.test/image.exe?name=poster.jpg"),
            "jpg"
        );
    }

    #[tokio::test]
    async fn identical_content_reuses_one_blob_and_signature_controls_extension() {
        let cache_dir =
            std::env::temp_dir().join(format!("linlang-image-blob-{}", uuid::Uuid::new_v4()));
        let png = b"\x89PNG\r\n\x1a\nnot-a-decoded-image";
        let first = store_image_blob(&cache_dir, png, Some("image/jpeg"), Some("jpg"))
            .await
            .unwrap();
        let second = store_image_blob(&cache_dir, png, Some("image/png"), Some("png"))
            .await
            .unwrap();

        assert_eq!(first.tag, image_content_tag(png));
        assert_eq!(first.path, second.path);
        assert_eq!((first.width, first.height), (None, None));
        assert!(!first.already_existed);
        assert!(second.already_existed);
        assert_eq!(first.format, "png");
        tokio::fs::remove_dir_all(cache_dir).await.unwrap();
    }

    #[tokio::test]
    async fn reusing_old_blob_refreshes_mtime_for_orphan_grace_window() {
        let cache_dir =
            std::env::temp_dir().join(format!("linlang-image-mtime-{}", uuid::Uuid::new_v4()));
        let png = b"\x89PNG\r\n\x1a\nreused-blob-mtime-test";
        let first = store_image_blob(&cache_dir, png, Some("image/png"), Some("png"))
            .await
            .unwrap();
        let stale_time = std::time::SystemTime::now() - std::time::Duration::from_secs(48 * 3600);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&first.path)
            .unwrap()
            .set_modified(stale_time)
            .unwrap();

        let reused = store_image_blob(&cache_dir, png, Some("image/png"), Some("png"))
            .await
            .unwrap();
        assert!(reused.already_existed);
        let refreshed_mtime = std::fs::metadata(&reused.path).unwrap().modified().unwrap();
        assert!(
            refreshed_mtime > stale_time + std::time::Duration::from_secs(3600),
            "reusing a stale blob must refresh mtime so the daily orphan pruner grace window protects it"
        );
        tokio::fs::remove_dir_all(cache_dir).await.unwrap();
    }

    #[test]
    fn read_image_dimensions_with_limits_parses_valid_headers_and_rejects_invalid() {
        let mut png_bytes = Vec::new();
        let img = image::RgbaImage::new(17, 29);
        img.write_to(
            &mut std::io::Cursor::new(&mut png_bytes),
            image::ImageFormat::Png,
        )
        .unwrap();
        assert_eq!(
            read_image_dimensions_with_limits(&png_bytes).unwrap(),
            (17, 29)
        );

        assert!(read_image_dimensions_with_limits(&[]).is_err());
        assert!(read_image_dimensions_with_limits(b"not an image").is_err());

        // Patch PNG IHDR width/height (bytes 16..24) to exceed MAX_RENDER_DIMENSION.
        let mut oversized = png_bytes.clone();
        oversized[16..20].copy_from_slice(&(MAX_RENDER_DIMENSION + 1).to_be_bytes());
        assert!(read_image_dimensions_with_limits(&oversized).is_err());
    }

    #[test]
    fn read_image_dimensions_from_file_with_limits_handles_valid_missing_directory_and_oversized() {
        use image::ImageError;
        use std::io::ErrorKind;

        let dir =
            std::env::temp_dir().join(format!("linlang-image-header-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("poster.png");
        for missing in [&path, &dir] {
            assert!(matches!(
                read_image_dimensions_from_file_with_limits(missing),
                Err(ImageError::IoError(error)) if error.kind() == ErrorKind::NotFound
            ));
        }

        image::RgbaImage::new(19, 27).save(&path).unwrap();
        assert_eq!(
            read_image_dimensions_from_file_with_limits(&path).unwrap(),
            (19, 27)
        );

        let mut png = std::fs::read(&path).unwrap();
        png[16..20].copy_from_slice(&(MAX_RENDER_DIMENSION + 1).to_be_bytes());
        std::fs::write(&path, png).unwrap();
        assert!(read_image_dimensions_from_file_with_limits(&path).is_err());
        // Also exercise the dimension limit with a valid IHDR checksum.
        image::RgbaImage::new(1, MAX_RENDER_DIMENSION + 1)
            .save(&path)
            .unwrap();
        assert!(read_image_dimensions_from_file_with_limits(&path).is_err());

        std::fs::write(&path, b"not an image").unwrap();
        assert!(matches!(
            read_image_dimensions_from_file_with_limits(&path),
            Err(ImageError::Unsupported(_))
        ));
        for len in [0, MAX_STORED_IMAGE_BYTES + 1] {
            std::fs::File::create(&path).unwrap().set_len(len).unwrap();
            assert!(matches!(
                read_image_dimensions_from_file_with_limits(&path),
                Err(ImageError::IoError(error)) if error.kind() == ErrorKind::InvalidData
            ));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}
