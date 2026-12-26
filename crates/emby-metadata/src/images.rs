//! Image download and local cache management.

use std::io::{self, BufRead, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use emby_core::error::{AppError, AppResult};
use image::GenericImageView;
use reqwest::Client;
use sha2::{Digest, Sha256};
use tracing::{debug, warn};
use uuid::Uuid;

const MAX_IMAGE_BYTES: usize = 32 * 1024 * 1024;
// Each seek past a JPEG segment discards the reader's prefetched bytes.
const IMAGE_HEADER_BUFFER_BYTES: usize = 512;
const MAX_JPEG_MARKERS: usize = 1024;
const MAX_JPEG_FILL_BYTES: usize = 64 * 1024;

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
    // Opening a FIFO can block before we get a descriptor to check.
    validate_image_file(&std::fs::metadata(path)?)?;
    let file = std::fs::File::open(path)?;
    validate_image_file(&file.metadata()?)?;
    read_image_dimensions(io::BufReader::with_capacity(
        IMAGE_HEADER_BUFFER_BYTES,
        file,
    ))
}

fn validate_image_file(metadata: &std::fs::Metadata) -> Result<(), image::ImageError> {
    if !metadata.is_file() {
        let error = io::Error::new(io::ErrorKind::NotFound, "image path is not a regular file");
        return Err(error.into());
    }
    validate_image_header_source_len(metadata.len())
}

fn invalid_image_data(message: &'static str) -> image::ImageError {
    io::Error::new(io::ErrorKind::InvalidData, message).into()
}

fn validate_image_header_source_len(len: u64) -> Result<(), image::ImageError> {
    if len == 0 {
        return Err(invalid_image_data("image source is empty"));
    }
    if len > MAX_STORED_IMAGE_BYTES {
        return Err(invalid_image_data(
            "image source exceeds the 64 MiB render limit",
        ));
    }
    Ok(())
}

fn read_image_dimensions(mut reader: impl BufRead + Seek) -> Result<(u32, u32), image::ImageError> {
    // GIF dimensions live in the logical screen descriptor, before any frames.
    let header = reader.fill_buf()?;
    if header.starts_with(b"GIF87a") || header.starts_with(b"GIF89a") {
        if header.len() < 13 {
            return Err(invalid_image_data("truncated GIF header"));
        }
        return validate_image_dimensions(
            u32::from(u16::from_le_bytes([header[6], header[7]])),
            u32::from(u16::from_le_bytes([header[8], header[9]])),
        );
    }
    if let Some(dimensions) = read_jpeg_dimensions_bounded(&mut reader)? {
        return Ok(dimensions);
    }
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
    validate_image_dimensions(width, height)
}

fn validate_image_dimensions(width: u32, height: u32) -> Result<(u32, u32), image::ImageError> {
    if width == 0 || height == 0 || width > MAX_RENDER_DIMENSION || height > MAX_RENDER_DIMENSION {
        return Err(invalid_image_data("image dimensions exceed limits"));
    }
    Ok((width, height))
}

fn read_jpeg_bytes<const N: usize>(
    reader: &mut impl io::Read,
) -> Result<[u8; N], image::ImageError> {
    let mut bytes = [0; N];
    match reader.read_exact(&mut bytes) {
        Ok(()) => Ok(bytes),
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => {
            Err(invalid_image_data("truncated JPEG header"))
        }
        Err(error) => Err(error.into()),
    }
}

// Bound fill bytes separately so a run of 0xff cannot bypass the marker limit.
fn read_jpeg_marker(
    reader: &mut impl io::Read,
    fill_bytes: &mut usize,
) -> Result<u8, image::ImageError> {
    let [prefix] = read_jpeg_bytes::<1>(reader)?;
    if prefix != 0xff {
        return Err(invalid_image_data("invalid JPEG marker prefix"));
    }
    loop {
        let [marker] = read_jpeg_bytes::<1>(reader)?;
        if marker != 0xff {
            return Ok(marker);
        }
        *fill_bytes += 1;
        if *fill_bytes > MAX_JPEG_FILL_BYTES {
            return Err(invalid_image_data("too many JPEG fill bytes"));
        }
    }
}

/// The JPEG decoder buffers the entire source even for dimensions. Stop at
/// the first frame header and seek past metadata without reading its payload.
fn read_jpeg_dimensions_bounded(
    reader: &mut (impl BufRead + Seek),
) -> Result<Option<(u32, u32)>, image::ImageError> {
    let mut signature = [0; 2];
    let is_jpeg = match reader.read_exact(&mut signature) {
        Ok(()) => signature == [0xff, 0xd8],
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => false,
        Err(error) => return Err(error.into()),
    };
    if !is_jpeg {
        reader.rewind()?;
        return Ok(None);
    }

    let mut fill_bytes = 0;
    for _ in 0..MAX_JPEG_MARKERS {
        let marker = read_jpeg_marker(reader, &mut fill_bytes)?;
        match marker {
            0xd9 | 0xda => return Err(invalid_image_data("JPEG SOS or EOI before SOF")),
            0x00 | 0x01 | 0xd0..=0xd8 => continue,
            _ => {}
        }

        let seg_len = u16::from_be_bytes(read_jpeg_bytes(reader)?);
        if seg_len < 2 {
            return Err(invalid_image_data("invalid JPEG segment length"));
        }
        if matches!(
            marker,
            0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf
        ) {
            if seg_len < 7 {
                return Err(invalid_image_data("short JPEG frame header"));
            }
            let [_precision, h1, h2, w1, w2] = read_jpeg_bytes::<5>(reader)?;
            let height = u32::from(u16::from_be_bytes([h1, h2]));
            let width = u32::from(u16::from_be_bytes([w1, w2]));
            return validate_image_dimensions(width, height).map(Some);
        }
        reader.seek(SeekFrom::Current(i64::from(seg_len - 2)))?;
    }
    Err(invalid_image_data("too many JPEG markers before SOF"))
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
    TaggedImage::new(bytes)
        .store(cache_dir, content_type, format_hint)
        .await
}

/// Keep the SHA-256 tied to the exact bytes that will be published.
pub struct TaggedImage<'a> {
    bytes: &'a [u8],
    tag: String,
}

impl<'a> TaggedImage<'a> {
    pub fn new(bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            tag: image_content_tag(bytes),
        }
    }

    pub fn tag(&self) -> &str {
        &self.tag
    }

    pub async fn store(
        self,
        cache_dir: &Path,
        content_type: Option<&str>,
        format_hint: Option<&str>,
    ) -> AppResult<StoredImageBlob> {
        let Self { bytes, tag } = self;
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
}

/// Remove managed cache files after all database owners release their paths.
/// Looking up live references at deletion time avoids a mutable refcount that
/// could drift after crashes, restores, or manual database maintenance.
pub async fn remove_unreferenced_image_paths(
    pool: &sqlx::PgPool,
    cache_dir: &Path,
    paths: &[String],
) -> Result<u64, sqlx::Error> {
    if paths.is_empty() {
        return Ok(0);
    }
    let unreferenced = emby_db::repo::images::unreferenced_paths(pool, paths).await?;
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
        let Some(path) = removable_image_path(&path, &cache_root, &shared_blob_roots).await else {
            continue;
        };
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

async fn removable_image_path(
    path: &str,
    cache_root: &Path,
    shared_blob_roots: &[PathBuf],
) -> Option<PathBuf> {
    let path = match tokio::fs::canonicalize(path).await {
        Ok(resolved) => resolved,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return None,
        Err(error) => {
            warn!(path, %error, "Cannot resolve unreferenced artwork path");
            return None;
        }
    };
    if !path.starts_with(cache_root) {
        warn!(path = %path.display(), "Refusing to delete artwork outside cache directory");
        return None;
    }
    // Shared content-addressed paths are reclaimed by the daily worker
    // after a grace period. Immediate unlinking could race a concurrent
    // owner that has observed the blob but has not committed its row yet.
    if shared_blob_roots.iter().any(|root| path.starts_with(root)) {
        return None;
    }
    Some(path)
}

/// Download a remote image and place its content-addressed blob in the cache.
pub async fn download_image(
    client: &Client,
    url: &str,
    cache_dir: &Path,
) -> AppResult<StoredImageBlob> {
    let mut resp = crate::provider::get_artwork_response(client, url).await?;
    if !resp.status().is_success() {
        return Err(AppError::InternalError(format!(
            "Image download returned HTTP {}",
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
    fn gif_header_requires_complete_descriptor_and_bounded_size() {
        assert_eq!(
            read_image_dimensions_with_limits(b"GIF89a\x02\x00\x03\x00\x80\x00\x00").ok(),
            Some((2, 3))
        );
        assert!(read_image_dimensions_with_limits(b"GIF89a\x02").is_err());
        assert!(read_image_dimensions_with_limits(b"GIF87a\xff\xff\x03\x00\x80\x00\x00").is_err());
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
    fn jpeg_dimensions_skip_large_exif_and_stop_at_the_frame_header() {
        use std::io::{self, BufReader, Cursor, Read, Seek, SeekFrom};

        struct CountedReader {
            source: Cursor<Vec<u8>>,
            bytes_read: usize,
        }

        impl Read for CountedReader {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                let count = self.source.read(buf)?;
                self.bytes_read += count;
                Ok(count)
            }
        }

        impl Seek for CountedReader {
            fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
                self.source.seek(pos)
            }
        }

        let mut encoded = Cursor::new(Vec::new());
        image::RgbImage::new(321, 479)
            .write_to(&mut encoded, image::ImageFormat::Jpeg)
            .unwrap();
        // Insert a maximum-length APP1 segment immediately after SOI.
        let mut jpeg = b"\xff\xd8\xff\xe1\xff\xffExif\0\0".to_vec();
        jpeg.resize(4 + usize::from(u16::MAX), 0);
        jpeg.extend_from_slice(&encoded.get_ref()[2..]);
        let source = CountedReader {
            source: Cursor::new(jpeg),
            bytes_read: 0,
        };
        let mut reader = BufReader::with_capacity(super::IMAGE_HEADER_BUFFER_BYTES, source);
        assert_eq!(
            super::read_image_dimensions(&mut reader).unwrap(),
            (321, 479)
        );
        assert!(reader.get_ref().bytes_read <= 4096);

        let end = reader.stream_position().unwrap() as usize;
        let jpeg = reader.get_ref().source.get_ref();
        assert_eq!(&jpeg[end - 4..end - 2], &479_u16.to_be_bytes());
        assert_eq!(&jpeg[end - 2..end], &321_u16.to_be_bytes());
        assert!(read_image_dimensions_with_limits(&jpeg[..end - 1]).is_err());
    }

    #[test]
    fn jpeg_dimensions_reject_invalid_segments_and_dimensions() {
        use std::io::ErrorKind;

        for header in [
            b"\xff\xd8\xff".as_slice(),
            b"\xff\xd8\xff\xe1\xff\xffExif",
            b"\xff\xd8\xff\xdb\x00\x01",
            b"\xff\xd8\xff\xda",
            b"\xff\xd8\xff\xd9",
            b"\xff\xd8\xff\xc0\x00\x06\x08\x00\x01\x00\x01",
            b"\xff\xd8\xff\xc0\x00\x0b\x08\x00\x00\x00\x01",
            b"\xff\xd8\xff\xc0\x00\x0b\x08\x00\x01\x20\x01",
        ] {
            assert!(matches!(
                read_image_dimensions_with_limits(header),
                Err(image::ImageError::IoError(error)) if error.kind() == ErrorKind::InvalidData
            ));
        }
    }

    #[test]
    fn jpeg_dimensions_bound_markers_and_fill_bytes_separately() {
        let frame = b"\xff\xff\xc2\x00\x0b\x08\x00\x1d\x00\x11";
        let mut jpeg = b"\xff\xd8".to_vec();
        jpeg.extend([0xff, 0x01].repeat(super::MAX_JPEG_MARKERS - 1));
        jpeg.extend_from_slice(frame);
        assert_eq!(read_image_dimensions_with_limits(&jpeg).unwrap(), (17, 29));

        jpeg.splice(2..2, [0xff, 0xd0]);
        assert!(read_image_dimensions_with_limits(&jpeg).is_err());
        let mut fill = b"\xff\xd8".to_vec();
        fill.resize(2 + super::MAX_JPEG_FILL_BYTES, 0xff);
        fill.extend_from_slice(frame);
        assert!(read_image_dimensions_with_limits(&fill).is_err());
    }

    #[test]
    fn truncated_webp_header_is_rejected() {
        assert!(read_image_dimensions_with_limits(b"RIFF\x20\x00\x00\x00WEBPVP8 ").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn file_header_reader_rejects_special_files_before_open() {
        // Opening a socket would return an OS error, so this catches a missing
        // preflight check without risking a blocked test on a FIFO.
        let path = std::env::temp_dir().join(format!("{}.sock", uuid::Uuid::new_v4()));
        let socket = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let result = read_image_dimensions_from_file_with_limits(&path);
        drop(socket);
        std::fs::remove_file(&path).unwrap();
        assert!(matches!(
            result,
            Err(image::ImageError::IoError(error)) if error.kind() == std::io::ErrorKind::NotFound
        ));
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
