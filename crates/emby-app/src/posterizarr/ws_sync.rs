use std::sync::Arc;
use std::time::{Duration, Instant};

use emby_core::{error::AppResult, state::AppState};
use emby_db::{
    models::LibraryRow,
    repo::{
        libraries,
        posterizarr::{AssetLookup, find_assets},
    },
};
use emby_dto::admin::PosterizarrWsStatus as Status;
use emby_metadata::{
    posterizarr::{http_client, read_asset},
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

#[derive(PartialEq, Eq, Clone, Copy)]
struct Target {
    item_id: i64,
    entity_id: i64,
    kind: &'static str,
}

async fn resolve(state: &AppState, event: &Event) -> AppResult<Option<Target>> {
    let folder = event
        .folder_name
        .trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or_default()
        .trim();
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
                    kind,
                });
            }
        }
        if found.is_some() {
            return Ok(found);
        }
    }
    Ok(None)
}

async fn apply(
    state: &AppState,
    service: &PosterizarrService,
    cfg: &Arc<PosterizarrConfig>,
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
    let response = client
        .get(format!("{}/poster_assets/{path}", cfg.server_url))
        .send()
        .await
        .map_err(|_| "Asset download failed")?;
    let (bytes, mime) = read_asset(response).await?;
    if resolve(state, &event)
        .await
        .map_err(|_| "Asset recheck failed")?
        != Some(target)
        || !Arc::ptr_eq(cfg, &service.config())
    {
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
        match apply(state, service, config, &client, event).await {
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
}
