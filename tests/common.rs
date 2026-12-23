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
        let db_url = db_url_override.unwrap_or_else(|| {
            std::env::var("TEST_DATABASE_URL")
                .or_else(|_| std::env::var("DATABASE_URL"))
                .unwrap_or_else(|_| {
                    "postgres://linlang:password@localhost:5432/linlang_test".into()
                })
        });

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

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base_url, path)
    }
}

// ── Helpers ──────────────────────────────────────────────────────────────────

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
