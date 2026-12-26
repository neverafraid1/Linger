use std::{sync::Arc, time::Duration};

use anyhow::{Context, Result};
use axum::{
    Json, Router,
    extract::{State, WebSocketUpgrade, ws::Message},
    http::{HeaderMap, StatusCode, Uri},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use emby_app::posterizarr::{dispatcher, ws_sync};
use emby_core::{error::AppResult, state::AppState};
use emby_db::repo::{images, items, libraries};
use emby_metadata::{
    provider::{
        MediaType, MetadataProvider, MetadataResult, MetadataSearchQuery, MetadataSearchResult,
        RemoteImageResult,
    },
    scraper::{ProviderBundle, ScrapeOptions, ScrapeOutcome, ScrapeSource, scrape_item_full},
};
use serde_json::{Value, json};
use sqlx::{Connection, PgConnection};
use tokio::{
    sync::{broadcast, mpsc, watch},
    time::timeout,
};
use uuid::Uuid;

use crate::common::{TestApp, empty_media_insert, test_database_url};

const CONFIG: &str = "/Linlang/Posterizarr/Config";
const TEST: &str = "/Linlang/Posterizarr/Test";
const LOGS: &str = "/Linlang/Posterizarr/Logs";
const KEY: &str = "poster-test-key";
const PNG: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC";
const WAIT: Duration = Duration::from_secs(5);

struct Fixture {
    app: TestApp,
    admin: String,
    viewer: String,
    origin: String,
    events: mpsc::UnboundedReceiver<Value>,
    send: mpsc::UnboundedSender<Value>,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

type Events = mpsc::UnboundedSender<Value>;

async fn webhook(
    State(tx): State<Events>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let key = headers.get("x-api-key").and_then(|v| v.to_str().ok());
    let _ = tx.send(json!({"key":key,"body":body}));
    if key.is_some() {
        StatusCode::OK.into_response()
    } else {
        (StatusCode::UNAUTHORIZED, "upstream-private").into_response()
    }
}

async fn asset(State(tx): State<Events>, uri: Uri, headers: HeaderMap) -> Response {
    let _ = tx.send(json!({"url":uri.to_string(), "authenticated":headers.get("x-api-key").is_some_and(|v| v==KEY)}));
    if uri.path().ends_with("/42") {
        return StatusCode::NOT_FOUND.into_response();
    }
    (
        [("content-type", "image/png")],
        STANDARD.decode(PNG).unwrap_or_default(),
    )
        .into_response()
}

async fn socket(
    State(tx): State<Events>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    if headers.get("x-api-key").is_none_or(|v| v != KEY) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    upgrade.on_upgrade(move |mut socket| async move {
        for (name, lib) in [
            ("Locked [tmdbid=9]", "Movies"),
            ("Off", "Other"),
            ("Title {tmdb-41}", "Movies"),
        ] {
            let event = json!({
                "event":"asset_updated","folderName":name,"assetType":"poster",
                "libraryName":lib,"relativePath":"Movies/Title & Art.png"
            });
            if socket
                .send(Message::Text(event.to_string().into()))
                .await
                .is_err()
            {
                return;
            }
        }
        let _ = tx.send(json!("connected"));
        let _ = socket.recv().await;
    })
}

impl Fixture {
    async fn new(url: String) -> Result<Self> {
        let app = TestApp::spawn_with_database_url(url).await;
        let (_, admin, _) = app
            .create_and_login_user(&app.state.db, "admin", true)
            .await;
        let (_, viewer, _) = app
            .create_and_login_user(&app.state.db, "viewer", false)
            .await;
        let (send, events) = mpsc::unbounded_channel();
        let mock = Router::new()
            .route("/api/webhook/arr", post(webhook))
            .route("/ws/events", get(socket))
            .route("/api/provider/v1/asset/{media}/{id}", get(asset))
            .route("/poster_assets/{*path}", get(asset))
            .route("/fallback", get(asset))
            .with_state(send.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let origin = format!("http://{}", listener.local_addr()?);
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, mock).await;
        });
        Ok(Self {
            app,
            admin,
            viewer,
            origin,
            events,
            send,
            server,
        })
    }

    async fn recv(&mut self) -> Result<Value> {
        timeout(WAIT, self.events.recv())
            .await?
            .context("missing mock request")
    }

    async fn enable(&self, ws: bool) -> Result<Value> {
        Ok(self
            .app
            .post_auth(CONFIG, &self.admin)
            .json(&json!({
                "Enabled":true, "ServerUrl":self.origin, "ApiKey":KEY, "ExpectedServerOrigin":"",
                "AutoDispatch":true, "EnableWsSync":ws
            }))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?)
    }

    async fn library(&self, name: &str, options: &Value) -> Result<i64> {
        Ok(libraries::insert(
            &self.app.state.db,
            name,
            "movies",
            &json!(["/media"]),
            options,
        )
        .await?)
    }

    async fn movie(&self, library: i64, title: &str, id: u32, locked: bool) -> Result<i64> {
        let mut row = empty_media_insert(title.into(), "Movie", library);
        row.path = Some(format!("/media/{title}/movie.mkv"));
        row.provider_ids = json!({"Tmdb":id.to_string()});
        row.is_locked = locked;
        Ok(items::insert(&self.app.state.db, &row).await?)
    }
}

async fn isolated<F>(test: impl FnOnce(Fixture) -> F + Send + 'static) -> Result<()>
where
    F: Future<Output = Result<()>> + Send + 'static,
{
    let base = test_database_url();
    let mut maintenance = PgConnection::connect(&base).await?;
    let name = format!("posterizarr_{}_test", Uuid::new_v4().simple());
    let mut url = reqwest::Url::parse(&base)?;
    url.set_path(&name);
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE {name}")))
        .execute(&mut maintenance)
        .await?;
    let result =
        tokio::spawn(async move { test(Fixture::new(url.to_string()).await?).await }).await;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "DROP DATABASE {name} WITH (FORCE)"
    )))
    .execute(&mut maintenance)
    .await?;
    result?
}

async fn changed(rx: &mut broadcast::Receiver<String>, id: i64) -> Result<()> {
    let value: Value = serde_json::from_str(&timeout(WAIT, rx.recv()).await??)?;
    assert_eq!(value["MessageType"], "LibraryChanged");
    assert_eq!(value["Data"]["ItemsUpdated"], json!([id.to_string()]));
    Ok(())
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn posterizarr_admin_config_reload_and_redaction() -> Result<()> {
    isolated(|mut f| async move {
        for req in [
            f.app.get_auth(CONFIG, &f.viewer),
            f.app.post_auth(CONFIG, &f.viewer).json(&json!({})),
            f.app.post_auth(TEST, &f.viewer).json(&json!({})),
            f.app.get_auth(LOGS, &f.viewer),
        ] {
            assert_eq!(req.send().await?.status(), StatusCode::FORBIDDEN);
        }
        assert_eq!(
            f.app.get(CONFIG).send().await?.status(),
            StatusCode::UNAUTHORIZED
        );
        assert!(
            f.app
                .state
                .posterizarr
                .load_persisted(&f.app.state, true, Some("{"))
                .await
                .is_err()
        );
        assert!(f.app.state.posterizarr.load_failure());
        assert!(!f.app.state.runtime_config.read().await.posterizarr.enabled);
        let saved = f.enable(false).await?;
        assert_eq!(saved["HasApiKey"], true);
        assert!(!saved.to_string().contains(KEY));
        f.app.state.posterizarr.load(&f.app.state).await?;
        let view: Value = f
            .app
            .get_auth(CONFIG, &f.admin)
            .send()
            .await?
            .json()
            .await?;
        assert_eq!(view, saved);
        assert_eq!(
            f.app.state.runtime_config.read().await.posterizarr.api_key,
            KEY
        );
        let test: Value = f
            .app
            .post_auth(TEST, &f.admin)
            .json(&json!({}))
            .send()
            .await?
            .json()
            .await?;
        assert_eq!(test["Ok"], true);
        assert_eq!(
            f.recv().await?,
            json!({"key":KEY,"body":{"eventType":"Test"}})
        );
        let draft = f.origin.replace("127.0.0.1", "localhost");
        let failed: Value = f
            .app
            .post_auth(TEST, &f.admin)
            .json(&json!({"ServerUrl":draft}))
            .send()
            .await?
            .json()
            .await?;
        assert_eq!(failed["Ok"], false);
        assert!(f.recv().await?["key"].is_null());
        let logs: Value = f.app.get_auth(LOGS, &f.admin).send().await?.json().await?;
        assert_eq!(logs.as_array().map(Vec::len), Some(2));
        for output in [test, failed, logs] {
            assert!(
                !output.to_string().contains(KEY)
                    && !output.to_string().contains("upstream-private")
            );
        }
        let cleared: Value = f
            .app
            .post_auth(CONFIG, &f.admin)
            .json(&json!({"ServerUrl":draft}))
            .send()
            .await?
            .json()
            .await?;
        assert_eq!(cleared["HasApiKey"], false);
        assert!(
            f.app
                .state
                .runtime_config
                .read()
                .await
                .posterizarr
                .api_key
                .is_empty()
        );
        let stale = f
            .app
            .post_auth(CONFIG, &f.admin)
            .json(&json!({"ExpectedServerOrigin":f.origin,"ApiKey":"stale"}))
            .send()
            .await?;
        assert_eq!(stale.status(), StatusCode::CONFLICT);
        Ok(())
    })
    .await
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn posterizarr_upload_delete_and_available_options() -> Result<()> {
    isolated(|f| async move {
        let lib = f.library("Movies", &json!({})).await?;
        let id = f.movie(lib, "Title", 41, false).await?;
        let mut changes = f.app.state.ws_broadcast_tx.subscribe();
        for kind in ["Primary", "Backdrop"] {
            let path = format!("/items/{id}/images/{kind}/");
            assert_eq!(
                f.app
                    .post_auth(&path, &f.admin)
                    .body(PNG)
                    .send()
                    .await?
                    .status(),
                204
            );
            changed(&mut changes, id).await?;
        }
        let path = format!("/items/{id}/images/Backdrop/0");
        assert_eq!(
            f.app.delete_auth(&path, &f.admin).send().await?.status(),
            204
        );
        changed(&mut changes, id).await?;
        let (tags, backdrops) = images::get_entity_image_tags(&f.app.state.db, id)
            .await?
            .context("tags")?;
        assert!(tags["Primary"].is_string());
        assert_eq!(backdrops, json!([]));
        for lib in ["movies", "tvshows"] {
            let path = format!("/Libraries/AvailableOptions?LibraryContentType={lib}");
            let options: Value = f.app.get_auth(&path, &f.admin).send().await?.json().await?;
            let types = options["TypeOptions"].as_array().context("types")?;
            assert_eq!(types.len(), if lib == "movies" { 1 } else { 3 });
            for entry in types {
                assert!(
                    entry["ImageFetchers"]
                        .as_array()
                        .context("providers")?
                        .iter()
                        .any(|v| v["Name"] == "Posterizarr" && v["DefaultEnabled"] == false)
                );
            }
            assert!(
                !options["DefaultLibraryOptions"]
                    .to_string()
                    .contains("Posterizarr")
            );
        }
        Ok(())
    })
    .await
}

fn options() -> Value {
    json!({"TypeOptions":[{
        "Type":"Movie","MetadataFetchers":[],"ImageFetchers":["Posterizarr","FanArt","TheMovieDb"],
        "ImageOptions":[{"Type":"Backdrop","Limit":0},{"Type":"Logo","Limit":0},
            {"Type":"Thumb","Limit":0},{"Type":"Banner","Limit":0}]
    }]})
}

struct MockProvider<'a>(&'static str, &'a Fixture);

#[async_trait::async_trait]
impl MetadataProvider for MockProvider<'_> {
    fn name(&self) -> &str {
        self.0
    }
    fn priority(&self) -> u32 {
        1
    }
    fn supports(&self, _: MediaType) -> bool {
        true
    }
    async fn search(&self, _: &MetadataSearchQuery) -> AppResult<Vec<MetadataSearchResult>> {
        Ok(vec![])
    }
    async fn get_metadata(
        &self,
        _: &str,
        _: MediaType,
        _: Option<&str>,
    ) -> AppResult<MetadataResult> {
        Ok(MetadataResult::default())
    }
    async fn get_images(&self, _: &str, _: MediaType) -> AppResult<Vec<RemoteImageResult>> {
        let _ = self.1.send.send(json!(self.0));
        if self.0 == "FanArt" {
            return Ok(vec![]);
        }
        Ok(vec![RemoteImageResult {
            url: format!("{}/fallback", self.1.origin),
            thumbnail_url: None,
            image_type: "Primary".into(),
            width: None,
            height: None,
            language: None,
            provider_name: self.0.into(),
            rating: None,
            vote_count: None,
        }])
    }
}

struct FailingMetadataProvider;

#[async_trait::async_trait]
impl MetadataProvider for FailingMetadataProvider {
    fn name(&self) -> &str {
        "TheMovieDb"
    }
    fn priority(&self) -> u32 {
        1
    }
    fn supports(&self, _: MediaType) -> bool {
        true
    }
    async fn search(&self, _: &MetadataSearchQuery) -> AppResult<Vec<MetadataSearchResult>> {
        Err(emby_core::error::AppError::ServiceUnavailable(
            "upstream unavailable".into(),
        ))
    }
    async fn get_metadata(
        &self,
        _: &str,
        _: MediaType,
        _: Option<&str>,
    ) -> AppResult<MetadataResult> {
        Err(emby_core::error::AppError::ServiceUnavailable(
            "upstream unavailable".into(),
        ))
    }
    async fn get_images(&self, _: &str, _: MediaType) -> AppResult<Vec<RemoteImageResult>> {
        Ok(vec![])
    }
}

async fn scrape(f: &Fixture, state: &AppState, id: i64) -> Result<ScrapeOutcome> {
    let runtime = state.runtime_config.read().await.clone();
    let bundle = ProviderBundle::from_app_state(state, &runtime, "en", "US");
    let mut opts = ScrapeOptions::from_library_options(&options(), "Movie");
    opts.library_name = Some("Movies".into());
    let tmdb = MockProvider("TheMovieDb", f);
    let fanart = MockProvider("FanArt", f);
    let mut sources = bundle.scrape_sources();
    sources.insert(
        0,
        ScrapeSource {
            name: tmdb.name(),
            provider: &tmdb,
            priority: 1,
        },
    );
    sources.push(ScrapeSource {
        name: fanart.name(),
        provider: &fanart,
        priority: 2,
    });
    let outcome = scrape_item_full(
        &state.db,
        &state.config.cache_dir,
        emby_metadata::scraper::ScrapeRequest {
            item_id: id,
            name: "Example",
            year: None,
            item_type: "Movie",
            sources: &sources,
            media_path: None,
            nfo_path: None,
            image_paths: &[],
            language: "en",
            proxy_url: None,
            options: &opts,
        },
    )
    .await?;
    dispatcher::emit_for_outcome(state, id, &outcome, false).await;
    Ok(outcome)
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn posterizarr_fast_hit_or_ordered_fallback_and_dispatch() -> Result<()> {
    isolated(|mut f| async move {
        f.enable(false).await?;
        let lib = f.library("Movies", &options()).await?;
        let hit = f.movie(lib, "Title", 41, false).await?;
        let miss = f.movie(lib, "Second", 42, false).await?;
        let (tx, rx) = mpsc::channel(4);
        let state = f.app.state.inner.clone().with_posterizarr_dispatch(tx);
        let (stop, shutdown) = watch::channel(false);
        let worker = tokio::spawn(dispatcher::run(
            state.clone(),
            Arc::clone(&f.app.state.posterizarr),
            rx,
            shutdown,
        ));
        assert!(matches!(
            scrape(&f, &state, hit).await?,
            ScrapeOutcome::Updated {
                posterizarr_dispatch_needed: false,
                ..
            }
        ));
        let request = f.recv().await?;
        assert_eq!(request["authenticated"], true);
        assert!(
            request["url"]
                .as_str()
                .context("asset URL")?
                .starts_with("/api/provider/v1/asset/movie/41?")
        );
        assert!(!request.to_string().contains(KEY));
        assert!(f.events.try_recv().is_err());
        assert!(matches!(
            scrape(&f, &state, miss).await?,
            ScrapeOutcome::Updated {
                posterizarr_dispatch_needed: true,
                ..
            }
        ));
        assert!(
            f.recv().await?["url"]
                .as_str()
                .context("asset URL")?
                .contains("/movie/42?")
        );
        assert_eq!(f.recv().await?, "FanArt");
        assert_eq!(f.recv().await?, "TheMovieDb");
        assert_eq!(f.recv().await?["url"], "/fallback");
        let call = f.recv().await?;
        assert_eq!(call["key"], KEY);
        assert_eq!(call["body"]["eventType"], "Download");
        assert_eq!(call["body"]["movie"]["tmdbId"], 42);
        assert!(call["body"]["movieFile"].is_object());
        for id in [hit, miss] {
            let (tags, _) = images::get_entity_image_tags(&state.db, id)
                .await?
                .context("tags")?;
            assert!(tags["Primary"].is_string());
        }

        // Unmatched ID-less movie in a Posterizarr library must stay NoMatch and never dispatch.
        let mut unmatched_row = empty_media_insert("Unknown Film".into(), "Movie", lib);
        unmatched_row.path = Some("/media/Unknown/movie.mkv".into());
        let unmatched = items::insert(&state.db, &unmatched_row).await?;
        assert!(matches!(
            scrape(&f, &state, unmatched).await?,
            ScrapeOutcome::NoMatch
        ));
        assert!(f.events.try_recv().is_err());

        // Provider errors in a Posterizarr + TMDB library must propagate rather than turn into Updated.
        let runtime = state.runtime_config.read().await.clone();
        let bundle = ProviderBundle::from_app_state(&state, &runtime, "en", "US");
        let tmdb_and_posterizarr = json!({"TypeOptions":[{
            "Type":"Movie",
            "MetadataFetchers":["TheMovieDb"],
            "ImageFetchers":["Posterizarr"]
        }]});
        let opts = ScrapeOptions::from_library_options(&tmdb_and_posterizarr, "Movie");
        let failing = FailingMetadataProvider;
        let mut sources = bundle.scrape_sources();
        sources.insert(
            0,
            ScrapeSource {
                name: failing.name(),
                provider: &failing,
                priority: 1,
            },
        );
        assert!(
            scrape_item_full(
                &state.db,
                &state.config.cache_dir,
                emby_metadata::scraper::ScrapeRequest {
                    item_id: hit,
                    name: "Title",
                    year: None,
                    item_type: "Movie",
                    sources: &sources,
                    media_path: None,
                    nfo_path: None,
                    image_paths: &[],
                    language: "en",
                    proxy_url: None,
                    options: &opts,
                },
            )
            .await
            .is_err()
        );
        assert!(f.events.try_recv().is_err());

        stop.send(true)?;
        timeout(WAIT, worker).await??;
        Ok(())
    })
    .await
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn posterizarr_asset_updated_respects_scope_and_lock() -> Result<()> {
    isolated(|mut f| async move {
        let lib = f.library("Movies", &options()).await?;
        let other = f.library("Other", &json!({})).await?;
        let on = f.movie(lib, "Title", 41, false).await?;
        let locked = f.movie(lib, "Locked", 9, true).await?;
        let off = f.movie(other, "Off", 99, false).await?;
        let mut updates = f.app.state.ws_broadcast_tx.subscribe();
        let epoch = f.app.state.media_read_cache_epoch();
        let (stop, shutdown) = watch::channel(false);
        let service = Arc::clone(&f.app.state.posterizarr);
        let worker = tokio::spawn(ws_sync::run(
            f.app.state.inner.clone(),
            service.clone(),
            shutdown,
        ));
        f.enable(true).await?;
        changed(&mut updates, on).await?;
        assert_eq!(f.recv().await?, "connected");
        let request = f.recv().await?;
        assert!(
            request["url"]
                .as_str()
                .context("asset URL")?
                .starts_with("/api/provider/v1/asset/movie/41?")
        );
        assert_eq!(request["authenticated"], true);
        assert!(f.events.try_recv().is_err());
        assert_ne!(epoch, f.app.state.media_read_cache_epoch());
        for id in [on, locked, off] {
            let (tags, _) = images::get_entity_image_tags(&f.app.state.db, id)
                .await?
                .context("tags")?;
            if id == on {
                assert_eq!(
                    tags["Primary"],
                    emby_metadata::images::image_content_tag(&STANDARD.decode(PNG)?)
                );
            } else {
                assert!(tags["Primary"].is_null());
            }
        }
        assert!(service.logs().iter().any(|v| v.action == "ws_applied"));
        stop.send(true)?;
        timeout(WAIT, worker).await??;
        Ok(())
    })
    .await
}
