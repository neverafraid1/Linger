//! End-to-end PostgreSQL + Mock Trakt/DuckLog Server integration tests.

use std::collections::{HashMap, VecDeque};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::time::Duration;

use axum::{
    Json, Router,
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::{get, post},
};
use chrono::{Duration as ChronoDuration, Utc};
use emby_api::scrobble::{ScrobbleEndpointOverride, ScrobbleProvider, ScrobbleRuntimeOverrides};
use emby_db::repo::scrobble::{
    self, BindingWriteError, RemoteResumeUpdate, RemoteUnwatchedUpdate, RemoteWatchedUpdate,
};

const TEST_TRAKT_CLIENT_ID: &str = "test-trakt-client-id";
const TEST_DUCKLOG_CLIENT_ID: &str = "test-ducklog-client-id";
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use crate::common::{
    TestApp, emby_auth_header, insert_test_library, insert_test_series_and_episodes, test_pool,
};

#[derive(Debug, Clone)]
struct RecordedCall {
    path: String,
    query: String,
    api_key: String,
    api_version: String,
    auth: String,
    if_none_match: Option<String>,
    body: Value,
}

type MoviePage = (StatusCode, HeaderMap, Vec<Value>);

#[derive(Default)]
struct MockUpstreamState {
    calls: Mutex<Vec<RecordedCall>>,
    device_poll_mode: Mutex<String>, // "pending" | "slow_down" | "ok" | "expired"
    valid_access_token: Mutex<String>,
    valid_refresh_token: Mutex<String>,
    refresh_invalid_grant: AtomicBool,
    scrobble_stop_409: AtomicBool,
    scrobble_start_429: AtomicBool,
    trakt_shows_missing_seasons: AtomicBool,
    trakt_shows_fail_page2: AtomicBool,
    watched_movies: Mutex<Vec<Value>>,
    movie_pages: Mutex<VecDeque<MoviePage>>,
    watched_shows_page1: Mutex<Vec<Value>>,
    watched_shows_page2: Mutex<Vec<Value>>,
    playback_movies: Mutex<Vec<Value>>,
    playback_episodes: Mutex<Vec<Value>>,
    last_activities: Mutex<Value>,
    etag_version: AtomicUsize,
}

impl MockUpstreamState {
    fn new(access: &str, refresh: &str) -> Arc<Self> {
        Arc::new(Self {
            device_poll_mode: Mutex::new("ok".into()),
            valid_access_token: Mutex::new(access.into()),
            valid_refresh_token: Mutex::new(refresh.into()),
            last_activities: Mutex::new(json!({
                "all": "2026-12-20T08:00:00.000Z",
                "movies": {
                    "watched_at": "2026-12-20T08:00:00.000Z",
                    "paused_at": "2026-12-20T08:00:00.000Z"
                },
                "episodes": {
                    "watched_at": "2026-12-20T08:00:00.000Z",
                    "paused_at": "2026-12-20T08:00:00.000Z"
                }
            })),
            ..Default::default()
        })
    }

    fn queue_movie_page(&self, status: StatusCode, total: Option<u32>, rows: Vec<Value>) {
        let mut headers = HeaderMap::new();
        if let Some(total) = total {
            headers.insert(
                "x-pagination-page-count",
                total.to_string().parse().unwrap(),
            );
        }
        self.movie_pages
            .lock()
            .unwrap()
            .push_back((status, headers, rows));
    }

    fn record(
        &self,
        path: &str,
        query: &HashMap<String, String>,
        headers: &HeaderMap,
        body: Value,
    ) {
        let mut pairs: Vec<String> = query.iter().map(|(k, v)| format!("{k}={v}")).collect();
        pairs.sort();
        self.calls.lock().unwrap().push(RecordedCall {
            path: path.into(),
            query: pairs.join("&"),
            api_key: headers
                .get("trakt-api-key")
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .into(),
            api_version: headers
                .get("trakt-api-version")
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .into(),
            auth: headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .into(),
            if_none_match: headers
                .get("if-none-match")
                .and_then(|v| v.to_str().ok())
                .map(ToString::to_string),
            body,
        });
    }

    fn check_bearer(&self, headers: &HeaderMap) -> bool {
        let expected = format!("Bearer {}", self.valid_access_token.lock().unwrap());
        headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v == expected)
    }

    fn calls_snapshot(&self) -> Vec<RecordedCall> {
        self.calls.lock().unwrap().clone()
    }
}

async fn spawn_mock_upstream(
    provider_label: &'static str,
    state: Arc<MockUpstreamState>,
) -> String {
    let app = Router::new()
        .route(
            "/oauth/device/code",
            post({
                let label = provider_label;
                move |State(st): State<Arc<MockUpstreamState>>,
                      headers: HeaderMap,
                      Json(body): Json<Value>| async move {
                    st.record("/oauth/device/code", &HashMap::new(), &headers, body);
                    Json(json!({
                        "device_code": format!("dev-code-{label}"),
                        "user_code": "ABCD2345",
                        "verification_url": format!("https://{label}.example/activate"),
                        "expires_in": 600,
                        "interval": 1
                    }))
                }
            }),
        )
        .route(
            "/oauth/device/token",
            post(
                |State(st): State<Arc<MockUpstreamState>>,
                 headers: HeaderMap,
                 Json(body): Json<Value>| async move {
                    st.record("/oauth/device/token", &HashMap::new(), &headers, body);
                    let mode = st.device_poll_mode.lock().unwrap().clone();
                    match mode.as_str() {
                        "pending" => (
                            StatusCode::BAD_REQUEST,
                            Json(json!({ "error": "authorization_pending" })),
                        )
                            .into_response(),
                        "slow_down" => (
                            StatusCode::TOO_MANY_REQUESTS,
                            [("Retry-After", "2")],
                            Json(json!({ "error": "slow_down" })),
                        )
                            .into_response(),
                        "ok" => {
                            let access = st.valid_access_token.lock().unwrap().clone();
                            let refresh = st.valid_refresh_token.lock().unwrap().clone();
                            (
                                StatusCode::OK,
                                Json(json!({
                                    "access_token": access,
                                    "token_type": "bearer",
                                    "expires_in": 86400,
                                    "refresh_token": refresh,
                                    "created_at": Utc::now().timestamp()
                                })),
                            )
                                .into_response()
                        }
                        _ => (StatusCode::GONE, Json(json!({ "error": "expired_token" })))
                            .into_response(),
                    }
                },
            ),
        )
        .route(
            "/oauth/token",
            post(
                |State(st): State<Arc<MockUpstreamState>>,
                 headers: HeaderMap,
                 Json(body): Json<Value>| async move {
                    st.record("/oauth/token", &HashMap::new(), &headers, body.clone());
                    if st.refresh_invalid_grant.load(Ordering::SeqCst) {
                        return (
                            StatusCode::BAD_REQUEST,
                            Json(json!({
                                "error": "invalid_grant",
                                "error_description": "refresh token revoked"
                            })),
                        )
                            .into_response();
                    }
                    let new_access = format!("rotated-access-{}", Uuid::new_v4());
                    let new_refresh = format!("rotated-refresh-{}", Uuid::new_v4());
                    *st.valid_access_token.lock().unwrap() = new_access.clone();
                    *st.valid_refresh_token.lock().unwrap() = new_refresh.clone();
                    (
                        StatusCode::OK,
                        Json(json!({
                            "access_token": new_access,
                            "token_type": "bearer",
                            "expires_in": 86400,
                            "refresh_token": new_refresh,
                            "created_at": Utc::now().timestamp()
                        })),
                    )
                        .into_response()
                },
            ),
        )
        .route(
            "/oauth/revoke",
            post(
                |State(st): State<Arc<MockUpstreamState>>,
                 headers: HeaderMap,
                 Json(body): Json<Value>| async move {
                    st.record("/oauth/revoke", &HashMap::new(), &headers, body);
                    StatusCode::OK
                },
            ),
        )
        .route(
            "/users/me",
            get({
                let label = provider_label;
                move |State(st): State<Arc<MockUpstreamState>>,
                      Query(q): Query<HashMap<String, String>>,
                      headers: HeaderMap| async move {
                    st.record("/users/me", &q, &headers, Value::Null);
                    if !st.check_bearer(&headers) {
                        return StatusCode::UNAUTHORIZED.into_response();
                    }
                    Json(json!({ "username": format!("remote-{label}-user") })).into_response()
                }
            }),
        )
        .route(
            "/scrobble/{action}",
            post(
                |State(st): State<Arc<MockUpstreamState>>,
                 axum::extract::Path(action): axum::extract::Path<String>,
                 headers: HeaderMap,
                 Json(body): Json<Value>| async move {
                    let path = format!("/scrobble/{action}");
                    st.record(&path, &HashMap::new(), &headers, body);
                    if !st.check_bearer(&headers) {
                        return StatusCode::UNAUTHORIZED.into_response();
                    }
                    if action == "start" && st.scrobble_start_429.load(Ordering::SeqCst) {
                        return (
                            StatusCode::TOO_MANY_REQUESTS,
                            [("Retry-After", "60")],
                            Json(json!({ "error": "rate_limit_exceeded" })),
                        )
                            .into_response();
                    }
                    if action == "stop" && st.scrobble_stop_409.load(Ordering::SeqCst) {
                        return (
                            StatusCode::CONFLICT,
                            Json(json!({ "watched_at": Utc::now().to_rfc3339() })),
                        )
                            .into_response();
                    }
                    (
                        StatusCode::CREATED,
                        Json(json!({
                            "id": 123,
                            "action": if action == "stop" { "scrobble" } else { &action }
                        })),
                    )
                        .into_response()
                },
            ),
        )
        .route(
            "/sync/history",
            post(
                |State(st): State<Arc<MockUpstreamState>>,
                 headers: HeaderMap,
                 Json(body): Json<Value>| async move {
                    st.record("/sync/history", &HashMap::new(), &headers, body.clone());
                    if !st.check_bearer(&headers) {
                        return StatusCode::UNAUTHORIZED.into_response();
                    }
                    let movies = body
                        .get("movies")
                        .and_then(Value::as_array)
                        .map(|a| a.len())
                        .unwrap_or(0);
                    let episodes: usize = body
                        .get("shows")
                        .and_then(Value::as_array)
                        .map(|shows| {
                            shows
                                .iter()
                                .flat_map(|s| {
                                    s.get("seasons")
                                        .and_then(Value::as_array)
                                        .into_iter()
                                        .flatten()
                                })
                                .map(|sea| {
                                    sea.get("episodes")
                                        .and_then(Value::as_array)
                                        .map(|e| e.len())
                                        .unwrap_or(0)
                                })
                                .sum()
                        })
                        .unwrap_or(0);
                    (
                        StatusCode::CREATED,
                        Json(json!({
                            "added": { "movies": movies, "episodes": episodes },
                            "not_found": { "movies": [], "shows": [], "seasons": [], "episodes": [] }
                        })),
                    )
                        .into_response()
                },
            ),
        )
        .route(
            "/sync/history/remove",
            post(
                |State(st): State<Arc<MockUpstreamState>>,
                 headers: HeaderMap,
                 Json(body): Json<Value>| async move {
                    st.record("/sync/history/remove", &HashMap::new(), &headers, body);
                    if !st.check_bearer(&headers) {
                        return StatusCode::UNAUTHORIZED.into_response();
                    }
                    (
                        StatusCode::OK,
                        Json(json!({
                            "deleted": { "movies": 1, "episodes": 0 },
                            "not_found": { "movies": [], "shows": [], "seasons": [], "episodes": [] }
                        })),
                    )
                        .into_response()
                },
            ),
        )
        .route(
            "/sync/favorites",
            post(
                |State(st): State<Arc<MockUpstreamState>>,
                 headers: HeaderMap,
                 Json(body): Json<Value>| async move {
                    st.record("/sync/favorites", &HashMap::new(), &headers, body);
                    if !st.check_bearer(&headers) {
                        return StatusCode::UNAUTHORIZED.into_response();
                    }
                    (
                        StatusCode::CREATED,
                        Json(json!({
                            "added": { "movies": 1, "shows": 0 },
                            "not_found": { "movies": [], "shows": [] }
                        })),
                    )
                        .into_response()
                },
            ),
        )
        .route(
            "/sync/collection",
            post(
                |State(st): State<Arc<MockUpstreamState>>,
                 headers: HeaderMap,
                 Json(body): Json<Value>| async move {
                    st.record("/sync/collection", &HashMap::new(), &headers, body.clone());
                    if !st.check_bearer(&headers) {
                        return StatusCode::UNAUTHORIZED.into_response();
                    }
                    let movies = body
                        .get("movies")
                        .and_then(Value::as_array)
                        .map(|a| a.len())
                        .unwrap_or(0);
                    let shows = body
                        .get("shows")
                        .and_then(Value::as_array)
                        .map(|a| a.len())
                        .unwrap_or(0);
                    (
                        StatusCode::CREATED,
                        Json(json!({
                            "added": { "movies": movies, "shows": shows, "episodes": 0 },
                            "not_found": { "movies": [], "shows": [] }
                        })),
                    )
                        .into_response()
                },
            ),
        )
        .route(
            "/sync/collection/movies",
            get(
                |State(st): State<Arc<MockUpstreamState>>,
                 Query(q): Query<HashMap<String, String>>,
                 headers: HeaderMap| async move {
                    st.record("/sync/collection/movies", &q, &headers, Value::Null);
                    if !st.check_bearer(&headers) {
                        return StatusCode::UNAUTHORIZED.into_response();
                    }
                    (
                        StatusCode::OK,
                        [("X-Pagination-Page-Count", "1")],
                        Json(json!([])),
                    )
                        .into_response()
                },
            ),
        )
        .route(
            "/sync/collection/shows",
            get(
                |State(st): State<Arc<MockUpstreamState>>,
                 Query(q): Query<HashMap<String, String>>,
                 headers: HeaderMap| async move {
                    st.record("/sync/collection/shows", &q, &headers, Value::Null);
                    if !st.check_bearer(&headers) {
                        return StatusCode::UNAUTHORIZED.into_response();
                    }
                    (
                        StatusCode::OK,
                        [("X-Pagination-Page-Count", "1")],
                        Json(json!([])),
                    )
                        .into_response()
                },
            ),
        )
        .route(
            "/sync/last_activities",
            get(
                |State(st): State<Arc<MockUpstreamState>>,
                 Query(q): Query<HashMap<String, String>>,
                 headers: HeaderMap| async move {
                    st.record("/sync/last_activities", &q, &headers, Value::Null);
                    if !st.check_bearer(&headers) {
                        return StatusCode::UNAUTHORIZED.into_response();
                    }
                    Json(st.last_activities.lock().unwrap().clone()).into_response()
                },
            ),
        )
        .route(
            "/sync/watched/movies",
            get(
                |State(st): State<Arc<MockUpstreamState>>,
                 Query(q): Query<HashMap<String, String>>,
                 headers: HeaderMap| async move {
                    st.record("/sync/watched/movies", &q, &headers, Value::Null);
                    if !st.check_bearer(&headers) {
                        return StatusCode::UNAUTHORIZED.into_response();
                    }
                    let page = st.movie_pages.lock().unwrap().pop_front();
                    if let Some((status, headers, movies)) = page {
                        return (status, headers, Json(movies)).into_response();
                    }
                    let etag = format!("W/\"movies-v{}\"", st.etag_version.load(Ordering::SeqCst));
                    if headers
                        .get("if-none-match")
                        .and_then(|v| v.to_str().ok())
                        == Some(etag.as_str())
                    {
                        return (
                            StatusCode::NOT_MODIFIED,
                            [("X-Pagination-Page-Count", "1")],
                        )
                            .into_response();
                    }
                    let data = st.watched_movies.lock().unwrap().clone();
                    (
                        StatusCode::OK,
                        [
                            ("ETag", etag.as_str()),
                            ("X-Pagination-Page-Count", "1"),
                        ],
                        Json(data),
                    )
                        .into_response()
                },
            ),
        )
        .route(
            "/sync/watched/shows",
            get(
                |State(st): State<Arc<MockUpstreamState>>,
                 Query(q): Query<HashMap<String, String>>,
                 headers: HeaderMap| async move {
                    st.record("/sync/watched/shows", &q, &headers, Value::Null);
                    if !st.check_bearer(&headers) {
                        return StatusCode::UNAUTHORIZED.into_response();
                    }
                    let page: u32 = q
                        .get("page")
                        .and_then(|p| p.parse().ok())
                        .unwrap_or(1);
                    let p2 = st.watched_shows_page2.lock().unwrap().clone();
                    let total_pages = if p2.is_empty() { "1" } else { "2" };
                    if page == 2 && st.trakt_shows_fail_page2.load(Ordering::SeqCst) {
                        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
                    }
                    let mut items = if page == 2 {
                        p2
                    } else {
                        st.watched_shows_page1.lock().unwrap().clone()
                    };
                    if st.trakt_shows_missing_seasons.load(Ordering::SeqCst) {
                        for entry in &mut items {
                            if let Some(obj) = entry.as_object_mut() {
                                obj.remove("seasons");
                            }
                        }
                    }
                    let etag = format!(
                        "W/\"shows-p{page}-v{}\"",
                        st.etag_version.load(Ordering::SeqCst)
                    );
                    if headers
                        .get("if-none-match")
                        .and_then(|v| v.to_str().ok())
                        == Some(etag.as_str())
                    {
                        return (
                            StatusCode::NOT_MODIFIED,
                            [("X-Pagination-Page-Count", total_pages)],
                        )
                            .into_response();
                    }
                    (
                        StatusCode::OK,
                        [
                            ("ETag", etag.as_str()),
                            ("X-Pagination-Page-Count", total_pages),
                        ],
                        Json(items),
                    )
                        .into_response()
                },
            ),
        )
        .route(
            "/sync/playback/{kind}",
            get(
                |State(st): State<Arc<MockUpstreamState>>,
                 axum::extract::Path(kind): axum::extract::Path<String>,
                 Query(q): Query<HashMap<String, String>>,
                 headers: HeaderMap| async move {
                    let path = format!("/sync/playback/{kind}");
                    st.record(&path, &q, &headers, Value::Null);
                    if !st.check_bearer(&headers) {
                        return StatusCode::UNAUTHORIZED.into_response();
                    }
                    let items = if kind == "movies" {
                        st.playback_movies.lock().unwrap().clone()
                    } else {
                        st.playback_episodes.lock().unwrap().clone()
                    };
                    (
                        StatusCode::OK,
                        [("X-Pagination-Page-Count", "1")],
                        Json(items),
                    )
                        .into_response()
                },
            ),
        )
        .with_state(state);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}")
}

async fn insert_test_movie(
    pool: &PgPool,
    library_id: i64,
    name: &str,
    year: i32,
    tmdb: u64,
    runtime_ticks: i64,
) -> i64 {
    let data_key = format!("movie:tmdb:{tmdb}");
    let provider_ids = json!({ "Tmdb": tmdb.to_string() });
    let entity_id: i64 = sqlx::query_scalar(
        r#"INSERT INTO media_entities
             (library_id, name, type, production_year, provider_ids, user_data_key)
           VALUES ($1, $2, 'Movie', $3, $4, $5)
           RETURNING id"#,
    )
    .bind(library_id)
    .bind(name)
    .bind(year)
    .bind(&provider_ids)
    .bind(&data_key)
    .fetch_one(pool)
    .await
    .unwrap();

    let presentation_id: i64 = sqlx::query_scalar(
        r#"INSERT INTO media_presentations (entity_id, library_id)
           VALUES ($1, $2)
           RETURNING id"#,
    )
    .bind(entity_id)
    .bind(library_id)
    .fetch_one(pool)
    .await
    .unwrap();

    let version_id: i64 = sqlx::query_scalar(
        r#"INSERT INTO media_versions
             (entity_id, presentation_id, library_id, path, run_time_ticks)
           VALUES ($1, $2, $3, $4, $5)
           RETURNING id"#,
    )
    .bind(entity_id)
    .bind(presentation_id)
    .bind(library_id)
    .bind(format!("/media/{name}-ent-{entity_id}.mkv"))
    .bind(runtime_ticks)
    .fetch_one(pool)
    .await
    .unwrap();

    sqlx::query("UPDATE media_entities SET primary_version_id = $2 WHERE id = $1")
        .bind(entity_id)
        .bind(version_id)
        .execute(pool)
        .await
        .unwrap();

    version_id
}

async fn build_scrobble_test_app() -> (
    TestApp,
    PgPool,
    Arc<MockUpstreamState>,
    Arc<MockUpstreamState>,
) {
    build_scrobble_test_app_with_debounce(None).await
}

async fn build_scrobble_test_app_with_debounce(
    library_sync_debounce: Option<Duration>,
) -> (
    TestApp,
    PgPool,
    Arc<MockUpstreamState>,
    Arc<MockUpstreamState>,
) {
    let trakt_mock = MockUpstreamState::new("trakt-access-1", "trakt-refresh-1");
    let ducklog_mock = MockUpstreamState::new("ducklog-access-1", "ducklog-refresh-1");
    let trakt_url = spawn_mock_upstream("trakt", Arc::clone(&trakt_mock)).await;
    let ducklog_url = spawn_mock_upstream("ducklog", Arc::clone(&ducklog_mock)).await;

    let mut overrides = ScrobbleRuntimeOverrides {
        endpoints: HashMap::new(),
        write_spacing: Some(Duration::from_millis(10)),
        device_code_spacing: Some(Duration::from_millis(10)),
        library_sync_debounce,
    };
    overrides.endpoints.insert(
        ScrobbleProvider::Trakt,
        ScrobbleEndpointOverride {
            api_base_url: trakt_url.clone(),
            auth_base_url: trakt_url,
            client_id: Some(TEST_TRAKT_CLIENT_ID.into()),
        },
    );
    overrides.endpoints.insert(
        ScrobbleProvider::DuckLog,
        ScrobbleEndpointOverride {
            api_base_url: ducklog_url.clone(),
            auth_base_url: ducklog_url,
            client_id: Some(TEST_DUCKLOG_CLIENT_ID.into()),
        },
    );

    let app = TestApp::spawn_with_scrobble(overrides).await;
    let pool = test_pool().await;
    (app, pool, trakt_mock, ducklog_mock)
}

#[tokio::test]
#[ignore]
async fn test_scrobble_device_oauth_authz_and_disconnect() {
    let (app, pool, _trakt_mock, ducklog_mock) = build_scrobble_test_app().await;
    let suffix = Uuid::new_v4().simple().to_string();
    let (admin_id, admin_token, _) = app
        .create_and_login_user(&pool, &format!("sc_admin_{suffix}"), true)
        .await;
    let (_user_id, user_token, _) = app
        .create_and_login_user(&pool, &format!("sc_user_{suffix}"), false)
        .await;

    // 1. API Keys (both unowned and user-owned) MUST be rejected with 403.
    let unowned_key = format!("apikey-unowned-{suffix}");
    emby_db::repo::api_keys::insert(&pool, &unowned_key, "ServiceKey", "1.0", "", 0, "", "")
        .await
        .unwrap();
    let resp = app
        .get_auth("/Linlang/Scrobble/ducklog/Status", &unowned_key)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    let owned_key = format!("apikey-owned-{suffix}");
    sqlx::query(
        r#"INSERT INTO api_keys (key, name, user_id, app_version, ip_address)
           VALUES ($1, 'UserApiKey', $2, '1.0', '')"#,
    )
    .bind(&owned_key)
    .bind(admin_id)
    .execute(&pool)
    .await
    .unwrap();
    let resp = app
        .get_auth("/Linlang/Scrobble/ducklog/Status", &owned_key)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // 2. Regular user connects their own DuckLog account via Device Code flow.
    *ducklog_mock.device_poll_mode.lock().unwrap() = "slow_down".into();
    let start_resp = app
        .post("/Linlang/Scrobble/ducklog/DeviceCode")
        .header("X-Emby-Authorization", emby_auth_header(&user_token))
        .send()
        .await
        .unwrap();
    assert_eq!(start_resp.status(), StatusCode::OK);
    let started: Value = start_resp.json().await.unwrap();
    assert_eq!(started["UserCode"], "ABCD2345");
    assert!(
        started["ActivateUrl"]
            .as_str()
            .unwrap()
            .ends_with("/activate?code=ABCD2345"),
        "DuckLog activate URL must auto-prefill code"
    );
    assert!(
        started.get("DeviceCode").is_none(),
        "raw device_code must stay server-side"
    );

    // Immediate poll before interval must be throttled server-side (0 upstream /oauth/device/token calls).
    let early_poll = app
        .post("/Linlang/Scrobble/ducklog/DevicePoll")
        .header("X-Emby-Authorization", emby_auth_header(&user_token))
        .send()
        .await
        .unwrap();
    assert_eq!(early_poll.status(), StatusCode::OK);
    assert_eq!(
        early_poll.json::<Value>().await.unwrap()["Status"],
        "pending"
    );
    assert!(
        !ducklog_mock
            .calls_snapshot()
            .iter()
            .any(|c| c.path == "/oauth/device/token")
    );

    // Wait past initial 1s interval -> upstream returns 429 slow_down -> interval bumps to >=6s.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let slow_poll: Value = app
        .post("/Linlang/Scrobble/ducklog/DevicePoll")
        .header("X-Emby-Authorization", emby_auth_header(&user_token))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(slow_poll["Status"], "pending");
    assert!(slow_poll["Interval"].as_u64().unwrap() >= 6);

    // Re-start clean flow and complete authorization.
    *ducklog_mock.device_poll_mode.lock().unwrap() = "ok".into();
    tokio::time::sleep(Duration::from_millis(100)).await;
    // Disconnect clears pending flow cleanly, then initiate fresh flow.
    let _ = app
        .post("/Linlang/Scrobble/ducklog/Disconnect")
        .header("X-Emby-Authorization", emby_auth_header(&user_token))
        .send()
        .await
        .unwrap();
    let _ = app
        .post("/Linlang/Scrobble/ducklog/DeviceCode")
        .header("X-Emby-Authorization", emby_auth_header(&user_token))
        .send()
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let ok_poll: Value = app
        .post("/Linlang/Scrobble/ducklog/DevicePoll")
        .header("X-Emby-Authorization", emby_auth_header(&user_token))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(ok_poll["Status"], "authorized");
    assert_eq!(ok_poll["RemoteUsername"], "remote-ducklog-user");

    // 4. Status reflects connected state and NEVER leaks tokens or client_id.
    let status_text = app
        .get_auth("/Linlang/Scrobble/ducklog/Status", &user_token)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(!status_text.contains("ducklog-access-1"));
    assert!(!status_text.contains("ducklog-refresh-1"));
    assert!(!status_text.contains(TEST_DUCKLOG_CLIENT_ID));
    let status: Value = serde_json::from_str(&status_text).unwrap();
    assert_eq!(status["Configured"], true);
    assert_eq!(status["Connected"], true);
    assert_eq!(status["SupportsCollection"], false);

    // 5. Accounts are strictly scoped to the logged-in user (admin sees their own disconnected state).
    let admin_view: Value = app
        .get_auth("/Linlang/Scrobble/ducklog/Status", &admin_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(admin_view["Connected"], false);

    // 6. Regular user disconnects their own account and revokes upstream token.
    let disc = app
        .post("/Linlang/Scrobble/ducklog/Disconnect")
        .header("X-Emby-Authorization", emby_auth_header(&user_token))
        .send()
        .await
        .unwrap();
    assert_eq!(disc.status(), StatusCode::NO_CONTENT);
    assert!(
        ducklog_mock
            .calls_snapshot()
            .iter()
            .any(|c| c.path == "/oauth/revoke")
    );
}

#[tokio::test]
#[ignore]
async fn test_scrobble_realtime_dual_provider_batch_and_exclusions() {
    let (app, pool, trakt_mock, ducklog_mock) = build_scrobble_test_app().await;
    let suffix = Uuid::new_v4().simple().to_string();
    let (user_id, token, _) = app
        .create_and_login_user(&pool, &format!("sc_rt_{suffix}"), false)
        .await;

    let lib_main = insert_test_library(&pool, &format!("Movies-{suffix}"), "movies").await;
    let lib_excl = insert_test_library(&pool, &format!("Excluded-{suffix}"), "movies").await;
    let movie_id =
        insert_test_movie(&pool, lib_main, "The Matrix", 1999, 603, 81_600_000_000).await;
    let excl_movie_id = insert_test_movie(
        &pool,
        lib_excl,
        "Secret Home Video",
        2024,
        999001,
        10_000_000_000,
    )
    .await;
    let (series_id, eps) = insert_test_series_and_episodes(
        &pool,
        lib_main,
        "Breaking Bad",
        1396,
        30_000_000_000,
        &[(1, 1, "Pilot"), (1, 2, "Cat's in the Bag")],
    )
    .await;

    // Bind BOTH Trakt and DuckLog for this user.
    for provider in ["trakt", "ducklog"] {
        app.post(&format!("/Linlang/Scrobble/{provider}/DeviceCode"))
            .header("X-Emby-Authorization", emby_auth_header(&token))
            .send()
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(1100)).await;
        let poll: Value = app
            .post(&format!("/Linlang/Scrobble/{provider}/DevicePoll"))
            .header("X-Emby-Authorization", emby_auth_header(&token))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(poll["Status"], "authorized");

        // Passing a Movie ID (non-library resource) in ExcludedLibraryIds MUST return 400.
        let bad_excl = app
            .post(&format!("/Linlang/Scrobble/{provider}/Options"))
            .header("X-Emby-Authorization", emby_auth_header(&token))
            .json(&json!({
                "Enabled": true,
                "ScrobbleEnabled": true,
                "SyncManualPlaystate": true,
                "SyncFavorites": true,
                "SyncCollection": true,
                "ImportWatchedEnabled": true,
                "ImportPlaybackProgress": true,
                "SkipUnwatchedImport": true,
                "ExcludedLibraryIds": [movie_id.to_string()]
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(
            bad_excl.status(),
            StatusCode::BAD_REQUEST,
            "Movie ID must be rejected in Scrobble ExcludedLibraryIds"
        );

        // Enable favorites sync and exclude `lib_excl` using numeric library ID.
        let opt = app
            .post(&format!("/Linlang/Scrobble/{provider}/Options"))
            .header("X-Emby-Authorization", emby_auth_header(&token))
            .json(&json!({
                "Enabled": true,
                "ScrobbleEnabled": true,
                "SyncManualPlaystate": true,
                "SyncFavorites": true,
                "SyncCollection": true,
                "ImportWatchedEnabled": true,
                "ImportPlaybackProgress": true,
                "SkipUnwatchedImport": true,
                "ExcludedLibraryIds": [lib_excl.to_string()]
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(opt.status(), StatusCode::NO_CONTENT);
    }

    // Play movie: Start -> Pause -> Unpause -> Stop (409 on DuckLog treated idempotently).
    ducklog_mock.scrobble_stop_409.store(true, Ordering::SeqCst);
    for (path, payload) in [
        (
            "/Sessions/Playing",
            json!({ "ItemId": movie_id.to_string(), "PositionTicks": 0, "PlaySessionId": "p1" }),
        ),
        (
            "/Sessions/Playing/Progress",
            json!({ "ItemId": movie_id.to_string(), "PositionTicks": 40_800_000_000i64, "IsPaused": true, "PlaySessionId": "p1" }),
        ),
        (
            "/Sessions/Playing/Progress",
            json!({ "ItemId": movie_id.to_string(), "PositionTicks": 41_000_000_000i64, "IsPaused": false, "PlaySessionId": "p1" }),
        ),
        (
            "/Sessions/Playing/Stopped",
            json!({ "ItemId": movie_id.to_string(), "PositionTicks": 80_000_000_000i64, "PlaySessionId": "p1" }),
        ),
    ] {
        let r = app
            .post(path)
            .header("X-Emby-Authorization", emby_auth_header(&token))
            .json(&payload)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::NO_CONTENT);
        // Allow each distinct transition to dispatch before the next arrives so
        // same-session pause/unpause coalescing does not collapse the test steps.
        tokio::time::sleep(Duration::from_millis(80)).await;
    }

    // Play excluded movie -> must produce ZERO calls for TMDB 999001.
    let r = app
        .post("/Sessions/Playing")
        .header("X-Emby-Authorization", emby_auth_header(&token))
        .json(&json!({ "ItemId": excl_movie_id.to_string(), "PositionTicks": 0, "PlaySessionId": "p2" }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::NO_CONTENT);

    // Mark whole Series played -> must batch both episodes into ONE `/sync/history` call.
    let r = app
        .post(&format!("/Users/{user_id}/PlayedItems/{series_id}"))
        .header("X-Emby-Authorization", emby_auth_header(&token))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);

    // Favorite Movie (synced) & Favorite Episode (skipped).
    let r = app
        .post(&format!("/Users/{user_id}/FavoriteItems/{movie_id}"))
        .header("X-Emby-Authorization", emby_auth_header(&token))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let r = app
        .post(&format!("/Users/{user_id}/FavoriteItems/{}", eps[0]))
        .header("X-Emby-Authorization", emby_auth_header(&token))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);

    // Allow async dispatcher to drain.
    tokio::time::sleep(Duration::from_millis(600)).await;

    for (label, mock, expected_key) in [
        ("trakt", &trakt_mock, TEST_TRAKT_CLIENT_ID),
        ("ducklog", &ducklog_mock, TEST_DUCKLOG_CLIENT_ID),
    ] {
        let calls = mock.calls_snapshot();
        let scrobble_paths: Vec<&str> = calls
            .iter()
            .filter(|c| c.path.starts_with("/scrobble/"))
            .map(|c| c.path.as_str())
            .collect();
        assert_eq!(
            scrobble_paths,
            vec![
                "/scrobble/start",
                "/scrobble/pause",
                "/scrobble/start",
                "/scrobble/stop"
            ],
            "{label} must receive ordered scrobble transitions"
        );
        for c in calls.iter().filter(|c| c.path.starts_with("/scrobble/")) {
            assert_eq!(c.api_key, expected_key);
            assert_eq!(c.api_version, "2");
            assert!(c.auth.starts_with("Bearer "));
            assert_eq!(c.body["movie"]["ids"]["tmdb"], 603);
            assert!(c.body["movie"]["ids"].get("trakt").is_none());
        }
        assert!(
            !calls.iter().any(|c| c.body.to_string().contains("999001")),
            "{label} must skip excluded library media"
        );

        let history_calls: Vec<&RecordedCall> =
            calls.iter().filter(|c| c.path == "/sync/history").collect();
        assert_eq!(
            history_calls.len(),
            1,
            "{label} must batch whole series into 1 /sync/history call"
        );
        assert_eq!(
            history_calls[0].body["shows"][0]["seasons"][0]["episodes"]
                .as_array()
                .unwrap()
                .len(),
            2
        );

        let fav_calls: Vec<&RecordedCall> = calls
            .iter()
            .filter(|c| c.path == "/sync/favorites")
            .collect();
        assert_eq!(
            fav_calls.len(),
            1,
            "{label} must sync movie favorite and skip episode favorite"
        );
        assert_eq!(fav_calls[0].body["movies"][0]["ids"]["tmdb"], 603);
    }

    // Verify DuckLog logged 409 stop as benign success.
    let logs: Vec<Value> = app
        .get_auth("/Linlang/Scrobble/ducklog/Logs", &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let stop_log = logs
        .iter()
        .find(|l| l["Action"] == "scrobble.stop")
        .expect("stop log entry");
    assert_eq!(stop_log["Success"], true);
}

#[tokio::test]
#[ignore]
async fn test_scrobble_sync_pagination_resume_protection_and_token_refresh() {
    let (app, pool, trakt_mock, ducklog_mock) = build_scrobble_test_app().await;
    let suffix = Uuid::new_v4().simple().to_string();
    let (user_id, token, _) = app
        .create_and_login_user(&pool, &format!("sc_sync_{suffix}"), false)
        .await;

    let lib_id = insert_test_library(&pool, &format!("SyncLib-{suffix}"), "movies").await;
    let rewatch_movie_id =
        insert_test_movie(&pool, lib_id, "Inception", 2010, 27205, 88_800_000_000).await;
    let paused_movie_id =
        insert_test_movie(&pool, lib_id, "Interstellar", 2014, 157336, 100_000_000_000).await;
    let local_only_movie_id =
        insert_test_movie(&pool, lib_id, "Dune", 2021, 438631, 90_000_000_000).await;
    let (_, eps) = insert_test_series_and_episodes(
        &pool,
        lib_id,
        "Sherlock",
        19885,
        30_000_000_000,
        &[(0, 1, "Special Episode"), (1, 1, "A Study in Pink")],
    )
    .await;

    // Local user already rewatched Inception today to 40% (newer than last year's remote watch!)
    emby_db::repo::playstate::record_playback_progress(
        &pool,
        user_id,
        rewatch_movie_id,
        35_520_000_000,
        Some(88_800_000_000),
        Some(false),
        Utc::now(),
    )
    .await
    .unwrap();
    // Local user already watched Dune locally (not yet on remote) for Push Export diff.
    emby_db::repo::playstate::mark_played(&pool, user_id, local_only_movie_id, Utc::now())
        .await
        .unwrap();

    // Populate Trakt mock:
    // - Inception watched a year ago
    // - Interstellar paused at 55% right now
    // - Sherlock S00E01 on page 1, S01E01 on page 2 (tests multi-page + extended=progress + Specials)
    let one_year_ago = (Utc::now() - ChronoDuration::days(365)).to_rfc3339();
    let recent_pause = (Utc::now() + ChronoDuration::seconds(5)).to_rfc3339();
    *trakt_mock.watched_movies.lock().unwrap() = vec![json!({
        "plays": 1,
        "last_watched_at": one_year_ago,
        "movie": { "ids": { "tmdb": 27205 } }
    })];
    *trakt_mock.playback_movies.lock().unwrap() = vec![json!({
        "progress": 55.0,
        "paused_at": recent_pause,
        "movie": { "ids": { "tmdb": 157336 } }
    })];
    *trakt_mock.watched_shows_page1.lock().unwrap() = vec![json!({
        "show": { "ids": { "tmdb": 19885 } },
        "seasons": [{
            "number": 0,
            "episodes": [{ "number": 1, "plays": 1, "last_watched_at": one_year_ago }]
        }]
    })];
    *trakt_mock.watched_shows_page2.lock().unwrap() = vec![json!({
        "show": { "ids": { "tmdb": 19885 } },
        "seasons": [{
            "number": 1,
            "episodes": [{ "number": 1, "plays": 1, "last_watched_at": one_year_ago }]
        }]
    })];

    // Connect Trakt & DuckLog directly via repo + reload via Options.
    let far_future = Utc::now() + ChronoDuration::hours(12);
    emby_db::repo::scrobble::upsert_tokens(
        &pool,
        user_id,
        "trakt",
        Some("remote-trakt-user"),
        "stale-unexpired-token", // forces 401 refresh even though expires_at is 12h away!
        "trakt-refresh-1",
        far_future,
    )
    .await
    .unwrap();
    emby_db::repo::scrobble::upsert_tokens(
        &pool,
        user_id,
        "ducklog",
        Some("remote-ducklog-user"),
        "ducklog-access-1",
        "ducklog-refresh-1",
        far_future,
    )
    .await
    .unwrap();

    // 1. Trakt Pull Import: must auto-refresh unexpired 401 token, paginate with extended=progress,
    //    preserve newer 40% local rewatch on Inception, import S00E01 + S01E01, and import 55% resume on Interstellar.
    let import_resp = app
        .post("/Linlang/Scrobble/trakt/Sync/Import")
        .header("X-Emby-Authorization", emby_auth_header(&token))
        .send()
        .await
        .unwrap();
    assert_eq!(import_resp.status(), StatusCode::OK);
    let report: Value = import_resp.json().await.unwrap();
    assert_eq!(report["SkippedUnchanged"], false);
    assert_eq!(report["MoviesMarked"], 1);
    assert_eq!(report["EpisodesMarked"], 2);
    assert_eq!(report["ProgressUpdated"], 1);

    // Verify token was rotated in DB after unexpired 401.
    let acc_after = emby_db::repo::scrobble::get(&pool, user_id, "trakt")
        .await
        .unwrap()
        .unwrap();
    assert!(acc_after.access_token.starts_with("rotated-access-"));
    assert!(acc_after.refresh_token.starts_with("rotated-refresh-"));

    // Verify Trakt `/sync/watched/shows` passed `extended=progress` across BOTH pages.
    let trakt_show_calls: Vec<RecordedCall> = trakt_mock
        .calls_snapshot()
        .into_iter()
        .filter(|c| c.path == "/sync/watched/shows")
        .collect();
    assert!(
        trakt_show_calls
            .iter()
            .any(|c| c.query.contains("extended=progress") && c.query.contains("page=1"))
    );
    assert!(
        trakt_show_calls
            .iter()
            .any(|c| c.query.contains("extended=progress") && c.query.contains("page=2"))
    );

    // Verify Inception kept its newer 40% local rewatch position AND stayed
    // unplayed so it remains visible in Emby Continue Watching!
    let inception_ud = emby_db::repo::playstate::get(&pool, user_id, rewatch_movie_id)
        .await
        .unwrap()
        .unwrap();
    assert!(
        !inception_ud.played,
        "older remote watch must NOT mark newer local rewatch as played"
    );
    assert_eq!(
        inception_ud.playback_position_ticks, 35_520_000_000,
        "older remote watch must NOT wipe newer local rewatch resume"
    );

    // Verify BOTH Interstellar (55% remote resume) and Inception (40% local rewatch)
    // appear in Emby `/Users/{uid}/Items/Resume`!
    let resume_resp: Value = app
        .get_auth(&format!("/Users/{user_id}/Items/Resume"), &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let resume_items = resume_resp["Items"].as_array().unwrap();
    assert!(
        resume_items.iter().any(|i| i["Name"] == "Interstellar"),
        "imported remote resume must appear in Continue Watching"
    );
    assert!(
        resume_items.iter().any(|i| i["Name"] == "Inception"),
        "newer local rewatch must remain in Continue Watching after older remote import"
    );
    let paused_ud = emby_db::repo::playstate::get(&pool, user_id, paused_movie_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(paused_ud.playback_position_ticks, 55_000_000_000);

    // Verify Specials S00E01 & S01E01 are marked played.
    assert!(
        emby_db::repo::playstate::get(&pool, user_id, eps[0])
            .await
            .unwrap()
            .unwrap()
            .played
    );
    assert!(
        emby_db::repo::playstate::get(&pool, user_id, eps[1])
            .await
            .unwrap()
            .unwrap()
            .played
    );

    // 2. Second Pull with unchanged `last_activities` -> SkippedUnchanged = true.
    let second_import: Value = app
        .post("/Linlang/Scrobble/trakt/Sync/Import")
        .header("X-Emby-Authorization", emby_auth_header(&token))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(second_import["SkippedUnchanged"], true);

    // 3. ForceFull=true omits If-None-Match so a newly added movie still matches!
    let new_movie_id =
        insert_test_movie(&pool, lib_id, "Inception Copy", 2010, 27205, 88_800_000_000).await;
    let _ = new_movie_id;
    let force_import: Value = app
        .post("/Linlang/Scrobble/trakt/Sync/Import?ForceFull=true")
        .header("X-Emby-Authorization", emby_auth_header(&token))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(force_import["SkippedUnchanged"], false);
    assert!(
        trakt_mock
            .calls_snapshot()
            .last()
            .is_some_and(|c| c.if_none_match.is_none()),
        "ForceFull must omit If-None-Match"
    );

    // 4. Push Export on Trakt (with Collection enabled) vs DuckLog (NEVER calls /sync/collection).
    app.post("/Linlang/Scrobble/trakt/Options")
        .header("X-Emby-Authorization", emby_auth_header(&token))
        .json(&json!({
            "Enabled": true,
            "ScrobbleEnabled": true,
            "SyncManualPlaystate": true,
            "SyncFavorites": false,
            "SyncCollection": true,
            "ImportWatchedEnabled": true,
            "ImportPlaybackProgress": true,
            "SkipUnwatchedImport": true,
            "ExcludedLibraryIds": []
        }))
        .send()
        .await
        .unwrap();
    let trakt_export: Value = app
        .post("/Linlang/Scrobble/trakt/Sync/Export")
        .header("X-Emby-Authorization", emby_auth_header(&token))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        trakt_export["MoviesExported"], 1,
        "only Dune missing remotely"
    );
    assert!(trakt_export["CollectionExported"].as_u64().unwrap() >= 1);

    let ducklog_export: Value = app
        .post("/Linlang/Scrobble/ducklog/Sync/Export")
        .header("X-Emby-Authorization", emby_auth_header(&token))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(ducklog_export["MoviesExported"].as_u64().unwrap() >= 1);
    assert_eq!(ducklog_export["CollectionExported"], 0);
    assert!(
        !ducklog_mock
            .calls_snapshot()
            .iter()
            .any(|c| c.path.starts_with("/sync/collection")),
        "DuckLog must NEVER request /sync/collection"
    );

    // 5. Incomplete snapshot protection: when SkipUnwatchedImport=false and
    //    seasons are missing or page 2 fails, local watched episodes MUST NOT be unmarked!
    app.post("/Linlang/Scrobble/trakt/Options")
        .header("X-Emby-Authorization", emby_auth_header(&token))
        .json(&json!({
            "Enabled": true,
            "ScrobbleEnabled": true,
            "SyncManualPlaystate": true,
            "SyncFavorites": false,
            "SyncCollection": true,
            "ImportWatchedEnabled": true,
            "ImportPlaybackProgress": true,
            "SkipUnwatchedImport": false,
            "ExcludedLibraryIds": []
        }))
        .send()
        .await
        .unwrap();
    let before_failure = scrobble::get(&pool, user_id, "trakt")
        .await
        .unwrap()
        .unwrap();
    assert!(!before_failure.skip_unwatched_import);
    assert_eq!(before_failure.last_activities, json!({}));
    assert_eq!(before_failure.last_etags, json!({}));
    trakt_mock
        .trakt_shows_missing_seasons
        .store(true, Ordering::SeqCst);
    let fail_resp = app
        .post("/Linlang/Scrobble/trakt/Sync/Import?ForceFull=true")
        .header("X-Emby-Authorization", emby_auth_header(&token))
        .send()
        .await
        .unwrap();
    assert_eq!(fail_resp.status(), StatusCode::BAD_GATEWAY);
    assert!(
        emby_db::repo::playstate::get(&pool, user_id, eps[0])
            .await
            .unwrap()
            .unwrap()
            .played,
        "missing seasons must never unmark local episodes"
    );
    trakt_mock
        .trakt_shows_missing_seasons
        .store(false, Ordering::SeqCst);

    trakt_mock
        .trakt_shows_fail_page2
        .store(true, Ordering::SeqCst);
    let fail_p2 = app
        .post("/Linlang/Scrobble/trakt/Sync/Import?ForceFull=true")
        .header("X-Emby-Authorization", emby_auth_header(&token))
        .send()
        .await
        .unwrap();
    assert_eq!(fail_p2.status(), StatusCode::BAD_GATEWAY);
    assert!(
        emby_db::repo::playstate::get(&pool, user_id, eps[1])
            .await
            .unwrap()
            .unwrap()
            .played,
        "page 2 failure must never unmark local episodes"
    );
    assert!(
        emby_db::repo::playstate::get(&pool, user_id, local_only_movie_id)
            .await
            .unwrap()
            .unwrap()
            .played,
        "shows failure must also defer movie unmarking so partial sync never clears local movies"
    );
    trakt_mock
        .trakt_shows_fail_page2
        .store(false, Ordering::SeqCst);

    let after_failure = scrobble::get(&pool, user_id, "trakt")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        after_failure.last_activities,
        before_failure.last_activities
    );
    assert_eq!(after_failure.last_etags, before_failure.last_etags);
    let retry = app
        .post("/Linlang/Scrobble/trakt/Sync/Import")
        .header("X-Emby-Authorization", emby_auth_header(&token))
        .send()
        .await
        .unwrap();
    assert_eq!(retry.status(), StatusCode::OK);
    let retried_movie = emby_db::repo::playstate::get(&pool, user_id, local_only_movie_id)
        .await
        .unwrap()
        .unwrap();
    assert!(!retried_movie.played);
    let after_retry = scrobble::get(&pool, user_id, "trakt")
        .await
        .unwrap()
        .unwrap();
    assert!(after_retry.last_activities["movies"]["watched_at"].is_string());
    assert!(after_retry.last_etags["/sync/watched/movies?page=1&limit=100"].is_string());

    // 6. Upstream invalid_grant on refresh disables account and NEVER leaks HTTP 401 to WebUI.
    *ducklog_mock.valid_access_token.lock().unwrap() = "something-else".into();
    ducklog_mock
        .refresh_invalid_grant
        .store(true, Ordering::SeqCst);
    let auth_fail_resp = app
        .post("/Linlang/Scrobble/ducklog/Sync/Export")
        .header("X-Emby-Authorization", emby_auth_header(&token))
        .send()
        .await
        .unwrap();
    assert_ne!(
        auth_fail_resp.status(),
        StatusCode::UNAUTHORIZED,
        "upstream auth error must NEVER return HTTP 401 to browser"
    );
    assert_eq!(auth_fail_resp.status(), StatusCode::CONFLICT);
    let disabled_acc = emby_db::repo::scrobble::get(&pool, user_id, "ducklog")
        .await
        .unwrap()
        .unwrap();
    assert!(
        !disabled_acc.enabled,
        "invalid_grant must auto-disable account"
    );
    assert!(disabled_acc.last_error.is_some());
}

#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_scrobble_import_protects_manual_unplayed_advances_force_full_cursor_and_rejects_bad_progress()
 {
    let (app, pool, trakt_mock, _ducklog_mock) = build_scrobble_test_app().await;
    let suffix = Uuid::new_v4().simple().to_string();
    let (user_id, token, _) = app
        .create_and_login_user(&pool, &format!("sc_prot_{suffix}"), false)
        .await;
    let (_other_user_id, other_token, _) = app
        .create_and_login_user(&pool, &format!("sc_other_{suffix}"), false)
        .await;
    let lib_id =
        insert_test_library(&pool, &format!("ScrobbleProtectMovies-{suffix}"), "movies").await;

    let unplayed_movie_id = insert_test_movie(
        &pool,
        lib_id,
        "Manual Unplayed Film",
        2024,
        555_101,
        100_000_000_000,
    )
    .await;
    let bad_prog_movie_id = insert_test_movie(
        &pool,
        lib_id,
        "Bad Progress Film",
        2024,
        555_102,
        100_000_000_000,
    )
    .await;

    // Bind Trakt account with fresh empty last_activities.
    emby_db::repo::scrobble::upsert_tokens(
        &pool,
        user_id,
        "trakt",
        Some("protect_user"),
        "trakt-access-1",
        "trakt-refresh-1",
        Utc::now() + ChronoDuration::hours(24),
    )
    .await
    .unwrap();

    // User manually marks `Manual Unplayed Film` played in the past, then clicks Mark Unplayed NOW.
    let older_watch = Utc::now() - ChronoDuration::hours(6);
    emby_db::repo::playstate::mark_played(&pool, user_id, unplayed_movie_id, older_watch)
        .await
        .unwrap();
    let unplay_resp = app
        .delete(&format!(
            "/Users/{}/PlayedItems/{unplayed_movie_id}",
            user_id.simple()
        ))
        .header("X-Emby-Authorization", emby_auth_header(&token))
        .send()
        .await
        .unwrap();
    assert_eq!(unplay_resp.status(), StatusCode::OK);

    // Remote Trakt still carries the older watched record (`older_watch`) AND a bogus 100% playback progress.
    let older_iso = older_watch.to_rfc3339();
    *trakt_mock.watched_movies.lock().unwrap() = vec![json!({
        "plays": 2,
        "last_watched_at": older_iso,
        "movie": {
            "title": "Manual Unplayed Film",
            "year": 2024,
            "ids": { "tmdb": 555_101 }
        }
    })];
    *trakt_mock.playback_movies.lock().unwrap() = vec![json!({
        "progress": 100.0,
        "paused_at": Utc::now().to_rfc3339(),
        "type": "movie",
        "movie": {
            "title": "Bad Progress Film",
            "year": 2024,
            "ids": { "tmdb": 555_102 }
        }
    })];
    *trakt_mock.last_activities.lock().unwrap() = json!({
        "all": "2026-08-01T10:00:00Z",
        "movies": {
            "watched_at": "2026-08-01T10:00:00Z",
            "paused_at": "2026-08-01T10:00:00Z"
        },
        "episodes": {
            "watched_at": "2026-08-01T10:00:00Z",
            "paused_at": "2026-08-01T10:00:00Z"
        }
    });

    // 1. ForceFull import MUST NOT resurrect the older remote watch over newer local Mark Unplayed,
    //    AND MUST reject the 100.0% paused progress.
    let force_res: Value = app
        .post("/Linlang/Scrobble/trakt/Sync/Import?ForceFull=true")
        .header("X-Emby-Authorization", emby_auth_header(&token))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(force_res["SkippedUnchanged"], false);

    let after_unplayed = emby_db::repo::playstate::get(&pool, user_id, unplayed_movie_id)
        .await
        .unwrap()
        .expect("unplayed user_item_data row should still exist");
    assert!(
        !after_unplayed.played,
        "older remote watch MUST NOT resurrect played=true over a newer local manual Mark Unplayed"
    );
    assert_eq!(after_unplayed.play_count, 0);
    assert_eq!(after_unplayed.last_played_date, None);

    let bad_prog_row = emby_db::repo::playstate::get(&pool, user_id, bad_prog_movie_id)
        .await
        .unwrap();
    assert!(
        bad_prog_row.is_none() || bad_prog_row.as_ref().unwrap().playback_position_ticks == 0,
        "100.0% remote paused progress must not write a past/at-EOF resume position: {bad_prog_row:?}"
    );

    // 2. Immediately following incremental import with unchanged last_activities MUST skip!
    let next_inc: Value = app
        .post("/Linlang/Scrobble/trakt/Sync/Import")
        .header("X-Emby-Authorization", emby_auth_header(&token))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        next_inc["SkippedUnchanged"], true,
        "ForceFull import must advance last_activities cursor so the next incremental import skips unchanged data"
    );

    // 3. A strictly NEWER remote watch timestamp (`now + 5min`) MUST still mark the item played again.
    let newer_watch = Utc::now() + ChronoDuration::minutes(5);
    *trakt_mock.watched_movies.lock().unwrap() = vec![json!({
        "plays": 1,
        "last_watched_at": newer_watch.to_rfc3339(),
        "movie": {
            "title": "Manual Unplayed Film",
            "year": 2024,
            "ids": { "tmdb": 555_101 }
        }
    })];
    trakt_mock.etag_version.fetch_add(1, Ordering::SeqCst);
    *trakt_mock.last_activities.lock().unwrap() = json!({
        "all": "2026-08-01T11:00:00Z",
        "movies": {
            "watched_at": "2026-08-01T11:00:00Z",
            "paused_at": "2026-08-01T10:00:00Z"
        },
        "episodes": {
            "watched_at": "2026-08-01T10:00:00Z",
            "paused_at": "2026-08-01T10:00:00Z"
        }
    });
    let newer_import: Value = app
        .post("/Linlang/Scrobble/trakt/Sync/Import")
        .header("X-Emby-Authorization", emby_auth_header(&token))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(newer_import["MoviesMarked"], 1);
    let rewatched = emby_db::repo::playstate::get(&pool, user_id, unplayed_movie_id)
        .await
        .unwrap()
        .unwrap();
    assert!(
        rewatched.played,
        "strictly newer remote watch MUST mark previously unplayed movie as played"
    );

    // 4. Per-user isolation: another logged-in user sees Connected=false and cannot touch user_id's binding.
    let other_status: Value = app
        .get_auth("/Linlang/Scrobble/trakt/Status", &other_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(other_status["Connected"], false);
    assert_eq!(
        app.post("/Linlang/Scrobble/trakt/Disconnect")
            .header("X-Emby-Authorization", emby_auth_header(&other_token))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NO_CONTENT
    );
    assert!(
        emby_db::repo::scrobble::get(&pool, user_id, "trakt")
            .await
            .unwrap()
            .is_some(),
        "another user's Disconnect must never affect user_id's scrobble account"
    );
}

struct ImportFixture {
    app: TestApp,
    pool: PgPool,
    trakt: Arc<MockUpstreamState>,
    user_id: Uuid,
    token: String,
    library_id: i64,
    binding: i64,
}

async fn bind_trakt(pool: &PgPool, user_id: Uuid) -> i64 {
    scrobble::upsert_tokens(
        pool,
        user_id,
        "trakt",
        Some("sync-test"),
        "trakt-access-1",
        "trakt-refresh-1",
        Utc::now() + ChronoDuration::hours(12),
    )
    .await
    .unwrap()
    .binding_version
}

fn reverse_import_options() -> scrobble::ScrobbleAccountOptionsUpdate {
    scrobble::ScrobbleAccountOptionsUpdate {
        enabled: true,
        scrobble_enabled: true,
        sync_manual_playstate: true,
        sync_favorites: false,
        sync_collection: false,
        import_watched_enabled: true,
        import_playback_progress: false,
        skip_unwatched_import: false,
        excluded_library_ids: Vec::new(),
    }
}

impl ImportFixture {
    async fn new() -> Self {
        let (app, pool, trakt, _) = build_scrobble_test_app().await;
        let suffix = Uuid::new_v4().simple().to_string();
        let (user_id, token, _) = app
            .create_and_login_user(&pool, &format!("sc_guard_{suffix}"), false)
            .await;
        let library_id = insert_test_library(&pool, &format!("Guard-{suffix}"), "movies").await;
        let binding = bind_trakt(&pool, user_id).await;
        Self {
            app,
            pool,
            trakt,
            user_id,
            token,
            library_id,
            binding,
        }
    }

    async fn movie(&self, tmdb: u64) -> i64 {
        insert_test_movie(
            &self.pool,
            self.library_id,
            &format!("Guard-{tmdb}"),
            2024,
            tmdb,
            100_000_000_000,
        )
        .await
    }

    async fn import(&self) -> StatusCode {
        self.app
            .post("/Linlang/Scrobble/trakt/Sync/Import")
            .header("X-Emby-Authorization", emby_auth_header(&self.token))
            .send()
            .await
            .unwrap()
            .status()
    }

    async fn enable_reverse_import(&self) {
        let updated = scrobble::update_options(
            &self.pool,
            self.user_id,
            "trakt",
            self.binding,
            &reverse_import_options(),
            true,
        )
        .await
        .unwrap();
        assert!(updated.binding_version > self.binding);
    }

    async fn playback(&self, version: i64) -> emby_db::models::UserItemDataRow {
        emby_db::repo::playstate::get(&self.pool, self.user_id, version)
            .await
            .unwrap()
            .unwrap()
    }

    async fn unmark_candidate(&self) -> RemoteUnwatchedUpdate {
        let local = scrobble::list_syncable_movies(
            &self.pool,
            self.user_id,
            &[self.library_id],
            None,
            None,
            false,
        )
        .await
        .unwrap()
        .pop()
        .unwrap();
        assert!(local.played);
        RemoteUnwatchedUpdate {
            version_id: local.version_id,
            expected_user_data_key: local.data_key,
            observed_updated_at: local.playback_position_updated_at,
            observed_last_played_at: local.last_played_date,
        }
    }
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn scrobble_write_waits_for_user_deletion_before_locking_binding() {
    let pool = crate::common::test_pool_with_size(2).await;
    let name = format!("sc_delete_{}", Uuid::new_v4().simple());
    let user = emby_db::repo::users::insert(&pool, &name, "", &json!({}), &json!({}))
        .await
        .unwrap();
    let binding = bind_trakt(&pool, user).await;
    let library = insert_test_library(&pool, &name, "movies").await;
    let tmdb = crate::common::unique_tmdb_id();
    let updates = [RemoteWatchedUpdate {
        version_id: insert_test_movie(&pool, library, &name, 2024, tmdb, 100_000_000_000).await,
        expected_user_data_key: format!("movie:tmdb:{tmdb}"),
        watched_at: Some(Utc::now()),
        plays: 1,
    }];

    let mut deletion = pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM users WHERE id = $1 FOR UPDATE")
        .bind(user)
        .fetch_one(&mut *deletion)
        .await
        .unwrap();
    // The only other connection is the one the remote write will use.
    let writer_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&pool)
        .await
        .unwrap();
    let delete = async {
        loop {
            let waiting: bool =
                sqlx::query_scalar("SELECT pg_backend_pid() = ANY(pg_blocking_pids($1))")
                    .bind(writer_pid)
                    .fetch_one(&mut *deletion)
                    .await
                    .unwrap();
            if waiting {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // Fail immediately if the writer already holds the child row.
        sqlx::query("SELECT 1 FROM user_scrobble_accounts WHERE user_id = $1 FOR UPDATE NOWAIT")
            .bind(user)
            .fetch_one(&mut *deletion)
            .await
            .unwrap();
        sqlx::query("DELETE FROM users WHERE id = $1")
            .bind(user)
            .execute(&mut *deletion)
            .await
            .unwrap();
        deletion.commit().await.unwrap();
    };
    let write = scrobble::apply_remote_watched_batch(&pool, user, "trakt", binding, &updates);
    let ((), result) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(delete, write)
    })
    .await
    .expect("writer and deletion must finish without a deadlock");
    assert!(matches!(result, Err(BindingWriteError::StaleBinding)));
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn terminal_oauth_error_invalidates_pending_options_update() {
    let f = ImportFixture::new().await;
    scrobble::disable_with_error(
        &f.pool,
        f.user_id,
        "trakt",
        f.binding,
        "trakt-refresh-1",
        "invalid_grant",
    )
    .await
    .unwrap();
    let stale = scrobble::update_options(
        &f.pool,
        f.user_id,
        "trakt",
        f.binding,
        &reverse_import_options(),
        false,
    )
    .await;
    assert!(matches!(stale, Err(BindingWriteError::StaleBinding)));
    let account = scrobble::get(&f.pool, f.user_id, "trakt")
        .await
        .unwrap()
        .unwrap();
    assert!(!account.enabled);
    assert!(account.binding_version > f.binding);
    assert_eq!(account.last_error.as_deref(), Some("invalid_grant"));
}

#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_scrobble_reconnect_rejects_stale_playback_tokens_and_cursors() {
    let f = ImportFixture::new().await;
    let version_id = f.movie(781001).await;
    let (pool, user, old) = (&f.pool, f.user_id, f.binding);
    let disconnect = f
        .app
        .post("/Linlang/Scrobble/trakt/Disconnect")
        .header("X-Emby-Authorization", emby_auth_header(&f.token))
        .send()
        .await
        .unwrap();
    assert_eq!(disconnect.status(), StatusCode::NO_CONTENT);
    let current = bind_trakt(pool, user).await;
    assert!(current > old && current > 1);

    let now = Utc::now();
    let watched = [RemoteWatchedUpdate {
        version_id,
        expected_user_data_key: "movie:tmdb:781001".into(),
        watched_at: Some(now),
        plays: 1,
    }];
    let resume = [RemoteResumeUpdate {
        version_id,
        expected_user_data_key: "movie:tmdb:781001".into(),
        paused_at: now,
        position_ticks: 42,
    }];
    let unmark = [RemoteUnwatchedUpdate {
        version_id,
        expected_user_data_key: "movie:tmdb:781001".into(),
        observed_updated_at: None,
        observed_last_played_at: None,
    }];
    assert!(matches!(
        scrobble::apply_remote_watched_batch(pool, user, "trakt", old, &watched).await,
        Err(BindingWriteError::StaleBinding)
    ));
    assert!(matches!(
        scrobble::apply_remote_resume_batch(pool, user, "trakt", old, &resume).await,
        Err(BindingWriteError::StaleBinding)
    ));
    assert!(matches!(
        scrobble::apply_remote_unwatched_batch(pool, user, "trakt", old, &unmark).await,
        Err(BindingWriteError::StaleBinding)
    ));
    assert!(matches!(
        scrobble::update_sync_state(
            pool,
            user,
            "trakt",
            old,
            &json!({"old":1}),
            &json!({"old":1}),
            now,
            None,
        )
        .await,
        Err(BindingWriteError::StaleBinding)
    ));
    // The provider deliberately returned the same refresh token on reconnect.
    assert!(matches!(
        scrobble::update_tokens_if_refresh_matches(
            pool,
            user,
            "trakt",
            old,
            "trakt-refresh-1",
            "stale",
            "stale",
            now,
        )
        .await,
        Err(BindingWriteError::StaleBinding)
    ));
    assert!(matches!(
        scrobble::disable_with_error(pool, user, "trakt", old, "trakt-refresh-1", "old").await,
        Err(BindingWriteError::StaleBinding)
    ));
    assert!(matches!(
        scrobble::record_error(pool, user, "trakt", old, Some("stale")).await,
        Err(BindingWriteError::StaleBinding)
    ));
    let account = scrobble::get(pool, user, "trakt").await.unwrap().unwrap();
    assert!(account.enabled);
    assert!(account.last_error.is_none());
    assert_eq!(account.last_activities, json!({}));
    assert_eq!(account.last_etags, json!({}));
    assert_eq!(account.access_token, "trakt-access-1");
    assert!(
        emby_db::repo::playstate::get(pool, user, version_id)
            .await
            .unwrap()
            .is_none()
    );

    scrobble::disable_with_error(pool, user, "trakt", current, "trakt-refresh-1", "disabled")
        .await
        .unwrap();
    assert!(matches!(
        scrobble::apply_remote_watched_batch(pool, user, "trakt", current, &watched).await,
        Err(BindingWriteError::StaleBinding)
    ));
    assert!(bind_trakt(pool, user).await > current);
}

#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_scrobble_reidentification_skips_all_snapshot_writes() {
    let f = ImportFixture::new().await;
    let version_id = f.movie(781002).await;
    let (pool, user, binding) = (&f.pool, f.user_id, f.binding);
    let key = scrobble::resolve_media_targets(pool, &[version_id])
        .await
        .unwrap()
        .pop()
        .unwrap()
        .data_key;
    sqlx::query(
        "UPDATE media_entities SET user_data_key = 'movie:tmdb:781003', provider_ids = $2
          WHERE primary_version_id = $1",
    )
    .bind(version_id)
    .bind(json!({"Tmdb":"781003"}))
    .execute(pool)
    .await
    .unwrap();
    let resume = [RemoteResumeUpdate {
        version_id,
        expected_user_data_key: key.clone(),
        position_ticks: 12345,
        paused_at: Utc::now(),
    }];
    let watched = [RemoteWatchedUpdate {
        version_id,
        expected_user_data_key: key.clone(),
        watched_at: Some(Utc::now()),
        plays: 5,
    }];
    assert_eq!(
        scrobble::apply_remote_resume_batch(pool, user, "trakt", binding, &resume)
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        scrobble::apply_remote_watched_batch(pool, user, "trakt", binding, &watched)
            .await
            .unwrap(),
        0
    );
    assert!(
        emby_db::repo::playstate::get(pool, user, version_id)
            .await
            .unwrap()
            .is_none()
    );
    sqlx::query("INSERT INTO user_item_data (user_id, data_key, played) VALUES ($1, $2, TRUE)")
        .bind(user)
        .bind("movie:tmdb:781003")
        .execute(pool)
        .await
        .unwrap();
    let unmark = [RemoteUnwatchedUpdate {
        version_id,
        expected_user_data_key: key,
        observed_updated_at: None,
        observed_last_played_at: None,
    }];
    assert_eq!(
        scrobble::apply_remote_unwatched_batch(pool, user, "trakt", binding, &unmark)
            .await
            .unwrap(),
        0
    );
    assert!(f.playback(version_id).await.played);
}

#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_scrobble_reverse_unmark_preserves_concurrent_rewatch() {
    let f = ImportFixture::new().await;
    let version_id = f.movie(781004).await;
    let (pool, user, binding) = (&f.pool, f.user_id, f.binding);
    let now = Utc::now();
    emby_db::repo::playstate::mark_played(pool, user, version_id, now - ChronoDuration::days(1))
        .await
        .unwrap();
    let observed = f.unmark_candidate().await;
    emby_db::repo::playstate::mark_played(pool, user, version_id, now)
        .await
        .unwrap();
    let current = f.unmark_candidate().await;
    assert_ne!(
        current.observed_last_played_at,
        observed.observed_last_played_at
    );
    for stale in [
        observed.clone(),
        RemoteUnwatchedUpdate {
            observed_last_played_at: observed.observed_last_played_at,
            ..current.clone()
        },
        RemoteUnwatchedUpdate {
            observed_updated_at: None,
            ..current.clone()
        },
    ] {
        let written =
            scrobble::apply_remote_unwatched_batch(pool, user, "trakt", binding, &[stale])
                .await
                .unwrap();
        assert_eq!(written, 0);
        assert!(f.playback(version_id).await.played);
    }
    let written = scrobble::apply_remote_unwatched_batch(pool, user, "trakt", binding, &[current])
        .await
        .unwrap();
    assert_eq!(written, 1);
    assert!(!f.playback(version_id).await.played);
}

#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_scrobble_undated_watches_preserve_resume_and_resets() {
    let f = ImportFixture::new().await;
    let resume = f.movie(781005).await;
    let reset = f.movie(781006).await;
    let direct_reset = f.movie(781007).await;
    let empty = f.movie(781008).await;
    let now = Utc::now();
    emby_db::repo::playstate::record_playback_progress(
        &f.pool,
        f.user_id,
        resume,
        40_000_000_000,
        Some(100_000_000_000),
        Some(false),
        now - ChronoDuration::hours(2),
    )
    .await
    .unwrap();
    emby_db::repo::playstate::mark_unplayed(&f.pool, f.user_id, reset)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO user_item_data
             (user_id, data_key, played, play_count, last_played_date, playback_position_updated_at)
         VALUES ($1, 'movie:tmdb:781007', FALSE, 0, $2, $3)",
    )
    .bind(f.user_id)
    .bind(now - ChronoDuration::days(3))
    .bind(now)
    .execute(&f.pool)
    .await
    .unwrap();
    *f.trakt.watched_movies.lock().unwrap() = vec![
        json!({"movie":{"ids":{"tmdb":781005}}}),
        json!({"movie":{"ids":{"tmdb":781006}}, "last_watched_at":"invalid"}),
        json!({"movie":{"ids":{"tmdb":781007}}, "plays":5,
            "last_watched_at":(now - ChronoDuration::days(1)).to_rfc3339()}),
        json!({"movie":{"ids":{"tmdb":781008}}, "plays":2}),
    ];
    assert_eq!(f.import().await, StatusCode::OK);
    let resumed = f.playback(resume).await;
    assert!(!resumed.played);
    assert_eq!(resumed.playback_position_ticks, 40_000_000_000);
    for id in [reset, direct_reset] {
        let local = f.playback(id).await;
        assert!(!local.played);
        assert_eq!(local.play_count, 0);
    }
    let imported = f.playback(empty).await;
    assert!(imported.played);
    assert_eq!(imported.play_count, 2);
    assert_eq!(imported.last_played_date, None);
}

#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_scrobble_partial_pages_and_unknown_ids_never_prove_absence() {
    let f = ImportFixture::new().await;
    let played = f.movie(781009).await;
    let matched = f.movie(781010).await;
    emby_db::repo::playstate::mark_played(&f.pool, f.user_id, played, Utc::now())
        .await
        .unwrap();
    f.enable_reverse_import().await;

    // Page two is short and omits both totals. Page three still must be requested.
    f.trakt.queue_movie_page(
        StatusCode::OK,
        Some(3),
        vec![json!({"movie":{"ids":{"tmdb":41}}})],
    );
    f.trakt.queue_movie_page(
        StatusCode::OK,
        None,
        vec![json!({"movie":{"ids":{"tmdb":42}}})],
    );
    f.trakt
        .queue_movie_page(StatusCode::BAD_REQUEST, None, vec![]);
    assert_eq!(f.import().await, StatusCode::BAD_GATEWAY);
    assert!(f.trakt.movie_pages.lock().unwrap().is_empty());
    assert!(f.playback(played).await.played);

    *f.trakt.watched_movies.lock().unwrap() = vec![
        json!({"movie":{"ids":{"trakt":12}}}),
        json!({"movie":{"ids":{"tmdb":781010}}}),
    ];
    assert_eq!(f.import().await, StatusCode::BAD_GATEWAY);
    assert!(f.playback(played).await.played);
    assert!(f.playback(matched).await.played);
    let account = scrobble::get(&f.pool, f.user_id, "trakt")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(account.last_activities, json!({}));
    assert_eq!(account.last_etags, json!({}));
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn overlapping_movie_pages_cannot_unmark_or_advance_the_cursor() {
    let f = ImportFixture::new().await;
    let played = f.movie(781012).await;
    let matched = f.movie(781013).await;
    emby_db::repo::playstate::mark_played(&f.pool, f.user_id, played, Utc::now())
        .await
        .unwrap();
    f.enable_reverse_import().await;

    // Two rows satisfy the advertised count, but only one movie was seen.
    let mut headers = HeaderMap::new();
    headers.insert("x-pagination-page-count", "2".parse().unwrap());
    headers.insert("x-pagination-item-count", "2".parse().unwrap());
    headers.insert("etag", "page-one".parse().unwrap());
    f.trakt.movie_pages.lock().unwrap().push_back((
        StatusCode::OK,
        headers,
        vec![json!({"movie":{"ids":{"tmdb":781013}}})],
    ));
    f.trakt.queue_movie_page(
        StatusCode::OK,
        None,
        vec![json!({"movie":{"ids":{"tmdb":"781013", "imdb":"tt123"}}})],
    );
    assert_eq!(f.import().await, StatusCode::BAD_GATEWAY);
    assert!(f.playback(played).await.played);
    assert!(f.playback(matched).await.played);
    let account = scrobble::get(&f.pool, f.user_id, "trakt")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(account.last_activities, json!({}));
    assert_eq!(account.last_etags, json!({}));
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn server_page_limit_without_totals_keeps_fetching_full_pages() {
    let f = ImportFixture::new().await;
    let matched = f.movie(781014).await;
    let mut headers = HeaderMap::new();
    headers.insert("x-pagination-limit", "50".parse().unwrap());
    let first = (1..=50)
        .map(|id| json!({"movie":{"ids":{"tmdb":id}}}))
        .collect();
    f.trakt
        .movie_pages
        .lock()
        .unwrap()
        .push_back((StatusCode::OK, headers, first));
    f.trakt.queue_movie_page(
        StatusCode::OK,
        None,
        vec![json!({"movie":{"ids":{"tmdb":781014}}})],
    );
    assert_eq!(f.import().await, StatusCode::OK);
    assert!(f.trakt.movie_pages.lock().unwrap().is_empty());
    assert!(f.playback(matched).await.played);
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn first_page_304_without_coverage_refetches_the_full_category() {
    let f = ImportFixture::new().await;
    let matched = f.movie(781015).await;
    let page_one = "/sync/watched/movies?page=1&limit=100";
    scrobble::update_sync_state(
        &f.pool,
        f.user_id,
        "trakt",
        f.binding,
        &json!({}),
        &json!({(page_one): "old-1"}),
        Utc::now(),
        None,
    )
    .await
    .unwrap();
    f.trakt
        .queue_movie_page(StatusCode::NOT_MODIFIED, None, vec![]);
    f.trakt.queue_movie_page(
        StatusCode::OK,
        Some(2),
        vec![json!({"movie":{"ids":{"tmdb":1}}})],
    );
    f.trakt.queue_movie_page(
        StatusCode::OK,
        None,
        vec![json!({"movie":{"ids":{"tmdb":781015}}})],
    );
    assert_eq!(f.import().await, StatusCode::OK);
    let calls: Vec<_> = f
        .trakt
        .calls_snapshot()
        .into_iter()
        .filter(|call| call.path == "/sync/watched/movies")
        .collect();
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[0].if_none_match.as_deref(), Some("old-1"));
    assert_eq!(calls[0].query, calls[1].query);
    assert!(calls[2].query.contains("page=2"));
    assert!(calls[1..].iter().all(|call| call.if_none_match.is_none()));
    assert!(f.playback(matched).await.played);
    let account = scrobble::get(&f.pool, f.user_id, "trakt")
        .await
        .unwrap()
        .unwrap();
    assert!(account.last_activities["movies"]["watched_at"].is_string());
    assert!(account.last_etags.get(page_one).is_none());
}

#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_scrobble_mixed_304_restarts_only_once_without_validators() {
    let f = ImportFixture::new().await;
    f.movie(781011).await;
    let etags = json!({
        "/sync/watched/movies?page=1&limit=100": "old-1",
        "/sync/watched/movies?page=2&limit=100": "old-2"
    });
    scrobble::update_sync_state(
        &f.pool,
        f.user_id,
        "trakt",
        f.binding,
        &json!({}),
        &etags,
        Utc::now(),
        None,
    )
    .await
    .unwrap();
    for _ in 0..2 {
        f.trakt.queue_movie_page(
            StatusCode::OK,
            Some(2),
            vec![json!({"movie":{"ids":{"tmdb":1}}})],
        );
        f.trakt
            .queue_movie_page(StatusCode::NOT_MODIFIED, Some(2), vec![]);
    }
    assert_eq!(f.import().await, StatusCode::BAD_GATEWAY);
    let calls: Vec<_> = f
        .trakt
        .calls_snapshot()
        .into_iter()
        .filter(|call| call.path == "/sync/watched/movies")
        .collect();
    assert_eq!(calls.len(), 4);
    assert_eq!(calls[0].if_none_match.as_deref(), Some("old-1"));
    assert_eq!(calls[1].if_none_match.as_deref(), Some("old-2"));
    assert!(calls[2..].iter().all(|call| call.if_none_match.is_none()));
    let account = scrobble::get(&f.pool, f.user_id, "trakt")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(account.last_etags, etags);
    assert_eq!(account.last_activities, json!({}));
}

#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_scrobble_playback_progress_seek_dispatches_start_and_backs_off_on_429() {
    let (app, pool, trakt_mock, _ducklog_mock) = build_scrobble_test_app().await;
    let suffix = Uuid::new_v4().simple().to_string();
    let (user_id, token, _) = app
        .create_and_login_user(&pool, &format!("sc_seek_{suffix}"), false)
        .await;
    let lib_id = insert_test_library(&pool, &format!("SeekLib-{suffix}"), "movies").await;
    let movie_id =
        insert_test_movie(&pool, lib_id, "Seek Movie", 2024, 889_001, 10_000_000_000).await;

    emby_db::repo::scrobble::upsert_tokens(
        &pool,
        user_id,
        "trakt",
        Some("seek-trakt-user"),
        "trakt-access-1",
        "trakt-refresh-1",
        Utc::now() + ChronoDuration::hours(24),
    )
    .await
    .unwrap();
    let opt = app
        .post("/Linlang/Scrobble/trakt/Options")
        .header("X-Emby-Authorization", emby_auth_header(&token))
        .json(&json!({
            "Enabled": true,
            "ScrobbleEnabled": true,
            "SyncManualPlaystate": true,
            "SyncFavorites": false,
            "SyncCollection": false,
            "ImportWatchedEnabled": true,
            "ImportPlaybackProgress": true,
            "SkipUnwatchedImport": true,
            "ExcludedLibraryIds": []
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(opt.status(), StatusCode::NO_CONTENT);

    // 1. Start playback at 0s -> dispatches initial /scrobble/start (0%).
    let r = app
        .post("/Sessions/Playing")
        .header("X-Emby-Authorization", emby_auth_header(&token))
        .json(&json!({
            "ItemId": movie_id.to_string(),
            "PositionTicks": 0,
            "PlaySessionId": "ps-seek-1"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
    tokio::time::sleep(Duration::from_millis(80)).await;

    // 2. Steady heartbeats (< 30s drift from expected elapsed ticks) -> must NOT spam scrobble.
    for ticks in [5_000_000_i64, 15_000_000_i64] {
        let r = app
            .post("/Sessions/Playing/Progress")
            .header("X-Emby-Authorization", emby_auth_header(&token))
            .json(&json!({
                "ItemId": movie_id.to_string(),
                "PositionTicks": ticks,
                "IsPaused": false,
                "PlaySessionId": "ps-seek-1"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::NO_CONTENT);
    }
    tokio::time::sleep(Duration::from_millis(80)).await;
    let start_calls_before_seek: Vec<RecordedCall> = trakt_mock
        .calls_snapshot()
        .into_iter()
        .filter(|c| c.path == "/scrobble/start")
        .collect();
    assert_eq!(
        start_calls_before_seek.len(),
        1,
        "steady <30s heartbeats must not dispatch extra /scrobble/start"
    );

    // 3. Seek forward > 30s to 600s (60.0% of 1000s runtime) -> dispatches /scrobble/start with 60%.
    let r = app
        .post("/Sessions/Playing/Progress")
        .header("X-Emby-Authorization", emby_auth_header(&token))
        .json(&json!({
            "ItemId": movie_id.to_string(),
            "PositionTicks": 6_000_000_000_i64,
            "IsPaused": false,
            "PlaySessionId": "ps-seek-1"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
    tokio::time::sleep(Duration::from_millis(120)).await;

    let start_calls_after_seek: Vec<RecordedCall> = trakt_mock
        .calls_snapshot()
        .into_iter()
        .filter(|c| c.path == "/scrobble/start")
        .collect();
    assert_eq!(start_calls_after_seek.len(), 2);
    assert_eq!(start_calls_after_seek[1].body["progress"], 60.0);

    // 4. Steady heartbeat right after seek (601s) -> no spam.
    let r = app
        .post("/Sessions/Playing/Progress")
        .header("X-Emby-Authorization", emby_auth_header(&token))
        .json(&json!({
            "ItemId": movie_id.to_string(),
            "PositionTicks": 6_010_000_000_i64,
            "IsPaused": false,
            "PlaySessionId": "ps-seek-1"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(
        trakt_mock
            .calls_snapshot()
            .iter()
            .filter(|c| c.path == "/scrobble/start")
            .count(),
        2
    );

    // 5. Upstream 429 on Progress keepalive/seek backs off subsequent Progress for 10m
    //    without polluting account.last_error in PostgreSQL.
    trakt_mock.scrobble_start_429.store(true, Ordering::SeqCst);
    let r = app
        .post("/Sessions/Playing/Progress")
        .header("X-Emby-Authorization", emby_auth_header(&token))
        .json(&json!({
            "ItemId": movie_id.to_string(),
            "PositionTicks": 1_000_000_000_i64,
            "IsPaused": false,
            "PlaySessionId": "ps-seek-1"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(
        trakt_mock
            .calls_snapshot()
            .iter()
            .filter(|c| c.path == "/scrobble/start")
            .count(),
        3
    );
    let acct = scrobble::get(&pool, user_id, "trakt")
        .await
        .unwrap()
        .unwrap();
    assert!(
        acct.last_error.is_none(),
        "429 on Progress keepalive must not pollute last_error in DB"
    );

    // Another seek during the 10-minute backoff window is skipped before hitting upstream.
    let r = app
        .post("/Sessions/Playing/Progress")
        .header("X-Emby-Authorization", emby_auth_header(&token))
        .json(&json!({
            "ItemId": movie_id.to_string(),
            "PositionTicks": 8_000_000_000_i64,
            "IsPaused": false,
            "PlaySessionId": "ps-seek-1"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(
        trakt_mock
            .calls_snapshot()
            .iter()
            .filter(|c| c.path == "/scrobble/start")
            .count(),
        3,
        "backed-off Progress must skip upstream HTTP request"
    );
}

#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_scrobble_debounced_library_scan_pulls_old_remote_state_onto_new_items_safely() {
    let (app, pool, trakt_mock, _ducklog_mock) =
        build_scrobble_test_app_with_debounce(Some(Duration::from_millis(80))).await;
    let suffix = Uuid::new_v4().simple().to_string();
    let (user_id, token, _) = app
        .create_and_login_user(&pool, &format!("sc_libscan_{suffix}"), false)
        .await;
    let lib_id = insert_test_library(&pool, &format!("ScanSyncLib-{suffix}"), "movies").await;

    // Existing local movie watched locally (NOT on Trakt).
    let existing_local_movie = insert_test_movie(
        &pool,
        lib_id,
        "Local Watched Only",
        2020,
        890_001,
        90_000_000_000,
    )
    .await;
    emby_db::repo::playstate::mark_played(&pool, user_id, existing_local_movie, Utc::now())
        .await
        .unwrap();

    // Remote Trakt already has watched movie 890002 (watched 2 years ago) & paused movie 890003 (50%).
    let two_years_ago = (Utc::now() - ChronoDuration::days(730)).to_rfc3339();
    let paused_ts = (Utc::now() - ChronoDuration::days(10)).to_rfc3339();
    *trakt_mock.watched_movies.lock().unwrap() = vec![json!({
        "plays": 2,
        "last_watched_at": two_years_ago,
        "movie": { "ids": { "tmdb": 890_002 } }
    })];
    *trakt_mock.playback_movies.lock().unwrap() = vec![json!({
        "progress": 50.0,
        "paused_at": paused_ts,
        "movie": { "ids": { "tmdb": 890_003 } }
    })];

    let scan_access_token = format!("trakt-scan-access-{suffix}");
    *trakt_mock.valid_access_token.lock().unwrap() = scan_access_token.clone();
    let acct = emby_db::repo::scrobble::upsert_tokens(
        &pool,
        user_id,
        "trakt",
        Some("scan-trakt-user"),
        &scan_access_token,
        "trakt-refresh-1",
        Utc::now() + ChronoDuration::hours(24),
    )
    .await
    .unwrap();
    // Enable reverse unwatch (`SkipUnwatchedImport: false`) to prove post-scan sync NEVER unmarks!
    let opt = app
        .post("/Linlang/Scrobble/trakt/Options")
        .header("X-Emby-Authorization", emby_auth_header(&token))
        .json(&json!({
            "Enabled": true,
            "ScrobbleEnabled": true,
            "SyncManualPlaystate": true,
            "SyncFavorites": false,
            "SyncCollection": false,
            "ImportWatchedEnabled": true,
            "ImportPlaybackProgress": true,
            "SkipUnwatchedImport": false,
            "ExcludedLibraryIds": []
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(opt.status(), StatusCode::NO_CONTENT);

    // Pre-populate saved `last_activities` & `last_etags` to match remote so a normal
    // incremental sync would short-circuit with `SkippedUnchanged: true`!
    let reloaded = scrobble::get(&pool, user_id, "trakt")
        .await
        .unwrap()
        .unwrap();
    assert!(reloaded.binding_version >= acct.binding_version);
    let saved_activities = json!({
        "movies": {
            "watched_at": "2026-12-20T08:00:00.000Z",
            "paused_at": "2026-12-20T08:00:00.000Z"
        },
        "episodes": {
            "watched_at": "2026-12-20T08:00:00.000Z",
            "paused_at": "2026-12-20T08:00:00.000Z"
        }
    });
    let saved_etags = json!({
        "/sync/watched/movies?page=1&limit=100": "W/\"movies-v0\""
    });
    scrobble::update_sync_state(
        &pool,
        user_id,
        "trakt",
        reloaded.binding_version,
        &saved_activities,
        &saved_etags,
        Utc::now(),
        None,
    )
    .await
    .unwrap();

    // Confirm normal Import sees unchanged `last_activities` and skips.
    let inc_resp: Value = app
        .post("/Linlang/Scrobble/trakt/Sync/Import")
        .header("X-Emby-Authorization", emby_auth_header(&token))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(inc_resp["SkippedUnchanged"], true);

    // Newly scrape/add Movie 890002 & Movie 890003 locally, emitting two rapid events within debounce window.
    let newly_added_watched = insert_test_movie(
        &pool,
        lib_id,
        "Old Classic Newly Added",
        1995,
        890_002,
        100_000_000_000,
    )
    .await;
    let newly_added_paused = insert_test_movie(
        &pool,
        lib_id,
        "Paused Newly Added",
        2022,
        890_003,
        100_000_000_000,
    )
    .await;

    let calls_before = trakt_mock.calls_snapshot().len();
    app.state
        .inner
        .emit_scrobble_library_items(lib_id, vec![newly_added_watched]);
    tokio::time::sleep(Duration::from_millis(20)).await;
    app.state
        .inner
        .emit_scrobble_library_items(lib_id, vec![newly_added_paused]);

    // Wait for 80ms sliding debounce + background targeted pull.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let w = emby_db::repo::playstate::get(&pool, user_id, newly_added_watched)
            .await
            .unwrap();
        let p = emby_db::repo::playstate::get(&pool, user_id, newly_added_paused)
            .await
            .unwrap();
        if w.as_ref().is_some_and(|r| r.played)
            && p.as_ref().is_some_and(|r| r.playback_position_ticks > 0)
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for debounced post-scan scrobble pull"
        );
        tokio::time::sleep(Duration::from_millis(30)).await;
    }

    // 1. Newly added movies automatically received watched & resume state without ETag 304 blocking!
    let watched_ud = emby_db::repo::playstate::get(&pool, user_id, newly_added_watched)
        .await
        .unwrap()
        .unwrap();
    assert!(watched_ud.played);
    assert_eq!(watched_ud.play_count, 2);

    let paused_ud = emby_db::repo::playstate::get(&pool, user_id, newly_added_paused)
        .await
        .unwrap()
        .unwrap();
    assert!(!paused_ud.played);
    assert_eq!(paused_ud.playback_position_ticks, 50_000_000_000);

    // 2. Existing local watched movie was NOT unmarked!
    let existing_ud = emby_db::repo::playstate::get(&pool, user_id, existing_local_movie)
        .await
        .unwrap()
        .unwrap();
    assert!(
        existing_ud.played,
        "post-scan sync must never unmark unrelated local movies"
    );

    // 3. Debouncer coalesced both emissions into ONE /sync/watched/movies call (and 0 /sync/watched/shows calls!) for this account.
    let expected_bearer = format!("Bearer {scan_access_token}");
    let new_calls = &trakt_mock.calls_snapshot()[calls_before..];
    assert_eq!(
        new_calls
            .iter()
            .filter(|c| c.auth == expected_bearer && c.path == "/sync/watched/movies")
            .count(),
        1,
        "rapid emissions must debounce into one movie fetch"
    );
    assert_eq!(
        new_calls
            .iter()
            .filter(|c| c.auth == expected_bearer && c.path == "/sync/watched/shows")
            .count(),
        0,
        "movie-only ingestion must not fetch /sync/watched/shows"
    );

    // 4. Incremental cursors (`last_activities` & `last_etags`) remain untouched!
    let after_acct = scrobble::get(&pool, user_id, "trakt")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after_acct.last_activities, saved_activities);
    assert_eq!(after_acct.last_etags, saved_etags);

    let logs: Vec<Value> = app
        .get_auth("/Linlang/Scrobble/trakt/Logs", &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        logs.iter()
            .any(|l| l["Action"] == "sync.library_scan" && l["Success"] == true)
    );
}

#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_scrobble_multi_episode_episode_ids_and_trakt_collection_specs() {
    let (app, pool, trakt_mock, _ducklog_mock) = build_scrobble_test_app().await;
    let suffix = Uuid::new_v4().simple().to_string();
    let (user_id, token, _) = app
        .create_and_login_user(&pool, &format!("sc_specs_{suffix}"), false)
        .await;
    let lib_id = insert_test_library(&pool, &format!("SpecsLib-{suffix}"), "movies").await;

    // 1. Insert 4K Dolby Vision + Dolby Atmos 7.1 movie for Trakt Collection export.
    let uhd_movie_id = insert_test_movie(
        &pool,
        lib_id,
        "Dune Part Two",
        2024,
        693_134,
        99_600_000_000,
    )
    .await;
    sqlx::query(
        r#"UPDATE media_versions
              SET width = 3840,
                  height = 1600,
                  media_streams = $2
            WHERE id = $1"#,
    )
    .bind(uhd_movie_id)
    .bind(json!([
        {
            "Index": 0,
            "Type": "Video",
            "Codec": "hevc",
            "Width": 3840,
            "Height": 1600,
            "ExtendedVideoType": "DolbyVision",
            "VideoRangeType": "DOVIWithHDR10",
            "ColorTransfer": "smpte2084"
        },
        {
            "Index": 1,
            "Type": "Audio",
            "Codec": "truehd",
            "Profile": "Dolby TrueHD + Dolby Atmos",
            "Channels": 8,
            "ChannelLayout": "7.1",
            "IsDefault": true
        }
    ]))
    .execute(&pool)
    .await
    .unwrap();

    // 2. Insert Series with:
    //    - eps[0]: combined multi-episode file `Show.S01E01-E02.mkv`
    //    - eps[1]: single episode `Show.S02E01.mkv` with episode own IDs (`Tmdb: 62085`, `Tvdb: 349232`)
    //    - eps[2]: anime episode `Show.S02E02.mkv` with `Tvdb: 1012346` (numbered S01E18 on Trakt!)
    let (_series_id, eps) = insert_test_series_and_episodes(
        &pool,
        lib_id,
        "Frieren",
        209_867,
        24_000_000_000,
        &[
            (1, 1, "Journey's End Parts 1 & 2"),
            (2, 1, "Single Episode With IDs"),
            (2, 2, "Cour 2 Ep 2"),
        ],
    )
    .await;
    sqlx::query(
        "UPDATE media_versions SET path = '/media/Frieren/Frieren.S01E01-E02.mkv' WHERE id = $1",
    )
    .bind(eps[0])
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("UPDATE media_entities SET provider_ids = $2 WHERE primary_version_id = $1")
        .bind(eps[1])
        .bind(json!({ "Tmdb": "62085", "Tvdb": "349232" }))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE media_entities SET provider_ids = $2 WHERE primary_version_id = $1")
        .bind(eps[2])
        .bind(json!({ "Tvdb": "1012346" }))
        .execute(&pool)
        .await
        .unwrap();

    emby_db::repo::scrobble::upsert_tokens(
        &pool,
        user_id,
        "trakt",
        Some("specs-trakt-user"),
        "trakt-access-1",
        "trakt-refresh-1",
        Utc::now() + ChronoDuration::hours(24),
    )
    .await
    .unwrap();
    let opt = app
        .post("/Linlang/Scrobble/trakt/Options")
        .header("X-Emby-Authorization", emby_auth_header(&token))
        .json(&json!({
            "Enabled": true,
            "ScrobbleEnabled": true,
            "SyncManualPlaystate": true,
            "SyncFavorites": false,
            "SyncCollection": true,
            "ImportWatchedEnabled": true,
            "ImportPlaybackProgress": true,
            "SkipUnwatchedImport": true,
            "ExcludedLibraryIds": []
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(opt.status(), StatusCode::NO_CONTENT);

    // A. Start playing single episode `eps[1]` -> /scrobble/start includes `episode.ids`!
    let r = app
        .post("/Sessions/Playing")
        .header("X-Emby-Authorization", emby_auth_header(&token))
        .json(&json!({
            "ItemId": eps[1].to_string(),
            "PositionTicks": 0,
            "PlaySessionId": "ps-ep-ids"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::NO_CONTENT);

    // B. Complete playback of combined multi-episode `eps[0]` (`S01E01-E02.mkv`) ->
    //    must dispatch `/scrobble/stop` for E01 AND `/sync/history` for E02!
    let r = app
        .post("/Sessions/Playing")
        .header("X-Emby-Authorization", emby_auth_header(&token))
        .json(&json!({
            "ItemId": eps[0].to_string(),
            "PositionTicks": 0,
            "PlaySessionId": "ps-multi-ep"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
    tokio::time::sleep(Duration::from_millis(60)).await;
    let r = app
        .post("/Sessions/Playing/Stopped")
        .header("X-Emby-Authorization", emby_auth_header(&token))
        .json(&json!({
            "ItemId": eps[0].to_string(),
            "PositionTicks": 24_000_000_000_i64,
            "PlayedToCompletion": true,
            "PlaySessionId": "ps-multi-ep"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
    tokio::time::sleep(Duration::from_millis(250)).await;

    let calls = trakt_mock.calls_snapshot();
    let single_start = calls
        .iter()
        .find(|c| {
            c.path == "/scrobble/start"
                && c.body["episode"]["season"] == 2
                && c.body["episode"]["number"] == 1
        })
        .expect("single episode /scrobble/start call");
    assert_eq!(single_start.body["episode"]["ids"]["tmdb"], 62085);
    assert_eq!(single_start.body["episode"]["ids"]["tvdb"], 349232);

    let multi_stop = calls
        .iter()
        .find(|c| {
            c.path == "/scrobble/stop"
                && c.body["episode"]["season"] == 1
                && c.body["episode"]["number"] == 1
        })
        .expect("multi-episode /scrobble/stop for E01");
    assert_eq!(multi_stop.body["progress"], 100.0);

    let tail_history = calls
        .iter()
        .find(|c| c.path == "/sync/history")
        .expect("multi-episode completion tail /sync/history for E02");
    let tail_eps = tail_history.body["shows"][0]["seasons"][0]["episodes"]
        .as_array()
        .unwrap();
    assert_eq!(tail_eps.len(), 1);
    assert_eq!(tail_eps[0]["number"], 2);

    // C. Pull Import matches `eps[2]` (local S02E02) against remote S01E18 via `episode.ids.tvdb`!
    *trakt_mock.playback_episodes.lock().unwrap() = vec![json!({
        "progress": 50.0,
        "paused_at": Utc::now().to_rfc3339(),
        "show": { "ids": { "tmdb": 209_867 } },
        "episode": {
            "season": 1,
            "number": 18,
            "title": "Continuous Numbering Ep 18",
            "ids": { "trakt": 99999, "tvdb": 1012346 }
        }
    })];
    let pull_resp: Value = app
        .post("/Linlang/Scrobble/trakt/Sync/Import?ForceFull=true")
        .header("X-Emby-Authorization", emby_auth_header(&token))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(pull_resp["ProgressUpdated"], 1);
    let ep2_ud = emby_db::repo::playstate::get(&pool, user_id, eps[2])
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ep2_ud.playback_position_ticks, 12_000_000_000);

    // D. Push Export sends Trakt `/sync/collection` with 4K Dolby Vision + Dolby Atmos 7.1 metadata!
    let export_resp: Value = app
        .post("/Linlang/Scrobble/trakt/Sync/Export")
        .header("X-Emby-Authorization", emby_auth_header(&token))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(export_resp["CollectionExported"].as_u64().unwrap() >= 1);

    let col_calls: Vec<RecordedCall> = trakt_mock
        .calls_snapshot()
        .into_iter()
        .filter(|c| c.path == "/sync/collection" && c.body.get("movies").is_some())
        .collect();
    assert!(!col_calls.is_empty());
    let dune_col = col_calls
        .iter()
        .flat_map(|c| c.body["movies"].as_array().into_iter().flatten())
        .find(|m| m["ids"]["tmdb"] == 693_134)
        .expect("Dune Part Two entry in /sync/collection");
    assert_eq!(dune_col["media_type"], "digital");
    assert_eq!(dune_col["resolution"], "uhd_4k");
    assert_eq!(dune_col["hdr"], "dolby_vision");
    assert_eq!(dune_col["audio"], "dolby_atmos");
    assert_eq!(dune_col["audio_channels"], "7.1");
}
