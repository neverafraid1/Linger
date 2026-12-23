//! Shared test utilities for integration tests.
//!
//! Usage:
//! ```rust
//! use crate::common::TestApp;
//!
//! #[tokio::test]
//! async fn test_something() {
//!     let app = TestApp::spawn().await;
//!     let resp = app.get("/System/Info/Public").send().await.unwrap();
//!     assert_eq!(resp.status(), 200);
//! }
//! ```

use std::sync::Arc;
use std::time::Duration;

use emby_api::router::build_service;
use emby_api::state::ApiState;
use emby_core::config::AppConfig;
use emby_core::state::AppState;
use emby_db::pool::{create_pool, run_migrations};
use emby_media::transcode::TranscodeManager;
use tokio::sync::{mpsc, watch};

/// A running test application instance.
pub struct TestApp {
    /// Base URL of the test server (e.g. "http://127.0.0.1:54321")
    pub base_url: String,
    /// HTTP client pre-configured for this test app
    pub client: reqwest::Client,
    /// Keep the FS / scheduled-task channel receiver alive for in-process dispatch tests.
    _fs_event_rx: mpsc::Receiver<emby_core::state::FsEvent>,
    /// Signals the optional in-process webhook dispatcher to exit when `TestApp` drops.
    _webhook_shutdown_tx: Option<watch::Sender<bool>>,
    /// Signals the optional in-process scrobble dispatcher to exit when `TestApp` drops.
    _scrobble_shutdown_tx: Option<watch::Sender<bool>>,
    /// Optional Playback Reporting queue, shutdown handle, and worker handle.
    playback_reporting_queue: Option<emby_core::playback_reporting::PlaybackReportingQueue>,
    playback_reporting_shutdown_tx: Option<watch::Sender<bool>>,
    playback_reporting_handle: Option<tokio::task::JoinHandle<()>>,
}

impl TestApp {
    /// Spawn a test application backed by a real PostgreSQL database (without
    /// starting a background webhook dispatcher so unrelated parallel tests do
    /// not deliver against shared-DB webhook fixtures).
    ///
    /// Reads `TEST_DATABASE_URL` or `DATABASE_URL` from the environment.
    /// Falls back to `postgres://linlang:password@localhost:5432/linlang_test`.
    pub async fn spawn() -> Self {
        Self::spawn_inner(None, false, None, false, None).await
    }

    /// Spawn a test application backed by a caller-supplied isolated PostgreSQL
    /// database URL (used by global-state tests such as first-run setup and
    /// last-administrator protection so parallel tests cannot interfere).
    #[allow(dead_code)]
    pub async fn spawn_with_database_url(db_url: String) -> Self {
        Self::spawn_inner(Some(db_url), false, None, false, None).await
    }

    /// Spawn a test application with the live in-process WebhookDispatcher.
    #[allow(dead_code)]
    pub async fn spawn_with_webhooks() -> Self {
        Self::spawn_inner(None, true, None, false, None).await
    }

    /// Spawn a test application with the live in-process ScrobbleDispatcher
    /// pointed at local mock Trakt/DuckLog endpoints.
    #[allow(dead_code)]
    pub async fn spawn_with_scrobble(
        overrides: emby_api::scrobble::ScrobbleRuntimeOverrides,
    ) -> Self {
        Self::spawn_inner(None, false, Some(overrides), false, None).await
    }

    /// Spawn a test application with the live in-process PlaybackReportingWorker.
    #[allow(dead_code)]
    pub async fn spawn_with_playback_reporting() -> Self {
        Self::spawn_inner(None, false, None, true, None).await
    }

    /// Spawn a test application with a custom library scan handler (used by
    /// Emby migration end-to-end tests so `scan_library_and_wait` succeeds in-process).
    #[allow(dead_code)]
    pub async fn spawn_with_library_scan(
        scan_tx: tokio::sync::mpsc::Sender<emby_api::state::LibraryScanRequest>,
    ) -> Self {
        Self::spawn_inner(None, false, None, false, Some(scan_tx)).await
    }

    /// Deterministically flushes all queued playback reporting events & active
    /// tracker snapshots to PostgreSQL without terminating active sessions.
    #[allow(dead_code)]
    pub async fn flush_playback_reporting(&self) {
        if let Some(queue) = self.playback_reporting_queue.as_ref() {
            let (tx, rx) = tokio::sync::oneshot::channel();
            assert!(
                queue.enqueue(emby_core::playback_reporting::PlaybackReportingEvent::Flush(tx)),
                "playback reporting queue closed before flush"
            );
            rx.await
                .expect("playback reporting flush channel dropped")
                .expect("playback reporting flush failed");
        }
    }

    /// Cleanly shuts down the playback reporting worker and awaits final
    /// settlement of all active trackers.
    #[allow(dead_code)]
    pub async fn shutdown_playback_reporting(&mut self) {
        if let Some(tx) = self.playback_reporting_shutdown_tx.take() {
            let _ = tx.send(true);
        }
        if let Some(handle) = self.playback_reporting_handle.take() {
            handle.await.expect("playback reporting worker panicked");
        }
    }

    async fn spawn_inner(
        db_url_override: Option<String>,
        enable_webhooks: bool,
        scrobble_overrides: Option<emby_api::scrobble::ScrobbleRuntimeOverrides>,
        enable_playback_reporting: bool,
        library_scan_tx: Option<tokio::sync::mpsc::Sender<emby_api::state::LibraryScanRequest>>,
    ) -> Self {
        let db_url = db_url_override.unwrap_or_else(test_database_url);

        let pool = create_pool(&db_url, 5)
            .await
            .expect("Cannot connect to test database");

        run_migrations(&pool)
            .await
            .expect("Test database migration failed");

        let config = test_config(db_url.clone(), uuid::Uuid::new_v4());

        let (fs_event_tx, fs_event_rx) = mpsc::channel(100);
        let (app_state, _activity_rx, _playback_progress_rx) =
            AppState::new(pool, config.clone(), fs_event_tx, None);
        let (app_state, webhook_rx) = if enable_webhooks {
            let (tx, rx) = mpsc::channel(256);
            (app_state.with_webhook_sender(tx), Some(rx))
        } else {
            (app_state, None)
        };
        let (app_state, scrobble_rx, scrobble_state) = match scrobble_overrides {
            Some(overrides) => {
                let (tx, rx) = mpsc::channel(256);
                let scrobble_state = Arc::new(
                    emby_api::scrobble::ScrobbleState::new_with_overrides(overrides),
                );
                (
                    app_state.with_scrobble_sender(tx),
                    Some(rx),
                    Some(scrobble_state),
                )
            }
            None => (app_state, None, None),
        };
        let (app_state, pr_queue, pr_state) = if enable_playback_reporting {
            let queue = emby_core::playback_reporting::PlaybackReportingQueue::default();
            let pr_state =
                Arc::new(emby_api::playback_reporting::PlaybackReportingState::default());
            pr_state
                .load_from_db(&app_state.db)
                .await
                .expect("Failed to load playback reporting config");
            (
                app_state.with_playback_reporting_queue(queue.clone()),
                Some(queue),
                Some(pr_state),
            )
        } else {
            (app_state, None, None)
        };
        let transcode_manager = Arc::new(TranscodeManager::new(
            config.ffmpeg_path.clone(),
            config.transcode_dir.clone(),
        ));
        let mut api_state = ApiState::new(app_state.clone(), transcode_manager);
        if let Some(scrobble) = scrobble_state.as_ref() {
            scrobble
                .reload(&app_state)
                .await
                .expect("Failed to load scrobble state");
            api_state = api_state.with_scrobble(Arc::clone(scrobble));
        }
        if let Some(pr) = pr_state.as_ref() {
            api_state = api_state.with_playback_reporting(Arc::clone(pr));
        }
        if let Some(scan_tx) = library_scan_tx {
            api_state = api_state.with_library_scan_sender(scan_tx);
        }
        let webhook_shutdown_tx = webhook_rx.map(|rx| {
            let (shutdown_tx, shutdown_rx) = watch::channel(false);
            let _handle = Arc::clone(&api_state.webhooks).spawn_dispatcher(
                app_state.clone(),
                rx,
                shutdown_rx,
            );
            shutdown_tx
        });
        let (pr_shutdown_tx, pr_handle) = match (pr_queue.clone(), pr_state) {
            (Some(queue), Some(pr)) => {
                let (shutdown_tx, shutdown_rx) = watch::channel(false);
                let handle = emby_api::playback_reporting::start_playback_reporting_worker(
                    app_state.db.clone(),
                    pr,
                    queue,
                    shutdown_rx,
                );
                (Some(shutdown_tx), Some(handle))
            }
            _ => (None, None),
        };
        let scrobble_shutdown_tx = scrobble_rx.zip(scrobble_state).map(|(rx, scrobble)| {
            let (shutdown_tx, shutdown_rx) = watch::channel(false);
            let _handle =
                emby_api::scrobble::start_scrobble_dispatcher(app_state, scrobble, rx, shutdown_rx);
            shutdown_tx
        });
        let service = build_service(api_state);

        // Bind to a random OS-assigned port
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("Cannot bind test listener");
        let addr = listener.local_addr().expect("Cannot get local addr");
        let base_url = format!("http://{addr}");

        tokio::spawn(async move {
            axum::serve(listener, service.into_make_service())
                .await
                .expect("Test server failed");
        });

        // Give the server a moment to start accepting connections
        tokio::time::sleep(Duration::from_millis(50)).await;

        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .expect("Cannot build test HTTP client");

        Self {
            base_url,
            client,
            _fs_event_rx: fs_event_rx,
            _webhook_shutdown_tx: webhook_shutdown_tx,
            _scrobble_shutdown_tx: scrobble_shutdown_tx,
            playback_reporting_queue: pr_queue,
            playback_reporting_shutdown_tx: pr_shutdown_tx,
            playback_reporting_handle: pr_handle,
        }
    }

    // ── Request helpers ──────────────────────────────────────────────────────

    /// GET request builder.
    pub fn get(&self, path: &str) -> reqwest::RequestBuilder {
        self.client.get(self.url(path))
    }

    /// POST request builder.
    pub fn post(&self, path: &str) -> reqwest::RequestBuilder {
        self.client.post(self.url(path))
    }

    /// DELETE request builder.
    pub fn delete(&self, path: &str) -> reqwest::RequestBuilder {
        self.client.delete(self.url(path))
    }

    /// Authenticated GET — injects a valid `X-Emby-Authorization` header.
    pub fn get_auth(&self, path: &str, token: &str) -> reqwest::RequestBuilder {
        self.get(path)
            .header("X-Emby-Authorization", emby_auth_header(token))
    }

    /// Authenticated POST — injects a valid `X-Emby-Authorization` header.
    pub fn post_auth(&self, path: &str, token: &str) -> reqwest::RequestBuilder {
        self.post(path)
            .header("X-Emby-Authorization", emby_auth_header(token))
    }

    /// Authenticated DELETE — injects a valid `X-Emby-Authorization` header.
    pub fn delete_auth(&self, path: &str, token: &str) -> reqwest::RequestBuilder {
        self.delete(path)
            .header("X-Emby-Authorization", emby_auth_header(token))
    }

    /// Authenticate a passwordless test user and return `(access_token, session_id)`.
    pub async fn authenticate(&self, username: &str, device_id: &str) -> (String, String) {
        let auth_header = format!(
            r#"MediaBrowser Client="IntegrationTest", Device="Test", DeviceId="{device_id}", Version="1.0""#
        );
        let resp = self
            .post("/Users/AuthenticateByName")
            .header("X-Emby-Authorization", auth_header)
            .json(&serde_json::json!({ "Username": username, "Pw": "" }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "auth failed for {username}");
        let body: serde_json::Value = resp.json().await.unwrap();
        (
            body["AccessToken"].as_str().unwrap().to_string(),
            body["SessionInfo"]["Id"].as_str().unwrap().to_string(),
        )
    }

    /// Authenticate a passwordless test user and return only the access token.
    pub async fn authenticate_token(&self, username: &str, device_id: &str) -> String {
        self.authenticate(username, device_id).await.0
    }

    /// Insert a passwordless test user with full library/device access and log in.
    /// Returns `(user_id, access_token, session_id)`.
    pub async fn create_and_login_user(
        &self,
        pool: &sqlx::PgPool,
        name: &str,
        is_admin: bool,
    ) -> (uuid::Uuid, String, String) {
        let policy = serde_json::json!({
            "IsAdministrator": is_admin,
            "IsDisabled": false,
            "EnableAllFolders": true,
            "EnableAllDevices": true,
        });
        let uid = emby_db::repo::users::insert(pool, name, "", &policy, &serde_json::json!({}))
            .await
            .unwrap();
        let (token, session_id) = self.authenticate(name, &format!("dev-{name}")).await;
        (uid, token, session_id)
    }

    /// Perform a raw RFC 6455 WebSocket HTTP upgrade handshake over TCP and return
    /// `(response_headers, stream)`.
    pub async fn ws_handshake(&self, path_and_query: &str) -> (String, tokio::net::TcpStream) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let addr = self
            .base_url
            .strip_prefix("http://")
            .expect("TestApp base_url must start with http://");
        let mut stream = tokio::net::TcpStream::connect(addr)
            .await
            .expect("Cannot open TCP connection to TestApp");
        let req = format!(
            "GET {path_and_query} HTTP/1.1\r\n\
             Host: {addr}\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
             Sec-WebSocket-Version: 13\r\n\r\n"
        );
        stream.write_all(req.as_bytes()).await.unwrap();
        let mut buf = Vec::new();
        let mut b = [0u8; 1];
        while !buf.ends_with(b"\r\n\r\n") {
            let n = tokio::time::timeout(Duration::from_secs(2), stream.read(&mut b))
                .await
                .expect("Timed out waiting for WebSocket HTTP upgrade headers")
                .unwrap();
            assert!(n > 0, "TCP closed before WebSocket handshake completed");
            buf.push(b[0]);
        }
        (String::from_utf8_lossy(&buf).into_owned(), stream)
    }

    /// Open a raw RFC 6455 WebSocket connection over TCP and assert HTTP 101.
    pub async fn open_ws(&self, path_and_query: &str) -> tokio::net::TcpStream {
        let (header, stream) = self.ws_handshake(path_and_query).await;
        assert!(
            header.starts_with("HTTP/1.1 101"),
            "Expected 101 upgrade for {path_and_query}, got: {header}"
        );
        stream
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base_url, path)
    }
}

// ── Helpers ──────────────────────────────────────────────────────────────────

/// Resolve the integration test PostgreSQL connection string.
pub fn test_database_url() -> String {
    std::env::var("TEST_DATABASE_URL")
        .or_else(|_| std::env::var("DATABASE_URL"))
        .unwrap_or_else(|_| "postgres://linlang:password@localhost:5432/linlang_test".into())
}

/// Connect a PostgreSQL pool of the given size and ensure migrations are applied.
pub async fn test_pool_with_size(max_connections: u32) -> sqlx::PgPool {
    let pool = create_pool(&test_database_url(), max_connections)
        .await
        .expect("Cannot connect to test database");
    run_migrations(&pool)
        .await
        .expect("Test database migration failed");
    pool
}

/// Connect a default 5-connection PostgreSQL pool and ensure migrations are applied.
pub async fn test_pool() -> sqlx::PgPool {
    test_pool_with_size(5).await
}

/// Generate a collision-resistant synthetic TMDB numeric ID for integration fixtures.
pub fn unique_tmdb_id() -> u64 {
    700_000_000 + (uuid::Uuid::new_v4().as_u128() % 190_000_000) as u64
}

/// Build a blank `MediaItemInsert` populated with valid empty JSON collections.
pub fn empty_media_insert(
    name: String,
    item_type: &str,
    library_id: uuid::Uuid,
) -> emby_db::repo::items::MediaItemInsert {
    emby_db::repo::items::MediaItemInsert {
        sort_name: Some(name.to_lowercase()),
        name,
        item_type: item_type.into(),
        library_id,
        date_created: chrono::Utc::now(),
        media_sources: serde_json::json!([]),
        media_streams: serde_json::json!([]),
        provider_ids: serde_json::json!({}),
        image_tags: serde_json::json!({}),
        backdrop_image_tags: serde_json::json!([]),
        people: serde_json::json!([]),
        genres: serde_json::json!([]),
        studios: serde_json::json!([]),
        tags: serde_json::json!([]),
        chapters: serde_json::json!([]),
        external_urls: serde_json::json!([]),
        remote_trailers: serde_json::json!([]),
        locked_fields: serde_json::json!([]),
        extra_data: serde_json::json!({}),
        ..Default::default()
    }
}

/// Insert a minimal library row and return `(library_id, public_id)`.
pub async fn insert_test_library(
    pool: &sqlx::PgPool,
    name: &str,
    lib_type: &str,
) -> (uuid::Uuid, i64) {
    let id = uuid::Uuid::new_v4();
    let public_id: i64 = sqlx::query_scalar(
        r#"INSERT INTO libraries (id, name, type, paths, options)
           VALUES ($1, $2, $3, '["/media"]'::jsonb, '{}'::jsonb)
           RETURNING public_id"#,
    )
    .bind(id)
    .bind(name)
    .bind(lib_type)
    .fetch_one(pool)
    .await
    .unwrap();
    (id, public_id)
}

/// Insert a Series and its Episodes directly into the canonical media tables and
/// return `(series_primary_version_id, vec![(episode_version_id, episode_public_id)])`.
pub async fn insert_test_series_and_episodes(
    pool: &sqlx::PgPool,
    library_id: uuid::Uuid,
    show_name: &str,
    tmdb: u64,
    episode_runtime_ticks: i64,
    episodes: &[(i32, i32, &str)],
) -> (uuid::Uuid, Vec<(uuid::Uuid, i64)>) {
    let series_ent = uuid::Uuid::new_v4();
    let series_ver = uuid::Uuid::new_v4();
    sqlx::query(
        r#"INSERT INTO media_entities
             (id, library_id, name, type, production_year, provider_ids, is_folder, user_data_key)
           VALUES ($1, $2, $3, 'Series', 2020, $4, TRUE, $5)"#,
    )
    .bind(series_ent)
    .bind(library_id)
    .bind(show_name)
    .bind(serde_json::json!({ "Tmdb": tmdb.to_string() }))
    .bind(format!("series:tmdb:{tmdb}"))
    .execute(pool)
    .await
    .unwrap();
    let series_pres = uuid::Uuid::new_v4();
    sqlx::query(
        r#"INSERT INTO media_presentations (id, entity_id, library_id)
           VALUES ($1, $2, $3)"#,
    )
    .bind(series_pres)
    .bind(series_ent)
    .bind(library_id)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO media_versions (id, entity_id, presentation_id, library_id, path, entity_type)
           VALUES ($1, $2, $3, $4, $5, 'Series')"#,
    )
    .bind(series_ver)
    .bind(series_ent)
    .bind(series_pres)
    .bind(library_id)
    .bind(format!("/media/{show_name}-{series_ver}"))
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("UPDATE media_entities SET primary_version_id = $2 WHERE id = $1")
        .bind(series_ent)
        .bind(series_ver)
        .execute(pool)
        .await
        .unwrap();

    let mut out = Vec::new();
    for &(season, number, ep_name) in episodes {
        let ep_ent = uuid::Uuid::new_v4();
        let ep_ver = uuid::Uuid::new_v4();
        sqlx::query(
            r#"INSERT INTO media_entities
                 (id, library_id, name, type, parent_id, series_id, parent_index_number, index_number, provider_ids, user_data_key)
               VALUES ($1, $2, $3, 'Episode', $4, $4, $5, $6, '{}'::jsonb, $7)"#,
        )
        .bind(ep_ent)
        .bind(library_id)
        .bind(ep_name)
        .bind(series_ver)
        .bind(season)
        .bind(number)
        .bind(format!("episode:series:tmdb:{tmdb}:s{season}:e{number}"))
        .execute(pool)
        .await
        .unwrap();
        let ep_pres = uuid::Uuid::new_v4();
        sqlx::query(
            r#"INSERT INTO media_presentations (id, entity_id, library_id)
               VALUES ($1, $2, $3)"#,
        )
        .bind(ep_pres)
        .bind(ep_ent)
        .bind(library_id)
        .execute(pool)
        .await
        .unwrap();
        let pub_id: i64 = sqlx::query_scalar(
            r#"INSERT INTO media_versions
                 (id, entity_id, presentation_id, library_id, path, run_time_ticks,
                  width, height, video_codec, size, entity_type)
               VALUES ($1, $2, $3, $4, $5, $6, 1920, 1080, 'h264', 500000000, 'Episode')
               RETURNING public_id"#,
        )
        .bind(ep_ver)
        .bind(ep_ent)
        .bind(ep_pres)
        .bind(library_id)
        .bind(format!(
            "/media/{show_name}-s{season}e{number}-{ep_ver}.mkv"
        ))
        .bind(episode_runtime_ticks)
        .fetch_one(pool)
        .await
        .unwrap();
        sqlx::query("UPDATE media_entities SET primary_version_id = $2 WHERE id = $1")
            .bind(ep_ent)
            .bind(ep_ver)
            .execute(pool)
            .await
            .unwrap();
        out.push((ep_ver, pub_id));
    }
    (series_ver, out)
}

/// Build a minimal `X-Emby-Authorization` header value for the given token.
pub fn emby_auth_header(token: &str) -> String {
    format!(
        r#"MediaBrowser Token="{token}", DeviceId="test-device-id", Client="IntegrationTest", Device="TestRunner", Version="1.0""#
    )
}

/// Build an `AppConfig` suitable for tests (uses temp dirs, random server ID).
fn test_config(database_url: String, instance_id: uuid::Uuid) -> AppConfig {
    let test_data = std::env::temp_dir().join(format!("linlang-integration-{instance_id}"));
    AppConfig {
        database_url,
        database_max_connections: 20,
        redis_url: None,
        redis_key_prefix: "linlang:test".into(),
        server_host: "127.0.0.1".into(),
        server_port: 0,
        server_id: instance_id.to_string(),
        transcode_dir: test_data.join("transcodes"),
        cache_dir: test_data.join("cache"),
        config_dir: test_data.join("config"),
        data_dir: test_data,
        ffmpeg_path: std::path::PathBuf::from("/usr/bin/ffmpeg"),
        ffprobe_path: std::path::PathBuf::from("/usr/bin/ffprobe"),
        web_dir: None,
    }
}
