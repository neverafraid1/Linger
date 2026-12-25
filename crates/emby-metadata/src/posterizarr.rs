use std::time::Duration;

use emby_core::{
    concurrency::until_cancelled,
    error::{AppError, AppResult},
    posterizarr::PosterizarrRuntimeConfig,
};
use reqwest::{Client, Response, StatusCode};
use tokio::sync::watch;

use crate::provider::{
    MediaType, MetadataProvider, MetadataResult, MetadataSearchQuery, MetadataSearchResult,
    RemoteImageResult,
};

const LIMIT: usize = 25 * 1024 * 1024;

#[derive(Clone)]
pub struct PosterizarrImageFetcher {
    config: PosterizarrRuntimeConfig,
    client: Client,
    pub(crate) cancel_rx: Option<watch::Receiver<bool>>,
}

#[derive(Debug)]
pub enum PosterizarrFetchResult {
    Hit {
        bytes: Vec<u8>,
        content_type: &'static str,
    },
    Miss,
    Error(String),
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct AssetIds {
    pub tmdb: Option<u64>,
    pub tvdb: Option<u64>,
    pub season: Option<i32>,
    pub episode: Option<i32>,
}

pub fn http_client(timeout_ms: u64, key: &str) -> Result<Client, &'static str> {
    let mut headers = reqwest::header::HeaderMap::new();
    if !key.is_empty() {
        let mut value =
            reqwest::header::HeaderValue::from_str(key).map_err(|_| "Invalid API key")?;
        value.set_sensitive(true);
        headers.insert("x-api-key", value);
    }
    Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_millis(timeout_ms.clamp(1000, 30000)))
        .default_headers(headers)
        .build()
        .map_err(|_| "Cannot initialize HTTP client")
}

fn signature(data: &[u8]) -> Option<&'static str> {
    if data.starts_with(b"\xff\xd8\xff") {
        Some("image/jpeg")
    } else if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if data.starts_with(b"RIFF") && data.get(8..12) == Some(b"WEBP") {
        Some("image/webp")
    } else if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        Some("image/gif")
    } else {
        None
    }
}

fn is_non_image_content_type(content_type: Option<&str>) -> bool {
    let Some(raw) = content_type else {
        return false;
    };
    let mime = raw
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    mime.starts_with("text/")
        || matches!(
            mime.as_str(),
            "application/json"
                | "application/problem+json"
                | "application/xml"
                | "application/xhtml+xml"
                | "application/javascript"
        )
}

pub async fn read_asset(mut response: Response) -> Result<(Vec<u8>, &'static str), &'static str> {
    if response.status() != StatusCode::OK {
        return Err("Asset request failed");
    }
    if response.content_length().is_some_and(|n| n > LIMIT as u64) {
        return Err("Asset too large");
    }
    let non_image_content_type = is_non_image_content_type(
        response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
    );
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| "Asset read failed")? {
        if chunk.len() > LIMIT - bytes.len() {
            return Err("Asset too large");
        }
        bytes.extend_from_slice(&chunk);
    }
    let mime = match signature(&bytes) {
        Some(mime) => mime,
        None if non_image_content_type => return Err("Asset response is not an image"),
        None => return Err("Invalid raster image"),
    };
    Ok((bytes, mime))
}

fn asset(media: MediaType, kind: &str) -> Option<(&'static str, &'static str)> {
    match (media, kind) {
        (MediaType::Movie, "Primary") => Some(("movie", "poster")),
        (MediaType::Movie, "Backdrop") => Some(("movie", "background")),
        (MediaType::Series, "Primary") => Some(("show", "poster")),
        (MediaType::Series, "Backdrop") => Some(("show", "background")),
        (MediaType::Season, "Primary") => Some(("show", "season")),
        (MediaType::Episode, "Primary") => Some(("show", "titlecard")),
        _ => None,
    }
}

impl PosterizarrImageFetcher {
    pub fn new(config: PosterizarrRuntimeConfig) -> Result<Self, &'static str> {
        let client = http_client(config.timeout_ms, &config.api_key)?;
        Ok(Self {
            config,
            client,
            cancel_rx: None,
        })
    }

    pub async fn fetch_existing_asset(
        &self,
        media: MediaType,
        kind: &str,
        ids: &AssetIds,
        library: Option<&str>,
    ) -> PosterizarrFetchResult {
        use PosterizarrFetchResult::{Error, Hit, Miss};
        let Some((media_name, asset_type)) = asset(media, kind) else {
            return Error("Unsupported image type".into());
        };
        if (matches!(media, MediaType::Season | MediaType::Episode) && ids.season.is_none())
            || (media == MediaType::Episode && ids.episode.is_none())
        {
            return Error("Missing episode coordinates".into());
        }
        let (provider, id) = match (ids.tmdb, ids.tvdb) {
            (Some(id), _) => ("tmdb", id),
            (_, Some(id)) => ("tvdb", id),
            _ => return Miss,
        };
        let url = format!(
            "{}/api/provider/v1/asset/{media_name}/{id}",
            self.config.server_url
        );
        let request = |scope: Option<&str>| {
            self.client
                .get(&url)
                .query(&[
                    ("asset_type", asset_type),
                    ("provider", provider),
                    ("create", "false"),
                ])
                .query(&[("tmdb_id", ids.tmdb), ("tvdb_id", ids.tvdb)])
                .query(&[
                    ("season_number", ids.season),
                    ("episode_number", ids.episode),
                ])
                .query(&[("library", scope)])
                .send()
        };
        let work = async {
            let mut response = request(None).await.map_err(|_| "Asset request failed")?;
            if response.status() == StatusCode::CONFLICT && library.is_some() {
                response = request(library)
                    .await
                    .map_err(|_| "Scoped asset request failed")?;
            }
            if matches!(
                response.status(),
                StatusCode::NOT_FOUND | StatusCode::NO_CONTENT
            ) {
                return Ok(Miss);
            }
            let (bytes, content_type) = read_asset(response).await?;
            Ok::<_, &'static str>(Hit {
                bytes,
                content_type,
            })
        };
        until_cancelled(self.cancel_rx.as_ref(), work)
            .await
            .unwrap_or(Err("Cancelled"))
            .unwrap_or_else(|e| Error(e.into()))
    }
}

// Image-only provider. Artwork needs both parent IDs and coordinates, so it
// uses the dedicated hook instead of exposing an authenticated image URL.
#[async_trait::async_trait]
impl MetadataProvider for PosterizarrImageFetcher {
    fn name(&self) -> &str {
        "Posterizarr"
    }
    fn priority(&self) -> u32 {
        4
    }
    fn supports(&self, _: MediaType) -> bool {
        false
    }
    fn posterizarr(&self) -> Option<&PosterizarrImageFetcher> {
        Some(self)
    }
    async fn search(&self, _: &MetadataSearchQuery) -> AppResult<Vec<MetadataSearchResult>> {
        Ok(Vec::new())
    }
    async fn get_metadata(
        &self,
        _: &str,
        _: MediaType,
        _: Option<&str>,
    ) -> AppResult<MetadataResult> {
        Err(AppError::NotFound("Image-only provider".into()))
    }
    async fn get_images(&self, _: &str, _: MediaType) -> AppResult<Vec<RemoteImageResult>> {
        Ok(Vec::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    async fn run(statuses: &[u16]) -> anyhow::Result<PosterizarrFetchResult> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let fetcher = PosterizarrImageFetcher::new(PosterizarrRuntimeConfig {
            enabled: true,
            server_url: format!("http://{}", listener.local_addr()?),
            api_key: "test-key".into(),
            timeout_ms: 2000,
            auto_dispatch: false,
            dispatch_episodes: false,
        })
        .map_err(anyhow::Error::msg)?;
        let server = async {
            for (i, status) in statuses.iter().enumerate() {
                let (mut stream, _) = listener.accept().await?;
                let mut reader = BufReader::new(&mut stream);
                let mut headers = String::new();
                while !headers.ends_with("\r\n\r\n") {
                    assert_ne!(reader.read_line(&mut headers).await?, 0);
                }
                let url = headers.lines().next().unwrap_or_default();
                assert!(url.starts_with("GET /api/provider/v1/asset/show/12?"));
                assert!(url.contains("asset_type=titlecard") && url.contains("create=false"));
                assert!(url.contains("season_number=0") && url.contains("episode_number=4"));
                assert!(!url.contains("test-key"));
                assert!(headers.to_lowercase().contains("x-api-key: test-key"));
                assert_eq!(url.contains("library=TV+%26+HD"), i == 1);
                stream.write_all(format!("HTTP/1.1 {status} Reply\r\nContent-Length: 6\r\nConnection: close\r\n\r\nGIF89a").as_bytes()).await?;
            }
            Ok::<_, std::io::Error>(())
        };
        let ids = AssetIds {
            tmdb: Some(12),
            tvdb: Some(20),
            season: Some(0),
            episode: Some(4),
        };
        let fetch =
            fetcher.fetch_existing_asset(MediaType::Episode, "Primary", &ids, Some("TV & HD"));
        let (served, result) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(server, fetch)
        })
        .await?;
        served?;
        Ok(result)
    }

    #[tokio::test]
    async fn hits_misses_and_scoped_retry() -> anyhow::Result<()> {
        use PosterizarrFetchResult::*;
        assert!(matches!(
            run(&[200]).await?,
            Hit {
                content_type: "image/gif",
                ..
            }
        ));
        assert!(matches!(run(&[404]).await?, Miss));
        assert!(matches!(run(&[409, 200]).await?, Hit { .. }));
        assert!(matches!(run(&[409, 409]).await?, Error(_)));
        Ok(())
    }

    #[tokio::test]
    async fn cancellation_wins_before_send() -> anyhow::Result<()> {
        let mut client =
            PosterizarrImageFetcher::new(Default::default()).map_err(anyhow::Error::msg)?;
        let (_tx, rx) = watch::channel(true);
        client.cancel_rx = Some(rx);
        let ids = AssetIds {
            tmdb: Some(12),
            ..Default::default()
        };
        let result = client
            .fetch_existing_asset(MediaType::Movie, "Primary", &ids, None)
            .await;
        assert!(matches!(result, PosterizarrFetchResult::Error(e) if e=="Cancelled"));
        Ok(())
    }

    #[test]
    fn raster_signatures_and_kinds() {
        assert_eq!(signature(b"RIFF1234WEBP"), Some("image/webp"));
        assert_eq!(signature(b"\x89PNG\r\n\x1a\n"), Some("image/png"));
        assert_eq!(signature(b"\xff\xd8\xff"), Some("image/jpeg"));
        assert_eq!(signature(b"<html>"), None);
        assert_eq!(asset(MediaType::Season, "Backdrop"), None);
        assert_eq!(
            asset(MediaType::Series, "Backdrop"),
            Some(("show", "background"))
        );
        assert!(is_non_image_content_type(Some("text/html; charset=utf-8")));
        assert!(is_non_image_content_type(Some("application/json")));
        assert!(!is_non_image_content_type(Some("image/jpeg")));
        assert!(!is_non_image_content_type(Some("application/octet-stream")));
        assert!(!is_non_image_content_type(None));
    }

    #[tokio::test]
    async fn read_asset_rejects_html_spa_fallback_with_clear_error() -> anyhow::Result<()> {
        let cases: &[(&str, &[u8], Result<&'static str, &'static str>)] = &[
            (
                "text/html; charset=utf-8",
                b"<!doctype html><html><body>SPA</body></html>",
                Err("Asset response is not an image"),
            ),
            (
                "application/octet-stream",
                b"not-a-raster-image",
                Err("Invalid raster image"),
            ),
            ("text/plain", b"GIF89a", Ok("image/gif")),
        ];
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/asset", listener.local_addr()?);
        let client = http_client(2000, "").map_err(anyhow::Error::msg)?;

        for &(content_type, body, expected) in cases {
            let server = async {
                let (mut stream, _) = listener.accept().await?;
                let mut reader = BufReader::new(&mut stream);
                let mut headers = String::new();
                while !headers.ends_with("\r\n\r\n") {
                    assert_ne!(reader.read_line(&mut headers).await?, 0);
                }
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                stream.write_all(head.as_bytes()).await?;
                stream.write_all(body).await?;
                Ok::<_, std::io::Error>(())
            };
            let fetch = async {
                let response = client.get(&url).send().await?;
                Ok::<_, reqwest::Error>(read_asset(response).await)
            };
            let (served, outcome) = tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(server, fetch)
            })
            .await?;
            served?;
            assert_eq!(outcome?.map(|(_, mime)| mime), expected);
        }
        Ok(())
    }
}
