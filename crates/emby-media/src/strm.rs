//! STRM file handler — parses .strm files and provides a unified MediaSource abstraction.
//!
//! A .strm file is a plain text file containing either:
//! - A local filesystem path (absolute)
//! - A remote HTTP/HTTPS/RTMP/RTSP URL
//!
//! The upper layers (probe, transcode) work with `MediaSource` and never need to
//! distinguish between local and remote sources.

use std::path::{Path, PathBuf};

use bytes::Bytes;
use emby_core::error::{AppError, AppResult};
use emby_dto::enums::MediaProtocol;
use futures_util::{Stream, TryStreamExt};
use reqwest::Client;
use tokio::io::AsyncReadExt;

/// STRM files contain one text target. A size limit prevents a malformed file
/// from turning metadata probing or deletion into an unbounded allocation.
pub const MAX_STRM_FILE_BYTES: u64 = 1024 * 1024;

pub async fn read_strm_file(path: &Path) -> AppResult<String> {
    let file = tokio::fs::File::open(path).await?;
    let mut bytes = Vec::new();
    file.take(MAX_STRM_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .await?;
    if bytes.len() as u64 > MAX_STRM_FILE_BYTES {
        return Err(AppError::ValidationError(format!(
            "STRM file exceeds the {} KiB limit",
            MAX_STRM_FILE_BYTES / 1024
        )));
    }
    String::from_utf8(bytes)
        .map_err(|_| AppError::ValidationError("STRM file is not valid UTF-8".into()))
}

/// Unified media source abstraction — hides the difference between local files and remote URLs.
#[derive(Debug, Clone)]
pub enum MediaSource {
    /// A local filesystem path (regular file or .strm pointing to local path).
    Local { path: PathBuf },
    /// A remote media URL (from a .strm file).
    Remote { url: String },
}

impl MediaSource {
    /// Parse the content of a .strm file and return the appropriate MediaSource.
    pub fn from_strm_content(content: &str) -> AppResult<Self> {
        let line = first_target(content)
            .ok_or_else(|| AppError::ValidationError("STRM file is empty".into()))?;

        if is_remote_media_url(line) {
            Ok(Self::Remote {
                url: line.to_string(),
            })
        } else if is_local_path(line) {
            Ok(Self::Local {
                path: PathBuf::from(line),
            })
        } else {
            Err(AppError::ValidationError(format!(
                "Invalid STRM content: '{line}' — expected absolute path or remote media URL"
            )))
        }
    }

    /// Build a MediaSource directly from a local path (non-STRM media file).
    pub fn local(path: impl Into<PathBuf>) -> Self {
        Self::Local { path: path.into() }
    }

    /// Returns the path/URL as a string suitable for passing to FFmpeg.
    pub fn as_ffmpeg_input(&self) -> String {
        match self {
            Self::Local { path } => path.display().to_string(),
            Self::Remote { url } => url.clone(),
        }
    }

    /// Returns true if this source is a remote URL.
    pub fn is_remote(&self) -> bool {
        matches!(self, Self::Remote { .. })
    }

    /// Build a source from a target that has already been resolved relative
    /// to its `.strm` wrapper. Unknown URL schemes stay remote: treating one
    /// as a local path would make the scanner, probe and deletion paths
    /// disagree about the same STRM entry.
    pub fn from_resolved_strm_target(target: impl Into<String>) -> Self {
        let target = target.into();
        if is_remote_target(&target) {
            Self::Remote { url: target }
        } else {
            Self::Local {
                path: PathBuf::from(target),
            }
        }
    }
}

fn first_target(content: &str) -> Option<&str> {
    content
        .trim_start_matches('\u{feff}')
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
}

/// All URL schemes are remote for filesystem and extraction decisions.
/// The smaller set of supported live inputs is checked by `is_remote_media_url`.
pub fn is_remote_target(target: &str) -> bool {
    target.contains("://")
}

/// Resolve relative files against their wrapper, preserving URLs verbatim.
pub fn resolve_strm_target(strm_path: &Path, content: &str) -> Option<MediaSource> {
    let target = first_target(content)?;
    if is_remote_target(target) || is_local_path(target) {
        return Some(MediaSource::from_resolved_strm_target(target));
    }
    Some(MediaSource::local(strm_path.parent()?.join(target)))
}

/// Determine if a string looks like a local filesystem path.
///
/// Handles:
/// - Unix absolute paths:    `/media/movie.mkv`
/// - Windows drive paths:    `C:\media\movie.mkv`  or  `C:/media/movie.mkv`
/// - Windows UNC paths:      `\\server\share\movie.mkv`  or  `//server/share/movie.mkv`
/// - Any path `std::path::Path::is_absolute()` considers absolute
fn is_local_path(s: &str) -> bool {
    s.starts_with("\\\\")
        || s.starts_with("//")
        || looks_like_windows_drive_path(s)
        || Path::new(s).is_absolute()
}

fn looks_like_windows_drive_path(target: &str) -> bool {
    let bytes = target.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
}

pub fn is_remote_media_url(s: &str) -> bool {
    remote_media_protocol(s).is_some()
}

/// Protocols accepted for remote playback and probing. The catalog also
/// describes legacy FTP/MMS sources which must not broaden this set.
pub fn remote_media_protocol(input: &str) -> Option<MediaProtocol> {
    let (scheme, _) = input.split_once("://")?;
    if scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https") {
        Some(MediaProtocol::Http)
    } else if scheme.eq_ignore_ascii_case("rtmp") {
        Some(MediaProtocol::Rtmp)
    } else if scheme.eq_ignore_ascii_case("rtsp") {
        Some(MediaProtocol::Rtsp)
    } else {
        None
    }
}

/// Remove credentials and query values before a media URL reaches logs.
/// Signed STRM URLs commonly carry long-lived access tokens in either place.
pub fn redact_media_url(url: &str) -> String {
    let Ok(mut parsed) = reqwest::Url::parse(url) else {
        return "<invalid-media-url>".into();
    };
    if !parsed.username().is_empty() || parsed.password().is_some() {
        let _ = parsed.set_username("***");
        let _ = parsed.set_password(None);
    }
    if parsed.query().is_some() {
        parsed.set_query(Some("***"));
    }
    parsed.set_fragment(None);
    parsed.to_string()
}

/// Redact URL credentials embedded in FFmpeg diagnostic output while keeping
/// the surrounding error message useful to administrators.
pub fn redact_media_urls_in_text(text: &str) -> String {
    const SCHEMES: [&str; 4] = ["http://", "https://", "rtmp://", "rtsp://"];
    let mut output = String::with_capacity(text.len());
    let mut remaining = text;

    while let Some(start) = SCHEMES
        .iter()
        .filter_map(|scheme| remaining.to_ascii_lowercase().find(scheme))
        .min()
    {
        output.push_str(&remaining[..start]);
        let url_and_tail = &remaining[start..];
        let end = url_and_tail
            .find(|character: char| {
                character.is_ascii_whitespace() || matches!(character, '\'' | '"' | '<' | '>')
            })
            .unwrap_or(url_and_tail.len());
        output.push_str(&redact_media_url(&url_and_tail[..end]));
        remaining = &url_and_tail[end..];
    }
    output.push_str(remaining);
    output
}

/// Handles server-side relay for remote STRM sources.
///
/// STRM media URLs are user-supplied media sources and are always fetched directly.
/// The global HTTP proxy is only for metadata/provider services such as TMDB.
/// Streams the remote content directly to the client without 302 redirects.
#[derive(Clone)]
pub struct StrmRelayHandler {
    client: Result<Client, String>,
}

impl StrmRelayHandler {
    /// Defer any HTTP client initialization error until the first relay request.
    pub fn new() -> Self {
        Self::try_new().unwrap_or_else(|error| Self {
            client: Err(error.to_string()),
        })
    }

    /// Report HTTP client initialization errors immediately.
    pub fn try_new() -> Result<Self, reqwest::Error> {
        let builder = Client::builder()
            .no_proxy()
            .connect_timeout(std::time::Duration::from_secs(10))
            // This is an inactivity timeout for each body read, not a limit on
            // the total movie duration. A dead upstream must not retain two
            // sockets and an Axum task indefinitely.
            .read_timeout(std::time::Duration::from_secs(60));
        Ok(Self {
            client: Ok(builder.build()?),
        })
    }

    /// Relay a remote URL, forwarding an optional Range header.
    /// Returns (status_code, content_type, content_length, byte_stream).
    pub async fn relay(&self, url: &str, range_header: Option<&str>) -> AppResult<RelayResponse> {
        if !matches!(remote_media_protocol(url), Some(MediaProtocol::Http)) {
            return Err(AppError::ValidationError(
                "Direct relay requires an HTTP(S) URL".into(),
            ));
        }
        let client = self.client.as_ref().map_err(|error| {
            AppError::InternalError(format!("Failed to build STRM HTTP client: {error}"))
        })?;
        let safe_url = redact_media_url(url);

        let mut attempt = 1;
        loop {
            let mut req = client.get(url);

            if let Some(range) = range_header {
                req = req.header("Range", range);
            }

            let response = req.send().await;
            let retryable = match &response {
                Ok(resp) => resp.status().is_server_error(),
                Err(_) => true,
            };
            if retryable && attempt < 3 {
                tokio::time::sleep(std::time::Duration::from_millis(120 * attempt)).await;
                attempt += 1;
                continue;
            }

            let resp = response.map_err(|err| {
                AppError::InternalError(format!(
                    "STRM direct relay request failed for '{safe_url}': {}",
                    err.without_url()
                ))
            })?;
            if !resp.status().is_success() && resp.status().as_u16() != 206 {
                return Err(AppError::InternalError(format!(
                    "STRM remote returned HTTP {}",
                    resp.status()
                )));
            }

            let status = resp.status().as_u16();
            let content_type = resp
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("application/octet-stream")
                .to_string();
            let content_length = resp
                .headers()
                .get("content-length")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.parse::<u64>().ok());
            let content_range = resp
                .headers()
                .get("content-range")
                .and_then(|v| v.to_str().ok())
                .map(String::from);

            let stream = resp.bytes_stream().inspect_err(move |err| {
                tracing::warn!("STRM remote stream failed for {safe_url}: {err}");
            });

            return Ok(RelayResponse {
                status,
                content_type,
                content_length,
                content_range,
                stream: Box::pin(stream),
            });
        }
    }
}

impl Default for StrmRelayHandler {
    fn default() -> Self {
        Self::new()
    }
}

/// Response from a direct relay operation.
pub struct RelayResponse {
    pub status: u16,
    pub content_type: String,
    pub content_length: Option<u64>,
    pub content_range: Option<String>,
    pub stream: std::pin::Pin<Box<dyn Stream<Item = Result<Bytes, reqwest::Error>> + Send>>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::TryStreamExt;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    static PROXY_ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    #[test]
    fn catalog_classification_does_not_expand_live_protocols() {
        for (path, protocol) in [
            ("file:///mnt/media/movie.mkv", MediaProtocol::Http),
            ("FTP://server/movie", MediaProtocol::Ftp),
            ("mms://server/movie", MediaProtocol::Mms),
            ("s3://bucket/movie", MediaProtocol::Http),
        ] {
            assert_eq!(MediaProtocol::for_path(path), protocol);
            assert!(MediaSource::from_resolved_strm_target(path).is_remote());
            assert!(!is_remote_media_url(path));
        }
        for (path, expected) in [
            ("http://origin/item", MediaProtocol::Http),
            ("rtsp://camera/stream", MediaProtocol::Rtsp),
            ("/mnt/movie", MediaProtocol::File),
        ] {
            assert_eq!(MediaProtocol::for_path(path), expected);
            assert_eq!(
                MediaSource::from_resolved_strm_target(path).is_remote(),
                expected.is_remote()
            );
        }
        let source =
            resolve_strm_target(Path::new("/shows/link.strm"), "\u{feff} \n movie.mkv").unwrap();
        assert_eq!(source.as_ffmpeg_input(), "/shows/movie.mkv");
    }

    #[test]
    fn parse_https_url() {
        let src = MediaSource::from_strm_content("https://example.com/video.mp4").unwrap();
        assert!(matches!(src, MediaSource::Remote { .. }));
    }

    #[test]
    fn parse_http_url() {
        let src = MediaSource::from_strm_content("http://192.168.1.1/video.mkv").unwrap();
        assert!(matches!(src, MediaSource::Remote { .. }));
    }

    #[test]
    fn parse_rtmp_rtsp_urls() {
        let rtmp = MediaSource::from_strm_content("rtmp://media.example.com/live/movie").unwrap();
        let rtsp = MediaSource::from_strm_content("rtsp://media.example.com/stream/movie").unwrap();
        assert!(matches!(rtmp, MediaSource::Remote { .. }));
        assert!(matches!(rtsp, MediaSource::Remote { .. }));
    }

    #[test]
    fn parse_unix_path() {
        let src = MediaSource::from_strm_content("/mnt/media/movie.mkv").unwrap();
        assert!(matches!(src, MediaSource::Local { .. }));
    }

    #[test]
    fn parse_with_leading_whitespace() {
        let src = MediaSource::from_strm_content("  \nhttps://cdn.example.com/v.mp4\n").unwrap();
        assert!(matches!(src, MediaSource::Remote { .. }));
    }

    #[test]
    fn empty_content_returns_error() {
        let result = MediaSource::from_strm_content("   \n  ");
        assert!(result.is_err());
    }

    #[test]
    fn invalid_content_returns_error() {
        let result = MediaSource::from_strm_content("relative/path/video.mp4");
        assert!(result.is_err());
    }

    #[test]
    fn ffmpeg_input_local() {
        let src = MediaSource::local("/media/movie.mkv");
        assert_eq!(src.as_ffmpeg_input(), "/media/movie.mkv");
    }

    #[test]
    fn ffmpeg_input_remote() {
        let src = MediaSource::Remote {
            url: "https://example.com/v.mp4".into(),
        };
        assert_eq!(src.as_ffmpeg_input(), "https://example.com/v.mp4");
    }

    // ── is_local_path tests ──────────────────────────────────────────

    #[test]
    fn local_path_unix_absolute() {
        assert!(is_local_path("/mnt/media/movie.mkv"));
        assert!(is_local_path("/home/user/video.mp4"));
    }

    #[test]
    fn local_path_windows_drive() {
        assert!(is_local_path("C:\\media\\movie.mkv"));
        assert!(is_local_path("D:/videos/film.mp4"));
    }

    #[test]
    fn local_path_unc() {
        // UNC paths
        assert!(is_local_path("\\\\server\\share\\movie.mkv"));
        assert!(is_local_path("//nas/media/film.mp4"));
    }

    #[test]
    fn local_path_rejects_urls() {
        assert!(!is_local_path("http://example.com/video.mp4"));
        assert!(!is_local_path("https://cdn.example.com/v.mkv"));
        assert!(!is_local_path("rtmp://media.example.com/live/movie"));
        assert!(!is_local_path("rtsp://media.example.com/stream/movie"));
    }

    #[test]
    fn local_path_rejects_relative() {
        assert!(!is_local_path("relative/path/video.mp4"));
        assert!(!is_local_path("movie.mkv"));
    }

    #[test]
    fn parse_windows_drive_path() {
        let src = MediaSource::from_strm_content("C:\\media\\film.mp4").unwrap();
        assert!(matches!(src, MediaSource::Local { .. }));
    }

    #[test]
    fn resolves_relative_local_target_from_the_strm_parent() {
        let target = resolve_strm_target(
            std::path::Path::new("/media/links/movie.strm"),
            "../files/movie.mkv\n",
        )
        .expect("STRM target");

        match target {
            MediaSource::Local { path } => {
                assert_eq!(path, PathBuf::from("/media/links/../files/movie.mkv"));
            }
            MediaSource::Remote { .. } => panic!("expected local source"),
        }
    }

    #[test]
    fn resolves_unknown_url_schemes_as_remote_targets() {
        let target = resolve_strm_target(
            std::path::Path::new("/media/links/movie.strm"),
            "file:///media/files/movie.mkv\n",
        )
        .expect("STRM target");

        assert!(matches!(target, MediaSource::Remote { .. }));
    }

    #[test]
    fn resolves_http_target_without_changing_the_url() {
        let target = resolve_strm_target(
            std::path::Path::new("/media/links/movie.strm"),
            "https://cdn.example.com/movie.mkv?token=abc\n",
        )
        .expect("STRM target");

        assert_eq!(
            target.as_ffmpeg_input(),
            "https://cdn.example.com/movie.mkv?token=abc"
        );
        assert!(target.is_remote());
    }

    #[test]
    fn media_url_redaction_removes_credentials_and_signed_queries() {
        assert_eq!(
            redact_media_url("https://user:secret@example.com/movie.mkv?token=abc#part"),
            "https://***@example.com/movie.mkv?***"
        );
        assert_eq!(
            redact_media_urls_in_text(
                "Opening https://cdn.example.com/movie.mkv?token=abc failed (HTTP 403)"
            ),
            "Opening https://cdn.example.com/movie.mkv?*** failed (HTTP 403)"
        );
        assert!(
            !redact_media_urls_in_text("Opening [HTTPS://[::1]/movie.mkv?token=abc] failed")
                .contains("token=abc")
        );
    }

    #[tokio::test]
    async fn strm_relay_try_new_succeeds_and_error_client_fails_gracefully() {
        let _guard = PROXY_ENV_LOCK.lock().await;
        assert!(StrmRelayHandler::try_new().is_ok());

        let handler = StrmRelayHandler {
            client: Err("simulated HTTP client build failure".to_string()),
        };
        let result = handler.relay("http://127.0.0.1/movie.mkv", None).await;
        assert!(matches!(result, Err(AppError::InternalError(_))));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn relay_ignores_environment_proxy_for_strm_media() {
        let _guard = PROXY_ENV_LOCK.lock().await;
        let saved = save_proxy_env();
        set_all_proxy_env("http://127.0.0.1:9");

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buffer = [0_u8; 1024];
            let _ = socket.read(&mut buffer).await.unwrap();
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: 4\r\n\r\npong",
                )
                .await
                .unwrap();
        });

        let relay = StrmRelayHandler::new();
        let response = relay
            .relay(&format!("http://{addr}/movie.mkv"), None)
            .await
            .unwrap();
        let body = response
            .stream
            .try_fold(Vec::new(), |mut body, chunk| async move {
                body.extend_from_slice(&chunk);
                Ok::<_, reqwest::Error>(body)
            })
            .await
            .unwrap();

        server.await.unwrap();
        restore_proxy_env(saved);

        assert_eq!(response.status, 200);
        assert_eq!(body, b"pong");
    }

    fn save_proxy_env() -> Vec<(&'static str, Option<String>)> {
        crate::process::MEDIA_PROXY_ENV_VARS
            .into_iter()
            .map(|name| (name, std::env::var(name).ok()))
            .collect()
    }

    fn set_all_proxy_env(value: &str) {
        for name in crate::process::MEDIA_PROXY_ENV_VARS {
            // SAFETY: This test holds PROXY_ENV_LOCK and restores the process
            // environment before releasing it. Run this specific test with one
            // test thread when debugging proxy inheritance.
            unsafe {
                std::env::set_var(name, value);
            }
        }
    }

    fn restore_proxy_env(saved: Vec<(&'static str, Option<String>)>) {
        for (name, value) in saved {
            // SAFETY: This test holds PROXY_ENV_LOCK while restoring the proxy
            // environment variables it changed.
            unsafe {
                match value {
                    Some(value) => std::env::set_var(name, value),
                    None => std::env::remove_var(name),
                }
            }
        }
    }
}
