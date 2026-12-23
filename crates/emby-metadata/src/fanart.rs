//! fanart.tv image provider.
//!
//! fanart.tv is image-only in our scraper: movies are addressed by TMDB id,
//! TV content by TVDB series id.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use emby_core::error::{AppError, AppResult};
use reqwest::Client;
use serde_json::Value;
use tokio::sync::Semaphore;
use tracing::debug;

use crate::provider::{
    MediaType, MetadataProvider, MetadataResult, MetadataSearchQuery, MetadataSearchResult,
    RemoteImageResult, shared_http_client, validate_numeric_external_id,
};

const FANART_BASE: &str = "https://webservice.fanart.tv/v3";

pub struct FanartProvider {
    client: Client,
    api_key: String,
    rate_limiter: Arc<Semaphore>,
}

impl FanartProvider {
    pub fn new(api_key: String, max_concurrent: usize) -> Self {
        Self::with_proxy(api_key, max_concurrent, None)
    }

    pub fn with_proxy(api_key: String, max_concurrent: usize, proxy_url: Option<&str>) -> Self {
        let client =
            shared_http_client(proxy_url, Duration::from_secs(30)).unwrap_or_else(|error| {
                tracing::warn!(%error, "Invalid metadata proxy; fanart.tv will connect directly");
                shared_http_client(None, Duration::from_secs(30)).unwrap_or_else(|_| Client::new())
            });

        Self {
            client,
            api_key,
            rate_limiter: Arc::new(Semaphore::new(max_concurrent.max(1))),
        }
    }

    /// Reuse an application-wide provider gate when callers may construct
    /// short-lived clients for different request paths.
    pub fn with_shared_rate_limiter(mut self, rate_limiter: Arc<Semaphore>) -> Self {
        self.rate_limiter = rate_limiter;
        self
    }

    async fn get_json(&self, path: &str) -> AppResult<Value> {
        let _permit = self
            .rate_limiter
            .acquire()
            .await
            .map_err(|_| AppError::InternalError("fanart.tv rate limiter closed".into()))?;

        let url = format!("{FANART_BASE}{path}");
        debug!("fanart.tv GET {url}");
        let resp = self
            .client
            .get(&url)
            .query(&[("api_key", self.api_key.as_str())])
            .send()
            .await
            .map_err(|e| AppError::InternalError(format!("fanart.tv request failed: {e}")))?;

        if !resp.status().is_success() {
            return Err(AppError::InternalError(format!(
                "fanart.tv returned HTTP {}",
                resp.status()
            )));
        }

        resp.json::<Value>()
            .await
            .map_err(|e| AppError::InternalError(format!("fanart.tv JSON parse error: {e}")))
    }
}

#[async_trait]
impl MetadataProvider for FanartProvider {
    fn name(&self) -> &str {
        "FanArt"
    }

    fn priority(&self) -> u32 {
        4
    }

    fn supports(&self, media_type: MediaType) -> bool {
        matches!(
            media_type,
            MediaType::Movie | MediaType::Series | MediaType::Season | MediaType::Episode
        )
    }

    async fn search(&self, _query: &MetadataSearchQuery) -> AppResult<Vec<MetadataSearchResult>> {
        Ok(vec![])
    }

    async fn get_metadata(
        &self,
        _external_id: &str,
        _media_type: MediaType,
        _language: Option<&str>,
    ) -> AppResult<MetadataResult> {
        Ok(MetadataResult {
            provider_name: self.name().into(),
            priority: self.priority(),
            ..Default::default()
        })
    }

    async fn get_images(
        &self,
        external_id: &str,
        media_type: MediaType,
    ) -> AppResult<Vec<RemoteImageResult>> {
        let hierarchy = external_id.split(':').collect::<Vec<_>>();
        let series_id = hierarchy.first().copied().unwrap_or(external_id);
        let season_number = hierarchy.get(1).and_then(|value| value.parse::<i32>().ok());
        let path = match media_type {
            MediaType::Movie => {
                let movie_id = validate_numeric_external_id(external_id, "FanArt movie")?;
                format!("/movies/{movie_id}")
            }
            MediaType::Series | MediaType::Season | MediaType::Episode => {
                let series_id = validate_numeric_external_id(series_id, "FanArt TV")?;
                format!("/tv/{series_id}")
            }
            MediaType::Person => return Ok(vec![]),
        };

        let value = self.get_json(&path).await?;
        let mut images = Vec::new();

        match media_type {
            MediaType::Movie => {
                append_images(
                    &value,
                    &mut images,
                    "movieposter",
                    "Primary",
                    self.name(),
                    None,
                );
                append_images(
                    &value,
                    &mut images,
                    "moviebackground",
                    "Backdrop",
                    self.name(),
                    None,
                );
                append_images(
                    &value,
                    &mut images,
                    "hdmovielogo",
                    "Logo",
                    self.name(),
                    None,
                );
                append_images(&value, &mut images, "movielogo", "Logo", self.name(), None);
                append_images(
                    &value,
                    &mut images,
                    "moviethumb",
                    "Thumb",
                    self.name(),
                    None,
                );
                append_images(
                    &value,
                    &mut images,
                    "moviebanner",
                    "Banner",
                    self.name(),
                    None,
                );
                append_images(&value, &mut images, "moviedisc", "Disc", self.name(), None);
                append_images(
                    &value,
                    &mut images,
                    "hdmovieclearart",
                    "Art",
                    self.name(),
                    None,
                );
                append_images(&value, &mut images, "movieart", "Art", self.name(), None);
            }
            MediaType::Series => {
                append_images(
                    &value,
                    &mut images,
                    "tvposter",
                    "Primary",
                    self.name(),
                    None,
                );
                append_images(
                    &value,
                    &mut images,
                    "showbackground",
                    "Backdrop",
                    self.name(),
                    None,
                );
                append_images(&value, &mut images, "hdtvlogo", "Logo", self.name(), None);
                append_images(&value, &mut images, "clearlogo", "Logo", self.name(), None);
                append_images(&value, &mut images, "tvthumb", "Thumb", self.name(), None);
                append_images(&value, &mut images, "tvbanner", "Banner", self.name(), None);
                append_images(&value, &mut images, "hdclearart", "Art", self.name(), None);
                append_images(&value, &mut images, "clearart", "Art", self.name(), None);
            }
            MediaType::Season => {
                append_images(
                    &value,
                    &mut images,
                    "seasonposter",
                    "Primary",
                    self.name(),
                    season_number,
                );
                if !images.iter().any(|image| image.image_type == "Primary") {
                    append_images(
                        &value,
                        &mut images,
                        "tvposter",
                        "Primary",
                        self.name(),
                        None,
                    );
                }
                append_images(
                    &value,
                    &mut images,
                    "showbackground",
                    "Backdrop",
                    self.name(),
                    None,
                );
                append_images(&value, &mut images, "hdtvlogo", "Logo", self.name(), None);
                append_images(&value, &mut images, "clearlogo", "Logo", self.name(), None);
                append_images(
                    &value,
                    &mut images,
                    "seasonthumb",
                    "Thumb",
                    self.name(),
                    season_number,
                );
                append_images(
                    &value,
                    &mut images,
                    "seasonbanner",
                    "Banner",
                    self.name(),
                    season_number,
                );
            }
            MediaType::Episode => {
                // fanart.tv has no episode stills. A series/season poster is
                // not an episode Primary image, but shared artwork remains a
                // useful fallback for background and logo fields.
                append_images(
                    &value,
                    &mut images,
                    "showbackground",
                    "Backdrop",
                    self.name(),
                    None,
                );
                append_images(&value, &mut images, "hdtvlogo", "Logo", self.name(), None);
                append_images(&value, &mut images, "clearlogo", "Logo", self.name(), None);
            }
            MediaType::Person => {}
        }

        images.sort_by(|a, b| {
            b.rating
                .partial_cmp(&a.rating)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        Ok(images)
    }
}

fn append_images(
    value: &Value,
    out: &mut Vec<RemoteImageResult>,
    source_key: &str,
    image_type: &str,
    provider_name: &str,
    season_number: Option<i32>,
) {
    let Some(items) = value.get(source_key).and_then(Value::as_array) else {
        return;
    };

    for item in items {
        if let Some(season_number) = season_number {
            let item_season = item.get("season").and_then(|value| match value {
                Value::Number(number) => {
                    number.as_i64().and_then(|value| i32::try_from(value).ok())
                }
                Value::String(value) => value.parse::<i32>().ok(),
                _ => None,
            });
            if item_season != Some(season_number) {
                continue;
            }
        }
        let Some(url) = item.get("url").and_then(Value::as_str) else {
            continue;
        };
        out.push(RemoteImageResult {
            url: url.to_string(),
            thumbnail_url: None,
            image_type: image_type.into(),
            width: None,
            height: None,
            language: item
                .get("lang")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            provider_name: provider_name.into(),
            rating: parse_likes(item.get("likes")),
            vote_count: parse_likes(item.get("likes")).map(|v| v as u32),
        });
    }
}

fn parse_likes(value: Option<&Value>) -> Option<f64> {
    match value? {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.parse::<f64>().ok(),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use tokio::sync::Semaphore;

    use super::{FanartProvider, append_images};

    #[test]
    fn can_replace_the_instance_rate_limiter() {
        let limiter = Arc::new(Semaphore::new(2));
        let provider =
            FanartProvider::new("key".into(), 1).with_shared_rate_limiter(limiter.clone());

        assert!(Arc::ptr_eq(&provider.rate_limiter, &limiter));
    }

    #[test]
    fn season_artwork_does_not_leak_between_seasons() {
        let value = serde_json::json!({
            "seasonposter": [
                {"url": "https://example.test/s1.jpg", "season": "1"},
                {"url": "https://example.test/s2.jpg", "season": "2"}
            ]
        });
        let mut images = Vec::new();

        append_images(
            &value,
            &mut images,
            "seasonposter",
            "Primary",
            "FanArt",
            Some(2),
        );

        assert_eq!(images.len(), 1);
        assert_eq!(images[0].url, "https://example.test/s2.jpg");
    }
}
