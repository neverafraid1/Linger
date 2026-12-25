use std::sync::Arc;
use std::time::{Duration, Instant};

use emby_core::{error::AppResult, state::AppState};
use emby_db::{
    models::{LibraryRow, MediaItemRow},
    repo::{
        items, libraries,
        posterizarr::{AssetLookup, find_assets},
    },
};
use emby_dto::admin::PosterizarrWsStatus as Status;
use emby_metadata::{
    posterizarr::{
        AssetIds, PosterizarrFetchResult, PosterizarrImageFetcher, http_client, read_asset,
    },
    provider::MediaType,
    scraper::ScrapeOptions,
};
use emby_scanner::provider_ids::{extract_provider_ids_from_text, strip_provider_id_tags};
use futures_util::{SinkExt, StreamExt};
use tokio::sync::watch;
use tokio_tungstenite::{
    connect_async_with_config,
    tungstenite::{Message, client::IntoClientRequest, protocol::WebSocketConfig},
};

use super::{PosterizarrConfig, PosterizarrService};

struct Event {
    event: String,
    asset_type: String,
    library_name: Option<String>,
    media_type: Option<String>,
    folder_name: String,
    relative_path: String,
    season_number: Option<i32>,
    episode_number: Option<i32>,
}

fn json_str<'a>(
    obj: &'a serde_json::Map<String, serde_json::Value>,
    keys: &[&str],
) -> Option<&'a str> {
    keys.iter()
        .find_map(|key| obj.get(*key).and_then(serde_json::Value::as_str))
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn json_i32(obj: &serde_json::Map<String, serde_json::Value>, keys: &[&str]) -> Option<i32> {
    keys.iter().find_map(|key| match obj.get(*key)? {
        serde_json::Value::Number(num) => num.as_i64().and_then(|v| i32::try_from(v).ok()),
        serde_json::Value::String(text) => text.trim().parse::<i32>().ok(),
        _ => None,
    })
}

/// Posterizarr broadcasts both snake_case and camelCase keys in the same JSON
/// object (e.g. `library_name` alongside `libraryName`), which serde `alias`
/// rejects as duplicate fields, and may serialize season/episode numbers as
/// strings. Parse from a JSON object so dual-key payloads always succeed.
fn parse_event(data: &[u8]) -> Option<Event> {
    let value: serde_json::Value = serde_json::from_slice(data).ok()?;
    let obj = value.as_object()?;
    let event = json_str(obj, &["event", "type", "event_type", "eventType"])?.to_owned();
    let asset_type = json_str(obj, &["asset_type", "assetType"])?.to_owned();
    let folder_name = json_str(obj, &["folder_name", "folderName"])?.to_owned();
    let relative_path = json_str(obj, &["relative_path", "relativePath"])?.to_owned();
    Some(Event {
        event,
        asset_type,
        library_name: json_str(obj, &["library_name", "libraryName"]).map(str::to_owned),
        media_type: json_str(obj, &["media_type", "mediaType"]).map(str::to_owned),
        folder_name,
        relative_path,
        season_number: json_i32(obj, &["season_number", "seasonNumber", "season"]),
        episode_number: json_i32(obj, &["episode_number", "episodeNumber", "episode"]),
    })
}

fn encoded_path(raw: &str) -> Option<String> {
    if raw.trim().is_empty()
        || raw.len() > 1024
        || raw.contains('\\')
        || raw.contains("..")
        || raw.chars().any(char::is_control)
        || raw
            .split('/')
            .any(|segment| segment.is_empty() || segment == ".")
    {
        return None;
    }
    Some(
        raw.split('/')
            .map(urlencoding::encode)
            .collect::<Vec<_>>()
            .join("/"),
    )
}

impl Event {
    fn target(&self, collection: &str) -> Option<(&'static str, &'static str)> {
        let asset = self.asset_type.to_ascii_lowercase();
        let media = self
            .media_type
            .as_deref()
            .unwrap_or_default()
            .to_ascii_lowercase();
        let hint: &str = match asset.as_str() {
            "movie" | "show" | "series" => asset.as_str(),
            _ => media.as_str(),
        };
        let tv = match collection.to_ascii_lowercase().as_str() {
            "movies" => false,
            "tvshows" => true,
            _ => match hint {
                "movie" => false,
                "series" | "show" | "tv" | "season" | "episode" => true,
                _ => return None,
            },
        };
        if (tv && hint == "movie") || (!tv && matches!(hint, "show" | "tv" | "series")) {
            return None;
        }
        let root = if tv { "Series" } else { "Movie" };
        match asset.as_str() {
            "poster" | "movie" | "show" | "series" => Some((root, "Primary")),
            "season" if tv && self.season_number.is_some() => Some(("Season", "Primary")),
            "episode" | "titlecard" | "title_card"
                if tv && self.season_number.is_some() && self.episode_number.is_some() =>
            {
                Some(("Episode", "Primary"))
            }
            name if name == "backdrop" || name.contains("background") => Some((root, "Backdrop")),
            _ => None,
        }
    }

    fn scoped(&self, lib: &LibraryRow) -> Option<(&'static str, &'static str)> {
        if lib.is_virtual() {
            return None;
        }
        if self
            .library_name
            .as_ref()
            .is_some_and(|name| !name.eq_ignore_ascii_case(&lib.name))
        {
            return None;
        }
        let (item, kind) = self.target(&lib.r#type)?;
        let opts = ScrapeOptions::from_library_options(&lib.options, item);
        (opts
            .image_fetcher_order
            .iter()
            .any(|source| source.eq_ignore_ascii_case("Posterizarr"))
            && opts.image_limit(kind) > 0)
            .then_some((item, kind))
    }
}

#[derive(Debug, PartialEq, Eq, Clone)]
struct Target {
    item_id: i64,
    entity_id: i64,
    media_type: MediaType,
    kind: &'static str,
    library_name: String,
}

fn folder_basename(folder_name: &str) -> &str {
    folder_name
        .trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or_default()
        .trim()
}

fn parse_positive_u64(raw: &str) -> Option<u64> {
    raw.trim().parse::<u64>().ok().filter(|n| *n > 0)
}

fn json_provider_u64(ids: &serde_json::Value, key: &str) -> Option<u64> {
    let obj = ids.as_object()?;
    obj.iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .and_then(|(_, value)| {
            value
                .as_u64()
                .filter(|n| *n > 0)
                .or_else(|| value.as_str().and_then(parse_positive_u64))
        })
}

fn media_type_for_item(item_type: &str) -> Option<MediaType> {
    match item_type {
        "Movie" => Some(MediaType::Movie),
        "Series" => Some(MediaType::Series),
        "Season" => Some(MediaType::Season),
        "Episode" => Some(MediaType::Episode),
        _ => None,
    }
}

async fn resolve(state: &AppState, event: &Event) -> AppResult<Option<Target>> {
    let folder = folder_basename(&event.folder_name);
    let title = strip_provider_id_tags(folder);
    let ids = extract_provider_ids_from_text(folder);
    let tmdb = ids.get("Tmdb").map(String::as_str);
    let tvdb = ids.get("Tvdb").map(String::as_str);
    let use_tags = tmdb.is_some() || tvdb.is_some();
    let libs: Vec<LibraryRow> = libraries::get_all(&state.db)
        .await?
        .into_iter()
        .filter(|lib| !lib.is_virtual())
        .collect();
    for tagged in [true, false] {
        if (tagged && !use_tags) || (!tagged && (event.library_name.is_none() || title.is_empty()))
        {
            continue;
        }
        let mut found = None;
        for lib in &libs {
            let Some((item_type, kind)) = event.scoped(lib) else {
                continue;
            };
            let Some(media_type) = media_type_for_item(item_type) else {
                continue;
            };
            let lookup = AssetLookup {
                library_id: lib.id,
                item_type,
                folder,
                title: &title,
                tmdb,
                tvdb,
                tagged,
                season: event.season_number,
                episode: event.episode_number,
            };
            for (item_id, entity_id) in find_assets(&state.db, &lookup).await? {
                if found.is_some() {
                    return Ok(None);
                }
                found = Some(Target {
                    item_id,
                    entity_id,
                    media_type,
                    kind,
                    library_name: lib.name.clone(),
                });
            }
        }
        if found.is_some() {
            return Ok(found);
        }
    }
    Ok(None)
}

async fn resolve_asset_ids(state: &AppState, event: &Event, target: &Target) -> AssetIds {
    let folder = folder_basename(&event.folder_name);
    let extracted = extract_provider_ids_from_text(folder);
    let mut tmdb = extracted
        .get("Tmdb")
        .map(String::as_str)
        .and_then(parse_positive_u64);
    let mut tvdb = extracted
        .get("Tvdb")
        .map(String::as_str)
        .and_then(parse_positive_u64);
    let (season, episode) = match target.media_type {
        MediaType::Season => (event.season_number, None),
        MediaType::Episode => (event.season_number, event.episode_number),
        _ => (None, None),
    };

    if tmdb.is_none() || tvdb.is_none() {
        // For Season/Episode assets, Posterizarr indexes by the parent Series
        // TMDB/TVDB ID alongside the event's season/episode numbers.
        let provider_source_id = match target.media_type {
            MediaType::Season | MediaType::Episode => items::get_by_id(&state.db, target.item_id)
                .await
                .ok()
                .flatten()
                .and_then(|row| row.series_id),
            _ => Some(target.item_id),
        };
        if let Some(version_id) = provider_source_id
            && let Ok(Some(provider_ids)) =
                items::get_provider_ids_for_version(&state.db, version_id).await
        {
            if tmdb.is_none() {
                tmdb = json_provider_u64(&provider_ids, "Tmdb");
            }
            if tvdb.is_none() {
                tvdb = json_provider_u64(&provider_ids, "Tvdb");
            }
        }
    }

    AssetIds {
        tmdb,
        tvdb,
        season,
        episode,
    }
}

struct AssetDownload<'a> {
    media: MediaType,
    kind: &'static str,
    ids: AssetIds,
    library: Option<&'a str>,
    encoded_path: &'a str,
}

async fn download_asset(
    cfg: &PosterizarrConfig,
    fetcher: &PosterizarrImageFetcher,
    client: &reqwest::Client,
    req: &AssetDownload<'_>,
) -> Result<(Vec<u8>, &'static str), &'static str> {
    // Prefer Posterizarr's API-key-authenticated provider endpoint so custom
    // `AssetPath` roots and BasicAuth setups never hit the SPA fallback on
    // `/poster_assets/...`.
    if (req.ids.tmdb.is_some() || req.ids.tvdb.is_some())
        && let PosterizarrFetchResult::Hit {
            bytes,
            content_type,
        } = fetcher
            .fetch_existing_asset(req.media, req.kind, &req.ids, req.library)
            .await
    {
        return Ok((bytes, content_type));
    }

    let response = client
        .get(format!(
            "{}/poster_assets/{}",
            cfg.server_url, req.encoded_path
        ))
        .send()
        .await
        .map_err(|_| "Asset download failed")?;
    read_asset(response).await
}

fn is_item_artwork_locked(row: &MediaItemRow) -> bool {
    if row.is_locked()
        || row
            .extra_data
            .get("LockData")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
    {
        return true;
    }
    row.locked_fields.as_array().is_some_and(|fields| {
        fields.iter().any(|entry| {
            entry.as_str().is_some_and(|field| {
                let trimmed = field.trim();
                trimmed.eq_ignore_ascii_case("Images")
                    || emby_scanner::nfo::field_locked(
                        std::slice::from_ref(&trimmed.to_owned()),
                        "Images",
                    )
            })
        })
    })
}

async fn apply(
    state: &AppState,
    service: &PosterizarrService,
    cfg: &Arc<PosterizarrConfig>,
    fetcher: &PosterizarrImageFetcher,
    client: &reqwest::Client,
    event: Event,
) -> Result<Option<i64>, &'static str> {
    let path = encoded_path(&event.relative_path).ok_or("Invalid asset path")?;
    let Some(target) = resolve(state, &event)
        .await
        .map_err(|_| "Asset lookup failed")?
    else {
        return Ok(None);
    };
    let Some(initial_row) = items::get_by_id(&state.db, target.item_id)
        .await
        .map_err(|_| "Asset lookup failed")?
    else {
        return Ok(None);
    };
    if is_item_artwork_locked(&initial_row) {
        tracing::debug!(
            item_id = target.item_id,
            entity_id = target.entity_id,
            "Skipping Posterizarr WebSocket artwork sync for locked item"
        );
        return Ok(None);
    }
    let ids = resolve_asset_ids(state, &event, &target).await;
    let request = AssetDownload {
        media: target.media_type,
        kind: target.kind,
        ids,
        library: event
            .library_name
            .as_deref()
            .or(Some(target.library_name.as_str())),
        encoded_path: &path,
    };
    let (bytes, mime) = download_asset(cfg, fetcher, client, &request).await?;
    if resolve(state, &event)
        .await
        .map_err(|_| "Asset recheck failed")?
        != Some(target.clone())
        || !Arc::ptr_eq(cfg, &service.config())
    {
        return Ok(None);
    }
    let Some(latest_row) = items::get_by_id(&state.db, target.item_id)
        .await
        .map_err(|_| "Asset recheck failed")?
    else {
        return Ok(None);
    };
    if latest_row.entity_id != target.entity_id {
        return Ok(None);
    }
    if is_item_artwork_locked(&latest_row) {
        tracing::debug!(
            item_id = target.item_id,
            entity_id = target.entity_id,
            "Skipping Posterizarr WebSocket artwork sync because item became locked"
        );
        return Ok(None);
    }
    crate::image_store::save_imported_image_bytes(
        state,
        "Entity",
        target.entity_id,
        target.kind,
        Some(0),
        &bytes,
        Some(mime),
    )
    .await
    .map_err(|_| "Asset save failed")?;
    state.invalidate_media_read_cache().await;
    state.broadcast_image_change(target.item_id);
    Ok(Some(target.item_id))
}

async fn session(
    state: &AppState,
    service: &PosterizarrService,
    config: &Arc<PosterizarrConfig>,
) -> Result<(), &'static str> {
    let url = format!("{}/ws/events", config.server_url.replacen("http", "ws", 1));
    let mut request = url
        .into_client_request()
        .map_err(|_| "Invalid WebSocket URL")?;
    if !config.api_key.is_empty() {
        let mut header =
            tokio_tungstenite::tungstenite::http::HeaderValue::from_str(&config.api_key)
                .map_err(|_| "Invalid API key")?;
        header.set_sensitive(true);
        request.headers_mut().insert("x-api-key", header);
    }
    let limits = WebSocketConfig::default()
        .max_frame_size(Some(64 * 1024))
        .max_message_size(Some(64 * 1024));
    let timeout = Duration::from_millis(config.timeout_ms);
    let (mut socket, _) = tokio::time::timeout(
        timeout,
        connect_async_with_config(request, Some(limits), false),
    )
    .await
    .map_err(|_| "WebSocket timed out")?
    .map_err(|_| "WebSocket connection failed")?;
    let fetcher = PosterizarrImageFetcher::new(config.to_runtime_config())?;
    let client = http_client(config.timeout_ms, &config.api_key)?;
    service.status(config, Status::Connected, None);
    let mut ping = tokio::time::interval(Duration::from_secs(30));
    ping.tick().await;
    loop {
        let message = tokio::select! {
            _ = ping.tick() => {
                tokio::time::timeout(timeout, socket.send(Message::Text("ping".into())))
                    .await.map_err(|_| "Heartbeat timed out")?.map_err(|_| "Heartbeat failed")?;
                continue;
            }
            msg = socket.next() => msg,
        };
        let Some(Ok(message)) = message else {
            return Err("WebSocket disconnected");
        };
        if message.is_close() {
            return Err("WebSocket closed");
        }
        if !message.is_text() && !message.is_binary() {
            continue;
        }
        let Some(event) = parse_event(&message.into_data()) else {
            continue;
        };
        if event.event != "asset_updated" && event.event != "assetUpdated" {
            continue;
        }
        let start = Instant::now();
        match apply(state, service, config, &fetcher, &client, event).await {
            Ok(Some(id)) => service.record("ws_applied", Some(id), start, None),
            Ok(None) => service.record("ws_skipped", None, start, None),
            Err(error) => service.record("ws_error", None, start, Some(error)),
        }
    }
}

async fn connect_loop(
    state: &AppState,
    service: &PosterizarrService,
    config: Arc<PosterizarrConfig>,
) {
    if !config.ws_enabled() {
        std::future::pending::<()>().await;
    }
    let mut delay = 2;
    loop {
        service.status(&config, Status::Connecting, None);
        let error = session(state, service, &config).await.err();
        if service.config_view().ws_status == Status::Connected {
            delay = 2;
        }
        service.status(&config, Status::Disconnected, error);
        tokio::time::sleep(Duration::from_secs(delay)).await;
        delay = (delay * 2).min(60);
    }
}

pub async fn run(
    state: AppState,
    service: Arc<PosterizarrService>,
    mut stop: watch::Receiver<bool>,
) {
    while !*stop.borrow() {
        let changed = service.config_notify.notified();
        tokio::pin!(changed);
        let _ = changed.as_mut().enable();
        let config = service.config();
        tokio::select! {
            biased;
            _ = stop.changed() => break,
            _ = &mut changed => continue,
            _ = connect_loop(&state, &service, config) => break,
        }
    }
    let config = service.config();
    service.status(&config, Status::Disabled, None);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_relative_and_encoded_by_component() {
        assert_eq!(
            encoded_path("TV & HD/名#1?.jpg").as_deref(),
            Some("TV%20%26%20HD/%E5%90%8D%231%3F.jpg")
        );
        for path in [
            "",
            " ",
            "/a",
            "a\\b",
            "a/../b",
            "a//b",
            "a/./b",
            "a\nb",
            &"a".repeat(1025),
        ] {
            assert_eq!(encoded_path(path), None);
        }
    }

    #[test]
    fn maps_events_and_rejects_wrong_library_type() {
        let dual_key_payload = serde_json::json!({
            "event": "asset_updated",
            "library_name": "TV",
            "libraryName": "TV",
            "folder_name": "Title [tmdbid=34]",
            "folderName": "Title [tmdbid=34]",
            "asset_type": "title_card",
            "assetType": "title_card",
            "season_number": "0",
            "seasonNumber": "0",
            "episode_number": "01",
            "episodeNumber": "01",
            "relative_path": "TV/Title [tmdbid=34]/S00E01.jpg",
            "relativePath": "TV/Title [tmdbid=34]/S00E01.jpg"
        });
        let mut event = parse_event(dual_key_payload.to_string().as_bytes())
            .expect("dual snake_case + camelCase payload must parse");
        assert_eq!(event.library_name.as_deref(), Some("TV"));
        assert_eq!(event.season_number, Some(0));
        assert_eq!(event.episode_number, Some(1));
        assert_eq!(event.target("movies"), None);
        assert_eq!(event.target("tvshows"), Some(("Episode", "Primary")));
        event.asset_type = "season".into();
        assert_eq!(event.target("tvshows"), Some(("Season", "Primary")));
        event.asset_type = "poster".into();
        assert_eq!(event.target("movies"), Some(("Movie", "Primary")));
        assert_eq!(event.target("tvshows"), Some(("Series", "Primary")));
        event.asset_type = "show_background".into();
        assert_eq!(event.target("tvshows"), Some(("Series", "Backdrop")));
    }

    async fn serve_requests<F>(
        listener: &tokio::net::TcpListener,
        count: usize,
        mut respond: F,
    ) -> std::io::Result<Vec<String>>
    where
        F: FnMut(&str, &str) -> (u16, &'static str, Vec<u8>),
    {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let mut seen = Vec::with_capacity(count);
        for _ in 0..count {
            let (mut stream, _) = listener.accept().await?;
            let mut reader = BufReader::new(&mut stream);
            let mut headers = String::new();
            while !headers.ends_with("\r\n\r\n") {
                if reader.read_line(&mut headers).await? == 0 {
                    break;
                }
            }
            let request_line = headers.lines().next().unwrap_or_default().to_owned();
            let (status, content_type, body) = respond(&request_line, &headers);
            seen.push(request_line);
            let head = format!(
                "HTTP/1.1 {status} Reply\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(head.as_bytes()).await?;
            stream.write_all(&body).await?;
        }
        Ok(seen)
    }

    fn test_config(addr: std::net::SocketAddr) -> PosterizarrConfig {
        PosterizarrConfig {
            enabled: true,
            server_url: format!("http://{addr}"),
            api_key: "ws-secret-key".into(),
            timeout_ms: 2000,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn downloads_via_provider_api_when_poster_assets_is_spa_html_or_unauthorized() {
        for (poster_status, poster_ct, poster_body) in [
            (
                200_u16,
                "text/html; charset=utf-8",
                b"<!doctype html><html><body>SPA</body></html>".to_vec(),
            ),
            (401_u16, "text/plain", b"Unauthorized".to_vec()),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind listener");
            let cfg = test_config(listener.local_addr().expect("local addr"));
            let fetcher = PosterizarrImageFetcher::new(cfg.to_runtime_config())
                .expect("build provider fetcher");
            let client = http_client(cfg.timeout_ms, &cfg.api_key).expect("build http client");

            let png_bytes = b"\x89PNG\r\n\x1a\nfake-png".to_vec();
            let expected_png = png_bytes.clone();
            let server = serve_requests(&listener, 1, move |line, headers| {
                if line.starts_with("GET /api/provider/v1/asset/show/1396?") {
                    assert!(line.contains("asset_type=season"));
                    assert!(line.contains("provider=tmdb"));
                    assert!(line.contains("create=false"));
                    assert!(line.contains("season_number=1"));
                    assert!(headers.to_lowercase().contains("x-api-key: ws-secret-key"));
                    (200, "image/png", png_bytes.clone())
                } else {
                    (poster_status, poster_ct, poster_body.clone())
                }
            });
            let req = AssetDownload {
                media: MediaType::Season,
                kind: "Primary",
                ids: AssetIds {
                    tmdb: Some(1396),
                    tvdb: None,
                    season: Some(1),
                    episode: None,
                },
                library: Some("TV"),
                encoded_path: "TV/Show/Season01.png",
            };
            let (served, result) = tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(server, download_asset(&cfg, &fetcher, &client, &req))
            })
            .await
            .expect("test must not time out");
            let requests = served.expect("mock server succeeded");
            assert_eq!(requests.len(), 1);
            assert!(requests[0].starts_with("GET /api/provider/v1/asset/show/1396?"));
            let (bytes, mime) = result.expect("provider API download must succeed");
            assert_eq!(bytes, expected_png);
            assert_eq!(mime, "image/png");
        }
    }

    #[tokio::test]
    async fn falls_back_to_poster_assets_when_provider_api_returns_404() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind listener");
        let cfg = test_config(listener.local_addr().expect("local addr"));
        let fetcher =
            PosterizarrImageFetcher::new(cfg.to_runtime_config()).expect("build provider fetcher");
        let client = http_client(cfg.timeout_ms, &cfg.api_key).expect("build http client");

        let server = serve_requests(&listener, 2, |line, headers| {
            assert!(headers.to_lowercase().contains("x-api-key: ws-secret-key"));
            if line.starts_with("GET /api/provider/v1/asset/movie/42?") {
                (404, "application/json", b"{}".to_vec())
            } else if line.starts_with("GET /poster_assets/Movies/Title.gif ") {
                (200, "image/gif", b"GIF89a".to_vec())
            } else {
                panic!("unexpected request: {line}");
            }
        });
        let req = AssetDownload {
            media: MediaType::Movie,
            kind: "Primary",
            ids: AssetIds {
                tmdb: Some(42),
                tvdb: None,
                season: None,
                episode: None,
            },
            library: Some("Movies"),
            encoded_path: "Movies/Title.gif",
        };
        let (served, result) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(server, download_asset(&cfg, &fetcher, &client, &req))
        })
        .await
        .expect("test must not time out");
        let requests = served.expect("mock server succeeded");
        assert_eq!(requests.len(), 2);
        assert!(requests[0].starts_with("GET /api/provider/v1/asset/movie/42?"));
        assert!(requests[1].starts_with("GET /poster_assets/Movies/Title.gif "));
        let (bytes, mime) = result.expect("fallback download must succeed");
        assert_eq!(bytes, b"GIF89a");
        assert_eq!(mime, "image/gif");
    }

    #[tokio::test]
    async fn reports_non_image_error_when_fallback_returns_spa_html() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind listener");
        let cfg = test_config(listener.local_addr().expect("local addr"));
        let fetcher =
            PosterizarrImageFetcher::new(cfg.to_runtime_config()).expect("build provider fetcher");
        let client = http_client(cfg.timeout_ms, &cfg.api_key).expect("build http client");

        let server = serve_requests(&listener, 1, |line, _| {
            assert!(line.starts_with("GET /poster_assets/Movies/NoId.jpg "));
            (
                200,
                "text/html; charset=utf-8",
                b"<!doctype html><html></html>".to_vec(),
            )
        });
        let req = AssetDownload {
            media: MediaType::Movie,
            kind: "Primary",
            ids: AssetIds::default(),
            library: Some("Movies"),
            encoded_path: "Movies/NoId.jpg",
        };
        let (served, result) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(server, download_asset(&cfg, &fetcher, &client, &req))
        })
        .await
        .expect("test must not time out");
        served.expect("mock server succeeded");
        assert_eq!(result, Err("Asset response is not an image"));
    }

    fn sample_media_row(
        is_locked: bool,
        locked_fields: serde_json::Value,
        extra_data: serde_json::Value,
    ) -> MediaItemRow {
        let now = chrono::Utc::now();
        MediaItemRow {
            id: 1,
            entity_id: 1,
            presentation_id: 1,
            guid: None,
            etag: None,
            name: "Sample".into(),
            original_title: None,
            sort_name: None,
            r#type: "Movie".into(),
            parent_id: None,
            library_id: 1,
            path: None,
            strm_target: None,
            overview: None,
            tagline: None,
            production_year: Some(2024),
            community_rating: None,
            official_rating: None,
            premiere_date: None,
            end_date: None,
            date_created: now,
            date_modified: None,
            run_time_ticks: None,
            media_source_run_time_ticks: None,
            container: None,
            size: None,
            width: None,
            height: None,
            video_codec: None,
            audio_codec: None,
            average_frame_rate: None,
            is_folder: false,
            is_locked,
            locked_fields,
            index_number: None,
            parent_index_number: None,
            series_id: None,
            season_id: None,
            provider_ids: serde_json::json!({}),
            media_streams: serde_json::json!([]),
            media_sources: serde_json::json!([]),
            image_tags: serde_json::json!({}),
            backdrop_image_tags: serde_json::json!([]),
            people: serde_json::json!([]),
            genres: serde_json::json!([]),
            studios: serde_json::json!([]),
            tags: serde_json::json!([]),
            chapters: serde_json::json!([]),
            external_urls: serde_json::json!([]),
            remote_trailers: serde_json::json!([]),
            extra_data,
            tmdb_collection_id: None,
            tmdb_collection_name: None,
            intro_start_ticks: None,
            intro_end_ticks: None,
            credits_start_ticks: None,
        }
    }

    #[test]
    fn artwork_lock_detection_honors_lockdata_and_case_insensitive_images_field() {
        assert!(!is_item_artwork_locked(&sample_media_row(
            false,
            serde_json::json!(["Name", "Overview"]),
            serde_json::json!({}),
        )));
        assert!(is_item_artwork_locked(&sample_media_row(
            true,
            serde_json::json!([]),
            serde_json::json!({}),
        )));
        assert!(is_item_artwork_locked(&sample_media_row(
            false,
            serde_json::json!([]),
            serde_json::json!({"LockData": true}),
        )));
        assert!(is_item_artwork_locked(&sample_media_row(
            false,
            serde_json::json!(["Name", "images"]),
            serde_json::json!({}),
        )));
        assert!(is_item_artwork_locked(&sample_media_row(
            false,
            serde_json::json!([" IMAGES "]),
            serde_json::json!({}),
        )));
    }
}
