//! Exercise the direct-link HTTP contract with real media rows and a local resolver.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, Method, StatusCode, Uri, header},
    response::{IntoResponse, Response},
    routing::post,
};
use emby_api::routes::direct_link::{DIRECT_LINK_SETTING_KEY, DirectLinkConfig};
use emby_db::repo::{items, settings, users};
use reqwest::RequestBuilder;
use serde_json::{Value, json};
use sqlx::{Connection, PgConnection, PgPool};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use uuid::Uuid;

use crate::common::{TestApp, empty_media_insert, insert_test_library, test_database_url};

const CONFIG: &str = "/Linlang/DirectLink/Config";
const TEST: &str = "/Linlang/DirectLink/Test";
const LOGS: &str = "/Linlang/DirectLink/Logs";
const CLEAR: &str = "/Linlang/DirectLink/Cache/Clear";
const PREFETCH: &str = "/CloudDrive/PrefetchStatus";
const WAN: &str = "203.0.113.10";
const LAN: &str = "192.168.1.50";
const USER_AGENT: &str = "Infuse/8.0";
const SIGNED_URL: &str = "https://cdn.example.com/signed-file?opaque=signed-secret";
const MEDIA: &[u8] = b"local media bytes";

#[derive(Clone)]
struct Call {
    uri: Uri,
    headers: HeaderMap,
    body: Value,
}

type Calls = Arc<Mutex<Vec<Call>>>;

async fn resolve(
    State(calls): State<Calls>,
    uri: Uri,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let response = match uri.path() {
        "/resolve" => Json(json!({
            "url": SIGNED_URL,
            "ttl_seconds": 600,
            "headers": {"X-Resolver": "verified"}
        }))
        .into_response(),
        "/empty" => StatusCode::NO_CONTENT.into_response(),
        "/error" => (StatusCode::INTERNAL_SERVER_ERROR, "upstream-secret").into_response(),
        "/unsafe" => Json(json!({"url": "javascript:alert('unsafe-secret')"})).into_response(),
        _ => StatusCode::NOT_FOUND.into_response(),
    };
    calls.lock().unwrap().push(Call { uri, headers, body });
    response
}

struct Resolver {
    origin: String,
    calls: Calls,
    task: JoinHandle<()>,
}

impl Resolver {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let calls = Calls::default();
        let router = Router::new()
            .route("/{outcome}", post(resolve))
            .with_state(calls.clone());
        let task = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        Self {
            origin,
            calls,
            task,
        }
    }

    fn url(&self, outcome: &str) -> String {
        format!("{}/{outcome}?opaque=resolver-secret", self.origin)
    }

    fn count(&self) -> usize {
        self.calls.lock().unwrap().len()
    }

    fn call(&self, index: usize) -> Call {
        self.calls.lock().unwrap()[index].clone()
    }
}

impl Drop for Resolver {
    fn drop(&mut self) {
        self.task.abort();
    }
}

// Each server writes global resolver and proxy settings. Give it its own migrated
// database, and retain the maintenance connection for cleanup even on a test panic.
async fn with_app<F>(test: impl FnOnce(Fixture) -> F + Send + 'static)
where
    F: Future<Output = ()> + Send + 'static,
{
    let base = test_database_url();
    let mut maintenance = PgConnection::connect(&base).await.unwrap();
    let name = format!("linlang_direct_link_{}_test", Uuid::new_v4().simple());
    let mut url = reqwest::Url::parse(&base).unwrap();
    url.set_path(&name);
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE {name}")))
        .execute(&mut maintenance)
        .await
        .unwrap();
    let result = tokio::spawn(async move {
        test(Fixture::new(url.as_str()).await).await;
    })
    .await;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "DROP DATABASE {name} WITH (FORCE)"
    )))
    .execute(&mut maintenance)
    .await
    .unwrap();
    if let Err(error) = result {
        std::panic::resume_unwind(error.into_panic());
    }
}

struct Fixture {
    app: TestApp,
    pool: PgPool,
    resolver: Resolver,
    admin: String,
    viewer: String,
    viewer_id: Uuid,
    library_id: i64,
    id: i64,
    path: String,
    dir: tempfile::TempDir,
}

impl Fixture {
    async fn new(url: &str) -> Self {
        let mut app = TestApp::spawn_with_database_url(url.to_owned()).await;
        app.client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap();
        let pool = emby_db::pool::create_pool(url, 2).await.unwrap();
        // TestApp serves without socket ConnectInfo. Trust forwarded addresses
        // only in this isolated database to exercise both sides of wan_only.
        settings::set(&pool, "is_behind_proxy", "true")
            .await
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Example.mkv").to_str().unwrap().to_owned();
        tokio::fs::write(&path, MEDIA).await.unwrap();
        let library_id = insert_test_library(&pool, "Movies", "movies").await;
        let mut movie = empty_media_insert("Example".into(), "Movie", library_id);
        movie.path = Some(path.clone());
        movie.size = Some(MEDIA.len() as i64);
        movie.container = Some("mkv".into());
        movie.run_time_ticks = Some(72_000_000_000);
        let id = items::insert(&pool, &movie).await.unwrap();
        let (_, admin, _) = app.create_and_login_user(&pool, "admin", true).await;
        let (viewer_id, viewer, _) = app.create_and_login_user(&pool, "viewer", false).await;
        Self {
            app,
            pool,
            resolver: Resolver::start().await,
            admin,
            viewer,
            viewer_id,
            library_id,
            id,
            path,
            dir,
        }
    }

    async fn restricted_user(&self, name: &str, mut policy: Value) -> String {
        policy["EnableAllDevices"] = json!(true);
        users::insert(&self.pool, name, "", &policy, &json!({}))
            .await
            .unwrap();
        self.app
            .authenticate_token(name, &format!("dev-{name}"))
            .await
    }

    async fn configure(&self, patch: Value) -> Value {
        json_ok(self.app.post_auth(CONFIG, &self.admin).json(&patch)).await
    }

    async fn enable(&self) -> Value {
        self.configure(json!({
            "Enabled": true,
            "ResolverUrl": self.resolver.url("resolve"),
            "AuthToken": "bearer-secret",
            "CustomHeaders": {"X-Extra": "header-secret"},
            "NetworkPolicy": "wan_only",
            "EnableForDownload": true
        }))
        .await
    }

    async fn admin_get(&self, path: &str) -> Value {
        json_ok(self.app.get_auth(path, &self.admin)).await
    }

    async fn enable_prefetch(&self) {
        json_ok(
            self.app
                .post_auth("/Linlang/CloudDrive/Config", &self.admin)
                .json(&json!({
                    "CloudDriveUrl": self.resolver.origin, "EnablePlaybackPrefetch": true
                })),
        )
        .await;
    }

    fn request(&self, method: Method, path: &str, token: &str, ip: &str) -> RequestBuilder {
        self.app
            .client
            .request(method, format!("{}{path}", self.app.base_url))
            .header("X-Emby-Token", token)
            .header("X-Forwarded-For", ip)
            .header(header::USER_AGENT, USER_AGENT)
    }

    fn stream_path(&self) -> String {
        format!("/Videos/{}/stream?static=true&PlaySessionId=ps-1", self.id)
    }

    fn stream(&self, ip: &str) -> RequestBuilder {
        self.request(Method::GET, &self.stream_path(), &self.viewer, ip)
    }
}

async fn send(request: RequestBuilder, status: StatusCode) -> reqwest::Response {
    let response = request.send().await.unwrap();
    assert_eq!(response.status(), status, "{}", response.url().path());
    response
}

async fn json_ok(request: RequestBuilder) -> Value {
    send(request, StatusCode::OK).await.json().await.unwrap()
}

async fn assert_redirect(request: RequestBuilder) {
    let response = send(request, StatusCode::FOUND).await;
    let headers = response.headers();
    assert_eq!(headers[header::LOCATION], SIGNED_URL);
    assert_eq!(headers[header::CACHE_CONTROL], "private, no-store");
    assert_eq!(headers["referrer-policy"], "no-referrer");
    assert_eq!(headers["x-resolver"], "verified");
    assert!(response.bytes().await.unwrap().is_empty());
}

async fn assert_local(request: RequestBuilder) {
    let response = send(request, StatusCode::OK).await;
    assert!(!response.headers().contains_key(header::LOCATION));
    assert_eq!(response.bytes().await.unwrap().as_ref(), MEDIA);
}

fn assert_redacted(value: &Value) {
    let text = value.to_string();
    assert!(!text.contains("secret"));
    assert!(!text.contains("opaque="));
}

async fn reload_config(pool: &PgPool) -> DirectLinkConfig {
    // TestApp omits the server startup step. Use the same loader on the stored JSON.
    let raw = settings::get(pool, DIRECT_LINK_SETTING_KEY)
        .await
        .unwrap()
        .unwrap();
    DirectLinkConfig::parse_json_str(&raw).unwrap()
}

fn assert_diagnostic(result: &Value) {
    assert_eq!(result["Ok"], true);
    assert_eq!(result["Outcome"], "redirected");
    assert_eq!(result["TargetHost"], "https://cdn.example.com");
    assert_eq!(result["TtlSeconds"], 600);
    assert_redacted(result);
}

#[tokio::test]
#[ignore = "requires a disposable PostgreSQL 18 test database"]
async fn admin_only_config_survives_reload_and_clears_secrets_on_origin_change() {
    with_app(|f| async move {
        for request in [
            f.app.get_auth(CONFIG, &f.viewer),
            f.app.post_auth(CONFIG, &f.viewer).json(&json!({})),
            f.app
                .post_auth(TEST, &f.viewer)
                .json(&json!({"Path": f.path})),
            f.app.get_auth(LOGS, &f.viewer),
            f.app.post_auth(CLEAR, &f.viewer),
        ] {
            send(request, StatusCode::FORBIDDEN).await;
        }
        let saved = f.enable().await;
        let view = f.admin_get(CONFIG).await;
        assert_eq!(view, saved);
        assert_eq!(view["Enabled"], true);
        assert_eq!(
            view["ResolverUrl"],
            format!("{}/resolve", f.resolver.origin)
        );
        assert_eq!(view["HasAuthToken"], true);
        assert_eq!(view["HasCustomHeaders"], true);
        assert_eq!(view["CustomHeaderNames"], json!(["X-Extra"]));
        assert!(view.get("AuthToken").is_none());
        assert!(view.get("CustomHeaders").is_none());
        assert_redacted(&view);

        let loaded = reload_config(&f.pool).await;
        assert_eq!(loaded.resolver_url, f.resolver.url("resolve"));
        assert_eq!(loaded.auth_token, "bearer-secret");
        assert_eq!(loaded.custom_headers["X-Extra"], "header-secret");
        assert_eq!(serde_json::to_value(loaded.to_view(0)).unwrap(), view);

        let next = Resolver::start().await;
        let changed = f
            .configure(json!({"ResolverUrl": next.url("resolve")}))
            .await;
        assert_eq!(changed, f.admin_get(CONFIG).await);
        assert_eq!(changed["HasAuthToken"], false);
        assert_eq!(changed["HasCustomHeaders"], false);
        assert_eq!(changed["CustomHeaderNames"], json!([]));
        assert_redacted(&changed);
        let loaded = reload_config(&f.pool).await;
        assert!(loaded.auth_token.is_empty());
        assert!(loaded.custom_headers.is_empty());

        let result = json_ok(f.app.post_auth(TEST, &f.admin).json(&json!({
            "Path": "  /media/ad-hoc.mkv  ", "RequestType": "download"
        })))
        .await;
        assert_diagnostic(&result);
        assert_eq!(f.resolver.count(), 0);
        assert_eq!(next.count(), 1);
        let call = next.call(0);
        assert!(!call.headers.contains_key(header::AUTHORIZATION));
        assert!(!call.headers.contains_key("x-extra"));
        assert_eq!(call.body["request_type"], "download");
        assert_eq!(call.body["path"], "/media/ad-hoc.mkv");
        assert!(call.body["item_id"].is_null());
        assert!(call.body["raw_path"].is_null());
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a disposable PostgreSQL 18 test database"]
async fn stale_admin_credentials_cannot_overwrite_another_editors_resolver() {
    with_app(|f| async move {
        f.enable().await;
        let a = f.admin_get(CONFIG).await;
        let expected = reqwest::Url::parse(a["ResolverUrl"].as_str().unwrap())
            .unwrap()
            .origin()
            .ascii_serialization();
        let (_, admin_b, _) = f.app.create_and_login_user(&f.pool, "editor-b", true).await;
        let next = Resolver::start().await;
        let b = json_ok(f.app.post_auth(CONFIG, &admin_b).json(&json!({
            "ExpectedResolverOrigin": expected,
            "ResolverUrl": next.url("resolve"),
            "AuthToken": "editor-b-secret",
            "CustomHeaders": {"X-Editor": "editor-b-header-secret"}
        })))
        .await;
        let stale = f.app.post_auth(CONFIG, &f.admin).json(&json!({
            "ExpectedResolverOrigin": expected,
            "AuthToken": "stale-secret",
            "CustomHeaders": {"X-Editor": "stale-header-secret"}
        }));
        let conflict: Value = send(stale, StatusCode::CONFLICT)
            .await
            .json()
            .await
            .unwrap();
        assert_eq!(conflict["error_code"], "Conflict");
        assert_redacted(&conflict);
        assert_eq!(f.admin_get(CONFIG).await, b);
        let persisted = reload_config(&f.pool).await;
        assert_eq!(persisted.resolver_url, next.url("resolve"));
        assert_eq!(persisted.auth_token, "editor-b-secret");
        assert_eq!(
            persisted.custom_headers["X-Editor"],
            "editor-b-header-secret"
        );

        assert_redirect(f.stream(WAN)).await;
        assert_eq!(f.resolver.count(), 0);
        let call = next.call(0);
        assert_eq!(
            call.headers[header::AUTHORIZATION],
            "Bearer editor-b-secret"
        );
        assert_eq!(call.headers["x-editor"], "editor-b-header-secret");
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a disposable PostgreSQL 18 test database"]
async fn wan_direct_play_redirects_ranges_and_suppresses_session_prefetch() {
    with_app(|f| async move {
        f.enable().await;
        f.enable_prefetch().await;
        sqlx::query(
            "UPDATE media_entities SET etag = 'abc123'
             WHERE id = (SELECT entity_id FROM media_versions WHERE id = $1)",
        )
        .bind(f.id)
        .execute(&f.pool)
        .await
        .unwrap();

        assert_redirect(f.stream(WAN).header(header::RANGE, "bytes=0-")).await;
        assert_redirect(f.stream(WAN).header(header::RANGE, "bytes=8-")).await;
        assert_eq!(f.resolver.count(), 1);
        let call = f.resolver.call(0);
        assert_eq!(call.uri.query(), Some("opaque=resolver-secret"));
        assert_eq!(call.headers[header::AUTHORIZATION], "Bearer bearer-secret");
        assert_eq!(call.headers["x-extra"], "header-secret");
        assert_eq!(call.headers[header::CONTENT_TYPE], "application/json");
        assert_eq!(
            call.body,
            json!({
                "event": "resolve_direct_link", "request_type": "stream",
                "item_id": f.id.to_string(), "library_id": f.library_id.to_string(),
                "user_id": f.viewer_id, "username": "viewer",
                "path": f.path, "raw_path": f.path, "size": MEDIA.len(),
                "container": "mkv", "etag": "abc123",
                "client_ip": WAN, "is_lan": false, "user_agent": USER_AGENT,
                "device_id": "dev-viewer", "play_session_id": "ps-1", "range": "bytes=0-"
            })
        );
        let logs = f.admin_get(LOGS).await;
        assert_redacted(&logs);
        let entries = logs.as_array().unwrap();
        assert_eq!(entries.len(), 2);
        for entry in entries {
            assert_eq!(entry["RequestType"], "stream");
            assert_eq!(entry["ItemId"], f.id.to_string());
            assert_eq!(entry["ItemName"], "Example");
            assert_eq!(entry["ClientIp"], WAN);
            assert_eq!(entry["IsLan"], false);
            assert_eq!(entry["Outcome"], "redirected");
            assert_eq!(entry["TargetHost"], "https://cdn.example.com");
        }

        let start = f
            .app
            .post_auth("/Sessions/Playing", &f.viewer)
            .json(&json!({"ItemId": f.id.to_string(), "PlaySessionId": "ps-1"}));
        send(start, StatusCode::NO_CONTENT).await;
        let status = f.admin_get(PREFETCH).await;
        assert_eq!(status["DirectPaths"], 1);
        assert_eq!(status["DirectSkips"], 1);
        assert_eq!(status["Starts"], 0);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a disposable PostgreSQL 18 test database"]
async fn local_strm_uses_mounted_target_for_redirect_start_progress_and_stop() {
    with_app(|f| async move {
        f.enable().await;
        f.enable_prefetch().await;
        let mounted = f.dir.path().join("mounted");
        tokio::fs::create_dir(&mounted).await.unwrap();
        let target = mounted.join("movie.mkv").to_str().unwrap().to_owned();
        let wrapper = f.dir.path().join("movie.strm").to_str().unwrap().to_owned();
        tokio::fs::write(&target, MEDIA).await.unwrap();
        tokio::fs::write(&wrapper, &target).await.unwrap();
        let mut movie = empty_media_insert("Mounted".into(), "Movie", f.library_id);
        movie.path = Some(wrapper.clone());
        movie.strm_target = Some(target.clone());
        movie.run_time_ticks = Some(1_000_000);
        let id = items::insert(&f.pool, &movie).await.unwrap();
        let path = format!("/Videos/{id}/stream?static=true&PlaySessionId=mounted");
        assert_redirect(f.request(Method::GET, &path, &f.viewer, WAN)).await;
        let call = f.resolver.call(0);
        assert_eq!(call.body["path"], target);
        assert_eq!(call.body["raw_path"], wrapper);
        let marked = f.admin_get(PREFETCH).await;
        assert_eq!(marked["DirectPaths"], 1);
        let recent = marked["Recent"][0].as_str().unwrap();
        assert!(recent.ends_with(&format!("direct {target}")));

        for (endpoint, position, skips, paths) in [
            ("/Sessions/Playing", 0, 1, 1),
            ("/Sessions/Playing/Progress", 910_000, 2, 1),
            ("/Sessions/Playing/Stopped", 950_000, 2, 0),
        ] {
            let report = f.app.post_auth(endpoint, &f.viewer).json(&json!({
                "ItemId": id.to_string(), "PlaySessionId": "mounted", "PositionTicks": position
            }));
            send(report, StatusCode::NO_CONTENT).await;
            let status = f.admin_get(PREFETCH).await;
            assert_eq!(status["DirectSkips"], skips, "{endpoint}");
            assert_eq!(status["DirectPaths"], paths, "{endpoint}");
            assert_eq!(status["Starts"], 0);
        }
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a disposable PostgreSQL 18 test database"]
async fn real_item_test_bypasses_cache_and_clear_forces_fresh_remote_resolution() {
    with_app(|f| async move {
        f.enable().await;
        let target = format!("{}/source?opaque=source-secret", f.resolver.origin);
        let mut strm = empty_media_insert("Remote".into(), "Movie", f.library_id);
        strm.path = Some(format!("{}.strm", f.path));
        strm.strm_target = Some(target.clone());
        let id = items::insert(&f.pool, &strm).await.unwrap();
        let path = format!("/Videos/{id}/stream?static=true");
        assert_redirect(f.request(Method::GET, &path, &f.viewer, WAN)).await;
        assert_eq!(f.admin_get(CONFIG).await["CacheEntryCount"], 1);
        assert_eq!(f.resolver.count(), 1);
        let result = json_ok(
            f.request(Method::POST, TEST, &f.admin, WAN)
                .json(&json!({"ItemId": id.to_string()})),
        )
        .await;
        assert_diagnostic(&result);
        assert_eq!(f.resolver.count(), 2);
        for index in 0..2 {
            let body = f.resolver.call(index).body;
            assert_eq!(body["request_type"], "stream");
            assert_eq!(body["item_id"], id.to_string());
            assert_eq!(body["path"], target);
            assert_eq!(body["raw_path"], strm.path.as_deref().unwrap());
        }
        assert_eq!(f.resolver.call(1).body["username"], "admin");
        let cleared = json_ok(f.app.post_auth(CLEAR, &f.admin)).await;
        assert_eq!(cleared, json!({"ClearedEntries": 1}));
        assert_eq!(f.admin_get(CONFIG).await["CacheEntryCount"], 0);
        assert_redirect(f.request(Method::GET, &path, &f.viewer, WAN)).await;
        assert_eq!(f.resolver.count(), 3);
        assert_eq!(f.admin_get(PREFETCH).await["DirectPaths"], 0);
        let logs = f.admin_get(LOGS).await;
        assert_eq!(logs.as_array().unwrap().len(), 2);
        assert_redacted(&logs);

        // Stopping a remote STRM must not clear a local marker in the same session.
        assert_redirect(f.stream(WAN)).await;
        assert_eq!(f.admin_get(PREFETCH).await["DirectPaths"], 1);
        for endpoint in ["/Sessions/Playing", "/Sessions/Playing/Stopped"] {
            let report = f.app.post_auth(endpoint, &f.viewer).json(&json!({
                "ItemId": id.to_string(), "PlaySessionId": "remote"
            }));
            send(report, StatusCode::NO_CONTENT).await;
        }
        assert_eq!(f.admin_get(PREFETCH).await["DirectPaths"], 1);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a disposable PostgreSQL 18 test database"]
async fn only_authorized_wan_direct_play_gets_reach_the_resolver() {
    with_app(|f| async move {
        assert_local(f.stream(WAN)).await;
        f.enable().await;
        for ip in [LAN, "127.0.0.1", "::ffff:192.168.1.50"] {
            assert_local(f.stream(ip)).await;
        }

        let id = f.id;
        let streams = [
            f.stream_path(),
            format!("/Videos/{id}/stream.mkv?static=true"),
            format!("/Videos/{id}/original.mkv"),
            format!("/Audio/{id}/stream?static=true"),
            format!("/Audio/{id}/stream.mp3?static=true"),
        ];
        for path in &streams {
            let head = send(
                f.request(Method::HEAD, path, &f.viewer, WAN),
                StatusCode::OK,
            )
            .await;
            assert!(!head.headers().contains_key(header::LOCATION));
            assert!(head.bytes().await.unwrap().is_empty());
        }
        let denied = f
            .restricted_user("blocked", json!({"EnableMediaPlayback": false}))
            .await;
        let request = f.request(Method::GET, &f.stream_path(), &denied, WAN);
        let blocked = send(request, StatusCode::FORBIDDEN).await;
        assert!(blocked.text().await.unwrap().contains("MediaPlayback"));

        let master = format!("/Videos/{id}/master.m3u8");
        let hls = send(
            f.request(Method::GET, &master, &f.viewer, WAN),
            StatusCode::OK,
        )
        .await;
        assert!(hls.text().await.unwrap().starts_with("#EXTM3U"));
        // Deny transcoding to reach the non-static branch without launching FFmpeg.
        let no_transcode = f
            .restricted_user(
                "direct-only",
                json!({"EnableVideoPlaybackTranscoding": false}),
            )
            .await;
        let transcode = format!("/Videos/{id}/stream?static=false&VideoCodec=h264");
        let request = f.request(Method::GET, &transcode, &no_transcode, WAN);
        let blocked = send(request, StatusCode::FORBIDDEN).await;
        assert!(
            blocked
                .text()
                .await
                .unwrap()
                .contains("VideoPlaybackTranscoding")
        );
        assert_eq!(f.resolver.count(), 0);
        assert_eq!(f.admin_get(LOGS).await, json!([]));
        assert_eq!(f.admin_get(PREFETCH).await["DirectPaths"], 0);

        for path in &streams {
            assert_redirect(f.request(Method::GET, path, &f.viewer, WAN)).await;
        }
        assert_eq!(f.resolver.count(), 1);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a disposable PostgreSQL 18 test database"]
async fn fallback_policy_applies_to_204_500_and_unsafe_redirects_only_in_scope() {
    with_app(|f| async move {
        f.enable().await;
        for (outcome, message) in [
            ("empty", "Direct-link resolver fallback is disabled"),
            ("error", "Resolver returned HTTP 500"),
            ("unsafe", "Invalid redirect URL"),
        ] {
            f.configure(json!({
                "ResolverUrl": f.resolver.url(outcome), "AllowFallback": true
            }))
            .await;
            assert_local(f.stream(WAN)).await;
            f.configure(json!({"AllowFallback": false})).await;
            let blocked = send(f.stream(WAN), StatusCode::BAD_GATEWAY).await;
            assert_eq!(blocked.headers()[header::CONTENT_TYPE], "text/plain");
            assert!(!blocked.headers().contains_key(header::LOCATION));
            assert_eq!(blocked.text().await.unwrap(), message);
            assert_local(f.stream(LAN)).await;
        }
        assert_eq!(f.resolver.count(), 6);
        assert_eq!(f.admin_get(PREFETCH).await["DirectPaths"], 0);
        assert_eq!(f.admin_get(CONFIG).await["CacheEntryCount"], 0);
        let logs = f.admin_get(LOGS).await;
        assert_redacted(&logs);
        let outcomes: Vec<_> = logs
            .as_array()
            .unwrap()
            .iter()
            .map(|log| log["Outcome"].as_str().unwrap())
            .collect();
        assert_eq!(
            outcomes,
            [
                "error",
                "error",
                "error",
                "error",
                "fallback_blocked",
                "fallback"
            ]
        );
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a disposable PostgreSQL 18 test database"]
async fn download_and_file_respect_access_head_download_policy_and_scope() {
    with_app(|f| async move {
        f.enable().await;
        let download = format!("/Items/{}/Download", f.id);
        let file = format!("/Items/{}/File", f.id);
        let hidden = f
            .restricted_user("hidden", json!({"EnableAllFolders": false}))
            .await;
        // Default user policy now disables media downloading unless explicitly granted.
        let denied = f.restricted_user("no-download", json!({})).await;
        let downloader = f
            .restricted_user("downloader", json!({"EnableContentDownloading": true}))
            .await;
        let mut folder = empty_media_insert("Series".into(), "Series", f.library_id);
        folder.is_folder = true;
        folder.path = Some(f.dir.path().to_str().unwrap().to_owned());
        let folder_id = items::insert(&f.pool, &folder).await.unwrap();
        for endpoint in ["Download", "File"] {
            let path = format!("/Items/{folder_id}/{endpoint}");
            let request = f.request(Method::GET, &path, &downloader, WAN);
            send(request, StatusCode::NOT_FOUND).await;
        }
        for path in [&download, &file] {
            send(
                f.request(Method::HEAD, path, &downloader, WAN),
                StatusCode::OK,
            )
            .await;
            let inaccessible = f.request(Method::GET, path, &hidden, WAN);
            send(inaccessible, StatusCode::NOT_FOUND).await;
        }
        let request = f.request(Method::GET, &download, &denied, WAN);
        let blocked = send(request, StatusCode::FORBIDDEN).await;
        assert!(blocked.text().await.unwrap().contains("DownloadContent"));
        assert_eq!(f.resolver.count(), 0);
        assert_redirect(f.request(Method::GET, &download, &downloader, WAN)).await;
        let body = f.resolver.call(0).body;
        assert_eq!(body["request_type"], "download");
        assert_eq!(body["path"], f.path);
        assert_eq!(body["username"], "downloader");
        assert!(body["play_session_id"].is_null());
        // File is a content URL and remains accessible with downloads disabled.
        assert_redirect(f.request(Method::GET, &file, &denied, WAN)).await;
        assert_eq!(f.resolver.count(), 2);
        assert_eq!(f.resolver.call(1).body["username"], "no-download");
        assert_ne!(f.resolver.call(1).body["user_id"], body["user_id"]);
        assert_redirect(f.request(Method::GET, &download, &downloader, WAN)).await;
        assert_redirect(f.request(Method::GET, &file, &denied, WAN)).await;
        assert_eq!(f.resolver.count(), 2);
        assert_eq!(f.admin_get(CONFIG).await["CacheEntryCount"], 2);
        assert_eq!(f.admin_get(PREFETCH).await["DirectPaths"], 0);

        f.configure(json!({
            "ResolverUrl": f.resolver.url("empty"), "AllowFallback": false
        }))
        .await;
        let request = f.request(Method::GET, &download, &downloader, WAN);
        let blocked = send(request, StatusCode::BAD_GATEWAY).await;
        assert_eq!(
            blocked.text().await.unwrap(),
            "Direct-link resolver fallback is disabled"
        );
        assert_eq!(f.resolver.count(), 3);

        f.configure(json!({"EnableForDownload": false})).await;
        assert_local(f.request(Method::GET, &download, &downloader, WAN)).await;
        assert_local(f.request(Method::GET, &file, &denied, WAN)).await;
        assert_eq!(f.resolver.count(), 3);

        // When both playback and downloading are disabled, /Items/{id}/File must return 403.
        let double_denied = f
            .restricted_user(
                "no-play-no-download",
                json!({
                    "EnableMediaPlayback": false,
                    "EnableContentDownloading": false
                }),
            )
            .await;
        send(
            f.request(Method::GET, &file, &double_denied, WAN),
            StatusCode::FORBIDDEN,
        )
        .await;
        send(
            f.request(Method::HEAD, &file, &double_denied, WAN),
            StatusCode::FORBIDDEN,
        )
        .await;
        assert_eq!(f.resolver.count(), 3);
    })
    .await;
}
