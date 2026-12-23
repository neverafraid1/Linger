//! End-to-end PostgreSQL + Mock Trakt/DuckLog Server integration tests.

use std::collections::HashMap;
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

const TEST_TRAKT_CLIENT_ID: &str = "test-trakt-client-id";
const TEST_DUCKLOG_CLIENT_ID: &str = "test-ducklog-client-id";
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use crate::common::{TestApp, emby_auth_header};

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

#[derive(Default)]
struct MockUpstreamState {
    calls: Mutex<Vec<RecordedCall>>,
    device_poll_mode: Mutex<String>, // "pending" | "slow_down" | "ok" | "expired"
    valid_access_token: Mutex<String>,
    valid_refresh_token: Mutex<String>,
    refresh_invalid_grant: AtomicBool,
    scrobble_stop_409: AtomicBool,
    trakt_shows_missing_seasons: AtomicBool,
    trakt_shows_fail_page2: AtomicBool,
    watched_movies: Mutex<Vec<Value>>,
    watched_shows_page1: Mutex<Vec<Value>>,
    watched_shows_page2: Mutex<Vec<Value>>,
    playback_movies: Mutex<Vec<Value>>,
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
                        Vec::new()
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

async fn test_pool() -> PgPool {
    let db_url = std::env::var("TEST_DATABASE_URL")
        .or_else(|_| std::env::var("DATABASE_URL"))
        .unwrap_or_else(|_| "postgres://linlang:password@localhost:5432/linlang_test".into());
    emby_db::pool::create_pool(&db_url, 5).await.unwrap()
}

async fn create_and_login_user(
    app: &TestApp,
    pool: &PgPool,
    name: &str,
    is_admin: bool,
) -> (Uuid, String) {
    let policy = json!({
        "IsAdministrator": is_admin,
        "IsDisabled": false,
        "EnableAllFolders": true,
        "EnableAllDevices": true
    });
    let uid = emby_db::repo::users::insert(pool, name, "", &policy, &json!({}))
        .await
        .unwrap();
    let resp = app
        .post("/Users/AuthenticateByName")
        .header(
            "X-Emby-Authorization",
            r#"MediaBrowser Client="ScrobbleTest", Device="Test", DeviceId="scrobble-dev", Version="1.0""#,
        )
        .json(&json!({ "Username": name, "Pw": "" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    let token = body["AccessToken"].as_str().unwrap().to_string();
    (uid, token)
}

async fn insert_test_library(pool: &PgPool, name: &str, lib_type: &str) -> (Uuid, i64) {
    let id = Uuid::new_v4();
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

async fn insert_test_movie(
    pool: &PgPool,
    library_id: Uuid,
    name: &str,
    year: i32,
    tmdb: u64,
    runtime_ticks: i64,
) -> (Uuid, i64) {
    let entity_id = Uuid::new_v4();
    let version_id = Uuid::new_v4();
    let data_key = format!("movie:tmdb:{tmdb}");
    let provider_ids = json!({ "Tmdb": tmdb.to_string() });
    sqlx::query(
        r#"INSERT INTO media_entities
             (id, library_id, name, type, production_year, provider_ids, user_data_key)
           VALUES ($1, $2, $3, 'Movie', $4, $5, $6)"#,
    )
    .bind(entity_id)
    .bind(library_id)
    .bind(name)
    .bind(year)
    .bind(&provider_ids)
    .bind(&data_key)
    .execute(pool)
    .await
    .unwrap();

    let presentation_id = Uuid::new_v4();
    sqlx::query(
        r#"INSERT INTO media_presentations (id, entity_id, library_id)
           VALUES ($1, $2, $3)"#,
    )
    .bind(presentation_id)
    .bind(entity_id)
    .bind(library_id)
    .execute(pool)
    .await
    .unwrap();

    let public_id: i64 = sqlx::query_scalar(
        r#"INSERT INTO media_versions
             (id, entity_id, presentation_id, library_id, path, run_time_ticks)
           VALUES ($1, $2, $3, $4, $5, $6)
           RETURNING public_id"#,
    )
    .bind(version_id)
    .bind(entity_id)
    .bind(presentation_id)
    .bind(library_id)
    .bind(format!("/media/{name}-{version_id}.mkv"))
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

    (version_id, public_id)
}

async fn insert_test_series_and_episodes(
    pool: &PgPool,
    library_id: Uuid,
    show_name: &str,
    tmdb_show: u64,
    episodes: &[(i32, i32, &str)],
) -> (Uuid, Vec<(Uuid, i64)>) {
    let series_ent_id = Uuid::new_v4();
    let series_ver_id = Uuid::new_v4();
    let series_pids = json!({ "Tmdb": tmdb_show.to_string() });
    sqlx::query(
        r#"INSERT INTO media_entities
             (id, library_id, name, type, production_year, provider_ids, is_folder, user_data_key)
           VALUES ($1, $2, $3, 'Series', 2008, $4, TRUE, $5)"#,
    )
    .bind(series_ent_id)
    .bind(library_id)
    .bind(show_name)
    .bind(&series_pids)
    .bind(format!("series:tmdb:{tmdb_show}"))
    .execute(pool)
    .await
    .unwrap();
    let series_pres_id = Uuid::new_v4();
    sqlx::query(
        r#"INSERT INTO media_presentations (id, entity_id, library_id)
           VALUES ($1, $2, $3)"#,
    )
    .bind(series_pres_id)
    .bind(series_ent_id)
    .bind(library_id)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO media_versions (id, entity_id, presentation_id, library_id, path)
           VALUES ($1, $2, $3, $4, $5)"#,
    )
    .bind(series_ver_id)
    .bind(series_ent_id)
    .bind(series_pres_id)
    .bind(library_id)
    .bind(format!("/media/{show_name}-{series_ver_id}"))
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("UPDATE media_entities SET primary_version_id = $2 WHERE id = $1")
        .bind(series_ent_id)
        .bind(series_ver_id)
        .execute(pool)
        .await
        .unwrap();

    let mut ep_out = Vec::new();
    for &(season, number, ep_name) in episodes {
        let ep_ent = Uuid::new_v4();
        let ep_ver = Uuid::new_v4();
        let data_key = format!("episode:series:tmdb:{tmdb_show}:s{season}:e{number}");
        sqlx::query(
            r#"INSERT INTO media_entities
                 (id, library_id, name, type, parent_id, series_id, parent_index_number, index_number, provider_ids, user_data_key)
               VALUES ($1, $2, $3, 'Episode', $4, $4, $5, $6, '{}'::jsonb, $7)"#,
        )
        .bind(ep_ent)
        .bind(library_id)
        .bind(ep_name)
        .bind(series_ver_id)
        .bind(season)
        .bind(number)
        .bind(&data_key)
        .execute(pool)
        .await
        .unwrap();
        let ep_pres = Uuid::new_v4();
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
            r#"INSERT INTO media_versions (id, entity_id, presentation_id, library_id, path, run_time_ticks)
               VALUES ($1, $2, $3, $4, $5, 30000000000)
               RETURNING public_id"#,
        )
        .bind(ep_ver)
        .bind(ep_ent)
        .bind(ep_pres)
        .bind(library_id)
        .bind(format!(
            "/media/{show_name}-s{season}e{number}-{ep_ver}.mkv"
        ))
        .fetch_one(pool)
        .await
        .unwrap();
        sqlx::query("UPDATE media_entities SET primary_version_id = $2 WHERE id = $1")
            .bind(ep_ent)
            .bind(ep_ver)
            .execute(pool)
            .await
            .unwrap();
        ep_out.push((ep_ver, pub_id));
    }
    (series_ver_id, ep_out)
}

async fn build_scrobble_test_app() -> (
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
    let (admin_id, admin_token) =
        create_and_login_user(&app, &pool, &format!("sc_admin_{suffix}"), true).await;
    let (_user_id, user_token) =
        create_and_login_user(&app, &pool, &format!("sc_user_{suffix}"), false).await;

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
    let (user_id, token) =
        create_and_login_user(&app, &pool, &format!("sc_rt_{suffix}"), false).await;

    let (lib_main, _lib_main_pub) =
        insert_test_library(&pool, &format!("Movies-{suffix}"), "movies").await;
    let (lib_excl, lib_excl_pub) =
        insert_test_library(&pool, &format!("Excluded-{suffix}"), "movies").await;
    let (movie_id, movie_pub) =
        insert_test_movie(&pool, lib_main, "The Matrix", 1999, 603, 81_600_000_000).await;
    let (_excl_movie_id, excl_movie_pub) = insert_test_movie(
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

        // Enable favorites sync and exclude `lib_excl` using public ID.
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
                "ExcludedLibraryIds": [lib_excl_pub.to_string()]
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
            json!({ "ItemId": movie_pub.to_string(), "PositionTicks": 0, "PlaySessionId": "p1" }),
        ),
        (
            "/Sessions/Playing/Progress",
            json!({ "ItemId": movie_pub.to_string(), "PositionTicks": 40_800_000_000i64, "IsPaused": true, "PlaySessionId": "p1" }),
        ),
        (
            "/Sessions/Playing/Progress",
            json!({ "ItemId": movie_pub.to_string(), "PositionTicks": 41_000_000_000i64, "IsPaused": false, "PlaySessionId": "p1" }),
        ),
        (
            "/Sessions/Playing/Stopped",
            json!({ "ItemId": movie_pub.to_string(), "PositionTicks": 80_000_000_000i64, "PlaySessionId": "p1" }),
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
        .json(&json!({ "ItemId": excl_movie_pub.to_string(), "PositionTicks": 0, "PlaySessionId": "p2" }))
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
        .post(&format!("/Users/{user_id}/FavoriteItems/{}", eps[0].0))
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
    let (user_id, token) =
        create_and_login_user(&app, &pool, &format!("sc_sync_{suffix}"), false).await;

    let (lib_id, _) = insert_test_library(&pool, &format!("SyncLib-{suffix}"), "movies").await;
    let (rewatch_movie_id, _) =
        insert_test_movie(&pool, lib_id, "Inception", 2010, 27205, 88_800_000_000).await;
    let (paused_movie_id, _) =
        insert_test_movie(&pool, lib_id, "Interstellar", 2014, 157336, 100_000_000_000).await;
    let (local_only_movie_id, _) =
        insert_test_movie(&pool, lib_id, "Dune", 2021, 438631, 90_000_000_000).await;
    let (_, eps) = insert_test_series_and_episodes(
        &pool,
        lib_id,
        "Sherlock",
        19885,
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
        emby_db::repo::playstate::get(&pool, user_id, eps[0].0)
            .await
            .unwrap()
            .unwrap()
            .played
    );
    assert!(
        emby_db::repo::playstate::get(&pool, user_id, eps[1].0)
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
    let (new_movie_id, _) =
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
        emby_db::repo::playstate::get(&pool, user_id, eps[0].0)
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
        emby_db::repo::playstate::get(&pool, user_id, eps[1].0)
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
    let (user_id, token) =
        create_and_login_user(&app, &pool, &format!("sc_prot_{suffix}"), false).await;
    let (_other_user_id, other_token) =
        create_and_login_user(&app, &pool, &format!("sc_other_{suffix}"), false).await;
    let (lib_id, _lib_pub) =
        insert_test_library(&pool, &format!("ScrobbleProtectMovies-{suffix}"), "movies").await;

    let (unplayed_movie_id, unplayed_movie_pub) = insert_test_movie(
        &pool,
        lib_id,
        "Manual Unplayed Film",
        2024,
        555_101,
        100_000_000_000,
    )
    .await;
    let (bad_prog_movie_id, _bad_prog_pub) = insert_test_movie(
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
            "/Users/{}/PlayedItems/{unplayed_movie_pub}",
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
