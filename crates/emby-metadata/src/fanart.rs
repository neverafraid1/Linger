//! fanart.tv image provider.
//!
//! fanart.tv is image-only in our scraper: movies are addressed by TMDB id,
//! TV content by TVDB series id.

use std::sync::Arc;

use async_trait::async_trait;
use emby_core::error::AppResult;
use reqwest::Client;
use serde_json::Value;
use tokio::sync::Semaphore;
use tracing::debug;

use crate::provider::{
    MediaType, MetadataProvider, MetadataResult, MetadataSearchQuery, MetadataSearchResult,
    RemoteImageResult, acquire_provider_permit, decode_json, metadata_http_client, send_request,
    validate_numeric_external_id,
};

const FANART_BASE: &str = "https://webservice.fanart.tv/v3";

// The stable rating sort preserves this order for ties.
const MOVIE_ARTWORK: &[(&str, &str)] = &[
    ("movieposter", "Primary"),
    ("moviebackground", "Backdrop"),
    ("hdmovielogo", "Logo"),
    ("movielogo", "Logo"),
    ("moviethumb", "Thumb"),
    ("moviebanner", "Banner"),
    ("moviedisc", "Disc"),
    ("hdmovieclearart", "Art"),
    ("movieart", "Art"),
];
const SERIES_POSTER: &[(&str, &str)] = &[("tvposter", "Primary")];
const SHARED_TV_ARTWORK: &[(&str, &str)] = &[
    ("showbackground", "Backdrop"),
    ("hdtvlogo", "Logo"),
    ("clearlogo", "Logo"),
];
const SERIES_EXTRAS: &[(&str, &str)] = &[
    ("tvthumb", "Thumb"),
    ("tvbanner", "Banner"),
    ("hdclearart", "Art"),
    ("clearart", "Art"),
];
const SEASON_POSTER: &[(&str, &str)] = &[("seasonposter", "Primary")];
const SEASON_EXTRAS: &[(&str, &str)] = &[("seasonthumb", "Thumb"), ("seasonbanner", "Banner")];

pub struct FanartProvider {
    client: Client,
    api_key: String,
    rate_limiter: Arc<Semaphore>,
}

impl FanartProvider {
    pub fn with_proxy(api_key: String, max_concurrent: usize, proxy_url: Option<&str>) -> Self {
        Self {
            client: metadata_http_client(proxy_url, "fanart.tv"),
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
        let _permit = acquire_provider_permit("FanArt", &self.rate_limiter).await?;

        let url = format!("{FANART_BASE}{path}");
        debug!("fanart.tv GET {url}");
        let request = self
            .client
            .get(&url)
            .query(&[("api_key", self.api_key.as_str())]);
        let resp = send_request("FanArt", request).await?;
        decode_json("FanArt", resp).await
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
        Ok(MetadataResult::default())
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
        Ok(parse_images(&value, media_type, season_number, self.name()))
    }
}

fn parse_images(
    value: &Value,
    media_type: MediaType,
    season_number: Option<i32>,
    provider_name: &str,
) -> Vec<RemoteImageResult> {
    let mut images = Vec::new();
    let append_group = |out: &mut Vec<_>, group: &[(&str, &str)], season| {
        for &(key, image_type) in group {
            append_images(value, out, key, image_type, provider_name, season);
        }
    };

    match media_type {
        MediaType::Movie => append_group(&mut images, MOVIE_ARTWORK, None),
        MediaType::Series => {
            append_group(&mut images, SERIES_POSTER, None);
            append_group(&mut images, SHARED_TV_ARTWORK, None);
            append_group(&mut images, SERIES_EXTRAS, None);
        }
        MediaType::Season => {
            append_group(&mut images, SEASON_POSTER, season_number);
            if !images.iter().any(|image| image.image_type == "Primary") {
                append_group(&mut images, SERIES_POSTER, None);
            }
            append_group(&mut images, SHARED_TV_ARTWORK, None);
            append_group(&mut images, SEASON_EXTRAS, season_number);
        }
        // fanart.tv has no episode stills. Never use a poster as an episode Primary.
        MediaType::Episode => append_group(&mut images, SHARED_TV_ARTWORK, None),
        MediaType::Person => {}
    }

    images.sort_by(|a, b| {
        b.rating
            .partial_cmp(&a.rating)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    images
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

    use super::{FanartProvider, MediaType, parse_images};

    #[test]
    fn can_replace_the_instance_rate_limiter() {
        let limiter = Arc::new(Semaphore::new(2));
        let provider = FanartProvider::with_proxy("key".into(), 1, None)
            .with_shared_rate_limiter(limiter.clone());

        assert!(Arc::ptr_eq(&provider.rate_limiter, &limiter));
    }

    #[test]
    fn season_artwork_does_not_leak_between_seasons() {
        let value = serde_json::json!({
            "seasonposter": [
                {"url": "s1", "season": "1"},
                {"url": "s2", "season": "2"}
            ],
            "tvposter": [{"url": "series"}],
            "showbackground": [{"url": "background"}],
            "hdtvlogo": [{"url": "hd", "likes": 3}],
            "clearlogo": [{"url": "logo", "likes": "3"}],
            "seasonthumb": [{"url": "thumb", "season": 1}],
            "seasonbanner": [{"url": "banner", "season": 2}]
        });
        let urls = |kind, season| {
            parse_images(&value, kind, Some(season), "FanArt")
                .into_iter()
                .map(|image| image.url)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            urls(MediaType::Season, 2),
            vec!["hd", "logo", "s2", "background", "banner"]
        );
        assert_eq!(
            urls(MediaType::Season, 3),
            vec!["hd", "logo", "series", "background"]
        );
        assert_eq!(
            urls(MediaType::Episode, 2),
            vec!["hd", "logo", "background"]
        );
    }
}
