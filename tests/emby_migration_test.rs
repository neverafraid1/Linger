//! End-to-end PostgreSQL 18 integration tests for Emby Full One-Click Migration.

use axum::{
    Json, Router,
    extract::{Path as AxumPath, Query, State},
    http::StatusCode,
    response::IntoResponse,
    routing::get,
};
use chrono::{Duration as ChronoDuration, Local, Utc};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicI32, Ordering},
};
use std::time::Duration;
use uuid::Uuid;

use crate::common::{TestApp, emby_auth_header, test_pool, unique_tmdb_id as unique_tmdb};

async fn create_and_login_admin(
    app: &TestApp,
    pool: &emby_db::PgPool,
    name: &str,
) -> (Uuid, String) {
    let (uid, token, _) = app.create_and_login_user(pool, name, true).await;
    (uid, token)
}

async fn wait_for_job_done(app: &TestApp, token: &str, job_id: &str) -> Value {
    for _ in 0..120 {
        let jobs: Vec<Value> = app
            .get_auth("/Linlang/Import/Emby", token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if let Some(job) = jobs.into_iter().find(|j| j["Id"] == job_id) {
            let state = job["State"].as_str().unwrap_or("");
            if state == "Completed" || state == "Failed" || state == "Cancelled" {
                return job;
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("Emby migration job {job_id} did not finish in time");
}

#[derive(Clone)]
struct MockEmbyState {
    server_id: String,
    movie_dir: String,
    tv_dir: String,
    movie_tmdb: String,
    series_tmdb: String,
    deferred_movie_tmdb: String,
    source_admin_id: String,
    source_admin_name: String,
    source_guest_id: String,
    source_guest_name: String,
    has_playback_reporting: Arc<AtomicBool>,
    history_duration_secs: Arc<AtomicI32>,
    fail_playlist_items: Arc<AtomicBool>,
    include_unresolved_playlist_item: Arc<AtomicBool>,
    seen_userdata_fields: Arc<std::sync::Mutex<Vec<String>>>,
}

async fn spawn_mock_emby(state: MockEmbyState) -> String {
    let app = Router::new()
        .route(
            "/System/Info",
            get(|State(st): State<MockEmbyState>| async move {
                Json(json!({
                    "ServerName": "MockEmby",
                    "Version": "4.9.1.0",
                    "Id": st.server_id,
                }))
            }),
        )
        .route(
            "/Library/VirtualFolders",
            get(|State(st): State<MockEmbyState>| async move {
                Json(json!([
                    {
                        "Id": "lib-movies",
                        "Guid": "guid-movies",
                        "ItemId": "lib-movies",
                        "Name": "MockMovies",
                        "CollectionType": "movies",
                        "Locations": [st.movie_dir],
                        "LibraryOptions": {}
                    },
                    {
                        "Id": "lib-tv",
                        "Guid": "guid-tv",
                        "ItemId": "lib-tv",
                        "Name": "MockTV",
                        "CollectionType": "tvshows",
                        "Locations": [st.tv_dir],
                        "LibraryOptions": {}
                    },
                    {
                        "Id": "lib-boxsets",
                        "Guid": "guid-boxsets",
                        "ItemId": "lib-boxsets",
                        "Name": "MockCollections",
                        "CollectionType": "boxsets",
                        "Locations": [],
                        "LibraryOptions": {}
                    }
                ]))
            }),
        )
        .route(
            "/Users/Query",
            get(|State(st): State<MockEmbyState>| async move {
                Json(json!({
                    "Items": [
                        {
                            "Id": st.source_admin_id,
                            "Name": st.source_admin_name,
                            "HasPassword": true,
                            "Policy": { "IsAdministrator": true, "EnableAllFolders": true },
                            "Configuration": {}
                        },
                        {
                            "Id": st.source_guest_id,
                            "Name": st.source_guest_name,
                            "HasPassword": true,
                            "Policy": {
                                "IsAdministrator": false,
                                "EnableAllFolders": false,
                                "EnabledFolders": ["guid-movies"],
                                "BlockedMediaFolders": ["guid-tv", "CustomBlockedName"]
                            },
                            "Configuration": {}
                        }
                    ],
                    "TotalRecordCount": 2
                }))
            }),
        )
        .route(
            "/Items",
            get(
                |State(st): State<MockEmbyState>, Query(q): Query<HashMap<String, String>>| async move {
                    if let Some(ids) = q.get("Ids") {
                        let mut out = Vec::new();
                        for id in ids.split(',') {
                            if id == "src-series-1" {
                                out.push(json!({
                                    "Id": "src-series-1",
                                    "Type": "Series",
                                    "ProviderIds": { "Tmdb": st.series_tmdb }
                                }));
                            }
                        }
                        return Json(json!({ "Items": out, "TotalRecordCount": out.len() }));
                    }
                    let parent_id = q.get("ParentId").map(String::as_str).unwrap_or("");
                    let include_types = q.get("IncludeItemTypes").map(String::as_str).unwrap_or("");
                    if parent_id == "lib-movies" {
                        if include_types.contains("Movie") {
                            let items = vec![
                                json!({
                                    "Id": "src-movie-v1",
                                    "Name": "MigMovie",
                                    "Type": "Movie",
                                    "Path": format!("{}/MigMovie/MigMovie.1080p.mkv", st.movie_dir),
                                    "ProductionYear": 2024,
                                    "RunTimeTicks": 72_000_000_000i64,
                                    "ProviderIds": { "Tmdb": st.movie_tmdb }
                                }),
                                json!({
                                    "Id": "src-movie-v2",
                                    "Name": "MigMovie",
                                    "Type": "Movie",
                                    "Path": format!("{}/MigMovie/MigMovie.4K.mkv", st.movie_dir),
                                    "ProductionYear": 2024,
                                    "RunTimeTicks": 72_000_000_000i64,
                                    "ProviderIds": { "Tmdb": st.movie_tmdb }
                                }),
                            ];
                            return Json(json!({ "Items": items, "TotalRecordCount": 2 }));
                        }
                        return Json(json!({ "Items": [], "TotalRecordCount": 0 }));
                    }
                    if parent_id == "lib-tv" {
                        if include_types.contains("Episode") {
                            let items = vec![
                                json!({
                                    "Id": "src-ep-s0e1",
                                    "Name": "Special Pilot",
                                    "Type": "Episode",
                                    "SeriesId": "src-series-1",
                                    "SeriesName": "MigShow",
                                    "ParentId": "src-season-0",
                                    "ParentIndexNumber": 0,
                                    "IndexNumber": 1,
                                    "Path": format!("{}/MigShow/Season 00/MigShow.S00E01.mkv", st.tv_dir),
                                    "RunTimeTicks": 24_000_000_000i64,
                                    "ProviderIds": {}
                                }),
                                json!({
                                    "Id": "src-ep-s1e1",
                                    "Name": "Episode One",
                                    "Type": "Episode",
                                    "SeriesId": "src-series-1",
                                    "SeriesName": "MigShow",
                                    "ParentId": "src-season-1",
                                    "ParentIndexNumber": 1,
                                    "IndexNumber": 1,
                                    "Path": format!("{}/MigShow/Season 01/MigShow.S01E01.mkv", st.tv_dir),
                                    "RunTimeTicks": 30_000_000_000i64,
                                    "ProviderIds": {}
                                }),
                            ];
                            return Json(json!({ "Items": items, "TotalRecordCount": 2 }));
                        }
                        if include_types.contains("Series") {
                            let items = vec![
                                json!({
                                    "Id": "src-series-1",
                                    "Name": "MigShow",
                                    "Type": "Series",
                                    "ProviderIds": { "Tmdb": st.series_tmdb }
                                }),
                                json!({
                                    "Id": "src-season-0",
                                    "Name": "Specials",
                                    "Type": "Season",
                                    "SeriesId": "src-series-1",
                                    "IndexNumber": 0,
                                    "ProviderIds": {}
                                }),
                                json!({
                                    "Id": "src-season-1",
                                    "Name": "Season 1",
                                    "Type": "Season",
                                    "SeriesId": "src-series-1",
                                    "IndexNumber": 1,
                                    "ProviderIds": {}
                                }),
                            ];
                            return Json(json!({ "Items": items, "TotalRecordCount": 3 }));
                        }
                    }
                    if parent_id == "lib-boxsets" {
                        return Json(json!({
                            "Items": [{
                                "Id": "src-boxset-1",
                                "Name": "Mixed Saga Collection",
                                "Type": "BoxSet",
                                "Overview": "Contains both a movie and a series",
                                "ProviderIds": {}
                            }],
                            "TotalRecordCount": 1
                        }));
                    }
                    if parent_id == "src-boxset-1" {
                        return Json(json!({
                            "Items": [
                                {
                                    "Id": "src-movie-v1",
                                    "Type": "Movie",
                                    "Path": format!("{}/MigMovie/MigMovie.1080p.mkv", st.movie_dir),
                                    "ProviderIds": { "Tmdb": st.movie_tmdb }
                                },
                                {
                                    "Id": "src-series-1",
                                    "Type": "Series",
                                    "ProviderIds": { "Tmdb": st.series_tmdb }
                                }
                            ],
                            "TotalRecordCount": 2
                        }));
                    }
                    Json(json!({ "Items": [], "TotalRecordCount": 0 }))
                },
            ),
        )
        .route(
            "/Users/{uid}/Items",
            get(
                |State(st): State<MockEmbyState>,
                 AxumPath(uid): AxumPath<String>,
                 Query(q): Query<HashMap<String, String>>| async move {
                    if let Some(fields) = q.get("Fields") {
                        st.seen_userdata_fields.lock().unwrap().push(fields.clone());
                    }
                    let include_types = q.get("IncludeItemTypes").map(String::as_str).unwrap_or("");
                    if include_types == "Playlist" {
                        if uid == st.source_admin_id {
                            return Json(json!({
                                "Items": [
                                    { "Id": "src-pl-video", "Name": "Weekend Watchlist", "Type": "Playlist", "MediaType": "Video" },
                                    { "Id": "src-pl-audio", "Name": "Audio Only Mix", "Type": "Playlist", "MediaType": "Audio" }
                                ],
                                "TotalRecordCount": 2
                            }));
                        }
                        return Json(json!({ "Items": [], "TotalRecordCount": 0 }));
                    }
                    if include_types == "BoxSet" && q.get("IsFavorite").map(String::as_str) == Some("true") {
                        if uid == st.source_admin_id {
                            return Json(json!({
                                "Items": [{ "Id": "src-boxset-1", "Type": "BoxSet" }],
                                "TotalRecordCount": 1
                            }));
                        }
                        return Json(json!({ "Items": [], "TotalRecordCount": 0 }));
                    }

                    let old_ts = (Utc::now() - ChronoDuration::days(30)).to_rfc3339();
                    let recent_ts = (Utc::now() - ChronoDuration::days(2)).to_rfc3339();

                    if q.get("IsPlayed").map(String::as_str) == Some("true") {
                        // Return BOTH physical versions of MigMovie -> tests PG18 batch dedup!
                        // Plus a deferred unscanned movie to test pre-written provider key.
                        return Json(json!({
                            "Items": [
                                {
                                    "Id": "src-movie-v1",
                                    "Type": "Movie",
                                    "Path": format!("{}/MigMovie/MigMovie.1080p.mkv", st.movie_dir),
                                    "ProviderIds": { "Tmdb": st.movie_tmdb },
                                    "UserData": {
                                        "Played": true,
                                        "PlayCount": 2,
                                        "PlaybackPositionTicks": 0,
                                        "IsFavorite": false,
                                        "LastPlayedDate": old_ts
                                    }
                                },
                                {
                                    "Id": "src-movie-v2",
                                    "Type": "Movie",
                                    "Path": format!("{}/MigMovie/MigMovie.4K.mkv", st.movie_dir),
                                    "ProviderIds": { "Tmdb": st.movie_tmdb },
                                    "UserData": {
                                        "Played": true,
                                        "PlayCount": 3,
                                        "PlaybackPositionTicks": 0,
                                        "IsFavorite": true,
                                        "LastPlayedDate": recent_ts
                                    }
                                },
                                {
                                    "Id": "src-deferred-movie",
                                    "Type": "Movie",
                                    "Path": "/unscanned/Deferred.mkv",
                                    "ProviderIds": { "Tmdb": st.deferred_movie_tmdb },
                                    "UserData": {
                                        "Played": true,
                                        "PlayCount": 1,
                                        "PlaybackPositionTicks": 0,
                                        "IsFavorite": true,
                                        "LastPlayedDate": recent_ts
                                    }
                                }
                            ],
                            "TotalRecordCount": 3
                        }));
                    }
                    if q.get("Filters").map(String::as_str) == Some("IsResumable") {
                        return Json(json!({
                            "Items": [{
                                "Id": "src-ep-s0e1",
                                "Type": "Episode",
                                "SeriesId": "src-series-1",
                                "ParentIndexNumber": 0,
                                "IndexNumber": 1,
                                "Path": format!("{}/MigShow/Season 00/MigShow.S00E01.mkv", st.tv_dir),
                                "ProviderIds": {},
                                "UserData": {
                                    "Played": false,
                                    "PlayCount": 0,
                                    "PlaybackPositionTicks": 9_000_000_000i64,
                                    "IsFavorite": false,
                                    "LastPlayedDate": recent_ts
                                }
                            }],
                            "TotalRecordCount": 1
                        }));
                    }
                    if q.get("IsFavorite").map(String::as_str) == Some("true") {
                        return Json(json!({
                            "Items": [{
                                "Id": "src-series-1",
                                "Type": "Series",
                                "ProviderIds": { "Tmdb": st.series_tmdb },
                                "UserData": {
                                    "Played": false,
                                    "PlayCount": 0,
                                    "PlaybackPositionTicks": 0,
                                    "IsFavorite": true
                                }
                            }],
                            "TotalRecordCount": 1
                        }));
                    }
                    Json(json!({ "Items": [], "TotalRecordCount": 0 }))
                },
            ),
        )
        .route(
            "/Playlists/{pid}/Items",
            get(
                |State(st): State<MockEmbyState>,
                 AxumPath(pid): AxumPath<String>,
                 Query(q): Query<HashMap<String, String>>| async move {
                    if st.fail_playlist_items.load(Ordering::Relaxed) {
                        return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": "boom"})))
                            .into_response();
                    }
                    let start: usize = q
                        .get("StartIndex")
                        .and_then(|s| s.parse().ok())
                        .unwrap_or(0);
                    if pid != "src-pl-video" || start > 0 {
                        return Json(json!({ "Items": [], "TotalRecordCount": 0 })).into_response();
                    }
                    let mut items = vec![
                        json!({
                            "Id": "src-movie-v1",
                            "PlaylistItemId": "pli-1",
                            "Type": "Movie",
                            "Path": format!("{}/MigMovie/MigMovie.1080p.mkv", st.movie_dir),
                            "ProviderIds": { "Tmdb": st.movie_tmdb }
                        }),
                        json!({
                            "Id": "src-ep-s1e1",
                            "PlaylistItemId": "pli-2",
                            "Type": "Episode",
                            "SeriesId": "src-series-1",
                            "ParentIndexNumber": 1,
                            "IndexNumber": 1,
                            "Path": format!("{}/MigShow/Season 01/MigShow.S01E01.mkv", st.tv_dir),
                            "ProviderIds": {}
                        }),
                        // Intentional duplicate movie at end: [Movie, Ep1, Movie]
                        json!({
                            "Id": "src-movie-v1",
                            "PlaylistItemId": "pli-3",
                            "Type": "Movie",
                            "Path": format!("{}/MigMovie/MigMovie.1080p.mkv", st.movie_dir),
                            "ProviderIds": { "Tmdb": st.movie_tmdb }
                        }),
                    ];
                    if st.include_unresolved_playlist_item.load(Ordering::Relaxed) {
                        items.push(json!({
                            "Id": "src-unknown-home-video",
                            "PlaylistItemId": "pli-4",
                            "Type": "Video",
                            "Path": "/unmatched/private.mp4",
                            "ProviderIds": {}
                        }));
                    }
                    let total = items.len();
                    Json(json!({ "Items": items, "TotalRecordCount": total })).into_response()
                },
            ),
        )
        .route(
            "/user_usage_stats/type_filter_list",
            get(|State(st): State<MockEmbyState>| async move {
                if st.has_playback_reporting.load(Ordering::Relaxed) {
                    (StatusCode::OK, Json(json!(["Movie", "Episode"]))).into_response()
                } else {
                    StatusCode::NOT_FOUND.into_response()
                }
            }),
        )
        .route(
            "/user_usage_stats/UserPlaylist",
            get(
                |State(st): State<MockEmbyState>, Query(q): Query<HashMap<String, String>>| async move {
                    if !st.has_playback_reporting.load(Ordering::Relaxed) {
                        return StatusCode::NOT_FOUND.into_response();
                    }
                    let uid = q.get("user_id").cloned().unwrap_or_default();
                    let today = Local::now().format("%Y-%m-%d").to_string();
                    let dur = st.history_duration_secs.load(Ordering::Relaxed);
                    // Include one valid row (numeric item_id matching movie) and one leaked row
                    // belonging to a DIFFERENT user (must be filtered out!).
                    let rows = if uid.eq_ignore_ascii_case(&st.source_admin_id.replace('-', "")) {
                        json!([
                            {
                                "date": today,
                                "time": "20:15:00",
                                "user_id": st.source_admin_id,
                                "item_name": "MigMovie",
                                "item_id": 123456,
                                "item_type": "Movie",
                                "duration": dur.to_string(),
                                "remote_address": "203.0.113.55"
                            },
                            {
                                "date": today,
                                "time": "20:16:00",
                                "user_id": "deadbeefdeadbeefdeadbeefdeadbeef",
                                "item_name": "LeakedOtherUser",
                                "item_id": 999999,
                                "item_type": "Movie",
                                "duration": "300",
                                "remote_address": "198.51.100.1"
                            }
                        ])
                    } else {
                        json!([])
                    };
                    (StatusCode::OK, Json(rows)).into_response()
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

#[tokio::test]
#[ignore]
async fn test_emby_full_migration_libraries_collections_users_userdata_playlists_and_history() {
    let pool = test_pool().await;
    let suffix = Uuid::new_v4().simple().to_string();
    let root = std::env::temp_dir().join(format!("linlang-emby-mig-{suffix}"));
    let movie_dir = root.join("movies");
    let tv_dir = root.join("tv");
    std::fs::create_dir_all(movie_dir.join("MigMovie")).unwrap();
    std::fs::create_dir_all(tv_dir.join("MigShow/Season 00")).unwrap();
    std::fs::create_dir_all(tv_dir.join("MigShow/Season 01")).unwrap();
    std::fs::write(movie_dir.join("MigMovie/MigMovie.1080p.mkv"), b"1080p").unwrap();
    std::fs::write(movie_dir.join("MigMovie/MigMovie.4K.mkv"), b"4k").unwrap();
    std::fs::write(tv_dir.join("MigShow/Season 00/MigShow.S00E01.mkv"), b"s0e1").unwrap();
    std::fs::write(tv_dir.join("MigShow/Season 01/MigShow.S01E01.mkv"), b"s1e1").unwrap();
    let movie_dir_str = movie_dir.to_string_lossy().into_owned();
    let tv_dir_str = tv_dir.to_string_lossy().into_owned();

    let app = TestApp::spawn().await;
    let admin_name = format!("mig_admin_{suffix}");
    let (admin_id, admin_token) = create_and_login_admin(&app, &pool, &admin_name).await;
    let admin_before = emby_db::repo::users::get_by_id(&pool, admin_id)
        .await
        .unwrap()
        .unwrap();

    let source_server_id = format!("src-emby-{suffix}");
    let source_admin_id = Uuid::new_v4().simple().to_string();
    let source_guest_id = Uuid::new_v4().simple().to_string();
    let guest_name = format!("mig_guest_{suffix}");
    let movie_tmdb = unique_tmdb().to_string();
    let series_tmdb = unique_tmdb().to_string();
    let deferred_movie_tmdb = unique_tmdb().to_string();

    let mock_state = MockEmbyState {
        server_id: source_server_id.clone(),
        movie_dir: movie_dir_str.clone(),
        tv_dir: tv_dir_str.clone(),
        movie_tmdb: movie_tmdb.clone(),
        series_tmdb: series_tmdb.clone(),
        deferred_movie_tmdb: deferred_movie_tmdb.clone(),
        source_admin_id: source_admin_id.clone(),
        source_admin_name: admin_name.clone(),
        source_guest_id: source_guest_id.clone(),
        source_guest_name: guest_name.clone(),
        has_playback_reporting: Arc::new(AtomicBool::new(true)),
        history_duration_secs: Arc::new(AtomicI32::new(600)),
        fail_playlist_items: Arc::new(AtomicBool::new(false)),
        include_unresolved_playlist_item: Arc::new(AtomicBool::new(false)),
        seen_userdata_fields: Arc::new(std::sync::Mutex::new(Vec::new())),
    };
    let mock_url = spawn_mock_emby(mock_state.clone()).await;

    // 1. Preview returns libraries, users, existing Linlang users, and PlaybackReportingAvailable=true.
    let preview: Value = app
        .post("/Linlang/Import/Emby/Preview")
        .header("X-Emby-Authorization", emby_auth_header(&admin_token))
        .json(&json!({ "ServerUrl": mock_url, "ApiKey": "mock-key" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(preview["ServerId"], source_server_id);
    assert_eq!(preview["PlaybackReportingAvailable"], true);
    assert!(
        preview["ExistingUsers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|u| u["Id"] == admin_id.to_string())
    );

    // 2. Run full one-click migration!
    let accept_resp = app
        .post("/Linlang/Import/Emby")
        .header("X-Emby-Authorization", emby_auth_header(&admin_token))
        .json(&json!({
            "ServerUrl": mock_url,
            "ApiKey": "mock-key",
            "ExpectedServerId": source_server_id,
            "LibraryIds": ["lib-movies", "lib-tv", "lib-boxsets"],
            "UserIds": [source_admin_id, source_guest_id],
            "ImportAllLibraries": false,
            "ImportAllUsers": false,
            "PathMappings": [
                { "From": movie_dir_str, "To": movie_dir_str },
                { "From": tv_dir_str, "To": tv_dir_str }
            ],
            "UserMappings": [
                { "SourceUserId": source_admin_id, "TargetUserId": admin_id },
                { "SourceUserId": source_guest_id, "TargetUserId": null }
            ],
            "ImportUserData": true,
            "ImportPlaylists": true,
            "ReplaceExistingPlaylists": false,
            "ImportPlaybackHistory": true,
            "PlaybackHistoryDays": 30
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(accept_resp.status(), StatusCode::ACCEPTED);
    let accepted: Value = accept_resp.json().await.unwrap();
    let job_id = accepted["Id"].as_str().unwrap();

    let job = wait_for_job_done(&app, &admin_token, job_id).await;
    assert_eq!(job["State"], "Completed", "job failed: {job:?}");
    assert_eq!(job["Failed"], 0, "unexpected failures: {job:?}");
    assert!(
        mock_state
            .seen_userdata_fields
            .lock()
            .unwrap()
            .iter()
            .any(|f| f.contains("UserDataPlayCount") && f.contains("UserDataLastPlayedDate")),
        "must request Emby 4.8+ UserDataPlayCount & UserDataLastPlayedDate"
    );

    // Verify existing admin account credentials, enabled state, and policy were NOT mutated.
    let admin_after = emby_db::repo::users::get_by_id(&pool, admin_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(admin_after.password_hash, admin_before.password_hash);
    assert_eq!(admin_after.is_disabled, admin_before.is_disabled);
    assert_eq!(admin_after.policy, admin_before.policy);

    // Verify new restricted guest user was created disabled with server-managed source identity
    // and rewritten EnabledFolders / BlockedMediaFolders.
    let guest =
        emby_db::repo::users::find_by_source_identity(&pool, &source_server_id, &source_guest_id)
            .await
            .unwrap()
            .expect("guest must carry server-managed source identity");
    assert!(guest.is_disabled);
    assert_eq!(guest.policy["EnableAllFolders"], false);
    assert_eq!(guest.policy["EnabledFolders"].as_array().unwrap().len(), 1);
    assert!(
        guest.policy["BlockedMediaFolders"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "CustomBlockedName")
    );

    // Verify collection contains BOTH Movie AND Series AND is favorited by admin!
    let collection_id =
        emby_db::repo::collections::id_by_source_identity(&pool, &source_server_id, "src-boxset-1")
            .await
            .unwrap()
            .expect("BoxSet must be imported");
    let col_item_keys: Vec<String> = sqlx::query_scalar(
        "SELECT data_key FROM collection_items WHERE collection_id = $1 ORDER BY sort_order",
    )
    .bind(collection_id)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(col_item_keys.len(), 2);
    assert!(col_item_keys.contains(&format!("movie:tmdb:{movie_tmdb}")));
    assert!(col_item_keys.contains(&format!("series:tmdb:{series_tmdb}")));
    let fav_cols = emby_db::repo::collections::favorite_ids(&pool, admin_id, &[collection_id])
        .await
        .unwrap();
    assert!(fav_cols.contains(&collection_id));

    // Verify watched movie (merged across 2 versions -> play_count=3, favorite=true),
    // Season 0 resumable episode (9_000_000_000 ticks), Series favorite, and deferred movie key!
    let movie_ud: (bool, i32, bool) = sqlx::query_as(
        "SELECT played, play_count, is_favorite FROM user_item_data WHERE user_id = $1 AND data_key = $2",
    )
    .bind(admin_id)
    .bind(format!("movie:tmdb:{movie_tmdb}"))
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(movie_ud, (true, 3, true));

    let ep0_ud: (bool, i64) = sqlx::query_as(
        "SELECT played, playback_position_ticks FROM user_item_data WHERE user_id = $1 AND data_key = $2",
    )
    .bind(admin_id)
    .bind(format!("episode:tmdb:{series_tmdb}:s0:e1"))
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(ep0_ud, (false, 9_000_000_000));

    let series_fav: bool = sqlx::query_scalar(
        "SELECT is_favorite FROM user_item_data WHERE user_id = $1 AND data_key = $2",
    )
    .bind(admin_id)
    .bind(format!("series:tmdb:{series_tmdb}"))
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(series_fav);

    let deferred_ud: (bool, bool) = sqlx::query_as(
        "SELECT played, is_favorite FROM user_item_data WHERE user_id = $1 AND data_key = $2",
    )
    .bind(admin_id)
    .bind(format!("movie:tmdb:{deferred_movie_tmdb}"))
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(deferred_ud, (true, true));

    // Verify personal video playlist preserved exact [Movie, Ep1, Movie] order + duplicates,
    // while Audio playlist was skipped!
    let user_playlists = emby_db::repo::playlists::get_by_user(&pool, admin_id)
        .await
        .unwrap();
    assert_eq!(user_playlists.len(), 1);
    assert_eq!(user_playlists[0].name, "Weekend Watchlist");
    let pl_keys: Vec<String> = sqlx::query_scalar(
        "SELECT data_key FROM playlist_items WHERE playlist_id = $1 ORDER BY sort_order",
    )
    .bind(user_playlists[0].id)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        pl_keys,
        vec![
            format!("movie:tmdb:{movie_tmdb}"),
            format!("episode:tmdb:{series_tmdb}:s1:e1"),
            format!("movie:tmdb:{movie_tmdb}"),
        ]
    );

    // Verify Playback Reporting history imported ONLY admin's row (leaked user filtered out!),
    // with target `user_id_raw`, `playback_method='Unknown'`, and no foreign Emby public_id!
    let admin_raw = emby_db::repo::playback_reporting::uuid_to_raw(admin_id);
    let pr_rows: Vec<(i32, String, String)> = sqlx::query_as(
        "SELECT play_duration_secs, playback_method, item_name FROM playback_activity WHERE user_id_raw = $1",
    )
    .bind(&admin_raw)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(pr_rows.len(), 1);
    assert_eq!(
        pr_rows[0],
        (600, "Unknown".to_string(), "MigMovie".to_string())
    );

    // 3. NON-DESTRUCTIVE RE-RUN VERIFICATION:
    //    - Admin actively marks MigMovie UNPLAYED today (`playback_position_updated_at = NOW()`).
    //    - Admin locally appends an extra entry to Weekend Watchlist.
    //    - Mock Emby increases Playback Reporting duration from 600s -> 1800s.
    //    - Re-run migration WITHOUT explicit UserMapping for guest -> guest auto-resumes via source identity!
    let movie_ver_id: i64 = sqlx::query_scalar(
        "SELECT primary_version_id FROM media_entities WHERE user_data_key = $1 LIMIT 1",
    )
    .bind(format!("movie:tmdb:{movie_tmdb}"))
    .fetch_one(&pool)
    .await
    .unwrap();
    emby_db::repo::playstate::mark_unplayed(&pool, admin_id, movie_ver_id)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO playlist_items (playlist_id, entry_id, data_key, sort_order) VALUES ($1, 99, 'movie:tmdb:999999', 99)",
    )
    .bind(user_playlists[0].id)
    .execute(&pool)
    .await
    .unwrap();
    mock_state
        .history_duration_secs
        .store(1800, Ordering::Relaxed);

    let rerun_resp = app
        .post("/Linlang/Import/Emby")
        .header("X-Emby-Authorization", emby_auth_header(&admin_token))
        .json(&json!({
            "ServerUrl": mock_url,
            "ApiKey": "mock-key",
            "ExpectedServerId": source_server_id,
            "LibraryIds": ["lib-boxsets"],
            "UserIds": [source_admin_id, source_guest_id],
            "UserMappings": [
                { "SourceUserId": source_admin_id, "TargetUserId": admin_id }
            ],
            "PathMappings": [
                { "From": movie_dir_str, "To": movie_dir_str },
                { "From": tv_dir_str, "To": tv_dir_str }
            ],
            "ImportUserData": true,
            "ImportPlaylists": true,
            "ReplaceExistingPlaylists": false,
            "ImportPlaybackHistory": true,
            "PlaybackHistoryDays": 30
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(rerun_resp.status(), StatusCode::ACCEPTED);
    let rerun_job = wait_for_job_done(
        &app,
        &admin_token,
        rerun_resp.json::<Value>().await.unwrap()["Id"]
            .as_str()
            .unwrap(),
    )
    .await;
    assert_eq!(
        rerun_job["State"], "Completed",
        "rerun failed: {rerun_job:?}"
    );
    // Guest user was auto-linked via server-managed source identity (2 linked users total).
    assert_eq!(rerun_job["SummaryJson"]["Users"]["Linked"], 2);

    // Actively unplayed movie MUST remain unplayed with play_count = 0!
    let movie_ud_after: (bool, i32) = sqlx::query_as(
        "SELECT played, play_count FROM user_item_data WHERE user_id = $1 AND data_key = $2",
    )
    .bind(admin_id)
    .bind(format!("movie:tmdb:{movie_tmdb}"))
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        movie_ud_after,
        (false, 0),
        "older source watch must NEVER overwrite manual Mark Unplayed"
    );

    // Existing playlist MUST preserve local edit (4 items) when ReplaceExistingPlaylists=false!
    let pl_count_after: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM playlist_items WHERE playlist_id = $1")
            .bind(user_playlists[0].id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(pl_count_after, 4);

    // Playback Reporting row MUST NOT duplicate and MUST update duration 600 -> 1800!
    let pr_rows_after: Vec<i32> = sqlx::query_scalar(
        "SELECT play_duration_secs FROM playback_activity WHERE user_id_raw = $1",
    )
    .bind(&admin_raw)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(pr_rows_after, vec![1800]);

    // 4. Incomplete playlist re-run protection: even with ReplaceExistingPlaylists=true,
    //    if Mock Emby fails with 500 OR returns an unresolvable item, existing playlist stays intact!
    mock_state
        .fail_playlist_items
        .store(true, Ordering::Relaxed);
    let fail_pl_resp = app
        .post("/Linlang/Import/Emby")
        .header("X-Emby-Authorization", emby_auth_header(&admin_token))
        .json(&json!({
            "ServerUrl": mock_url,
            "ApiKey": "mock-key",
            "UserIds": [source_admin_id],
            "UserMappings": [{ "SourceUserId": source_admin_id, "TargetUserId": admin_id }],
            "ImportPlaylists": true,
            "ReplaceExistingPlaylists": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(fail_pl_resp.status(), StatusCode::ACCEPTED);
    let failed_playlist = wait_for_job_done(
        &app,
        &admin_token,
        fail_pl_resp.json::<Value>().await.unwrap()["Id"]
            .as_str()
            .unwrap(),
    )
    .await;
    assert_eq!(failed_playlist["Failed"], 1);
    assert_eq!(failed_playlist["SummaryJson"]["Playlists"]["Failed"], 1);
    let failures = failed_playlist["SummaryJson"]["Failures"]
        .as_array()
        .unwrap();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0]["Stage"], "playlist");
    assert_eq!(
        failures[0]["ItemName"],
        format!("{admin_name} / Weekend Watchlist")
    );
    assert_eq!(failures[0]["ItemType"], "Playlist");
    assert!(failures[0].get("LibraryName").is_none());
    let pl_count_after_500: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM playlist_items WHERE playlist_id = $1")
            .bind(user_playlists[0].id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(pl_count_after_500, 4);

    mock_state
        .fail_playlist_items
        .store(false, Ordering::Relaxed);
    mock_state
        .include_unresolved_playlist_item
        .store(true, Ordering::Relaxed);
    let partial_pl_resp = app
        .post("/Linlang/Import/Emby")
        .header("X-Emby-Authorization", emby_auth_header(&admin_token))
        .json(&json!({
            "ServerUrl": mock_url,
            "ApiKey": "mock-key",
            "UserIds": [source_admin_id],
            "UserMappings": [{ "SourceUserId": source_admin_id, "TargetUserId": admin_id }],
            "ImportPlaylists": true,
            "ReplaceExistingPlaylists": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(partial_pl_resp.status(), StatusCode::ACCEPTED);
    let _ = wait_for_job_done(
        &app,
        &admin_token,
        partial_pl_resp.json::<Value>().await.unwrap()["Id"]
            .as_str()
            .unwrap(),
    )
    .await;
    let pl_count_after_unresolved: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM playlist_items WHERE playlist_id = $1")
            .bind(user_playlists[0].id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        pl_count_after_unresolved, 4,
        "unresolved source member must prevent overwriting existing playlist"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
#[ignore]
async fn test_emby_migration_sync_validation_expected_server_id_and_no_pr_plugin() {
    let app = TestApp::spawn().await;
    let pool = test_pool().await;
    let suffix = Uuid::new_v4().simple().to_string();
    let (admin_id, admin_token) =
        create_and_login_admin(&app, &pool, &format!("mig_val_{suffix}")).await;

    let mock_state = MockEmbyState {
        server_id: format!("src-no-pr-{suffix}"),
        movie_dir: "/unused/movies".into(),
        tv_dir: "/unused/tv".into(),
        movie_tmdb: unique_tmdb().to_string(),
        series_tmdb: unique_tmdb().to_string(),
        deferred_movie_tmdb: unique_tmdb().to_string(),
        source_admin_id: Uuid::new_v4().simple().to_string(),
        source_admin_name: format!("src_admin_{suffix}"),
        source_guest_id: Uuid::new_v4().simple().to_string(),
        source_guest_name: format!("src_guest_{suffix}"),
        has_playback_reporting: Arc::new(AtomicBool::new(false)),
        history_duration_secs: Arc::new(AtomicI32::new(60)),
        fail_playlist_items: Arc::new(AtomicBool::new(false)),
        include_unresolved_playlist_item: Arc::new(AtomicBool::new(false)),
        seen_userdata_fields: Arc::new(std::sync::Mutex::new(Vec::new())),
    };
    let mock_url = spawn_mock_emby(mock_state.clone()).await;

    // 1. Preview gracefully reports PlaybackReportingAvailable=false when plugin returns 404.
    let preview: Value = app
        .post("/Linlang/Import/Emby/Preview")
        .header("X-Emby-Authorization", emby_auth_header(&admin_token))
        .json(&json!({ "ServerUrl": mock_url, "ApiKey": "mock-key" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(preview["PlaybackReportingAvailable"], false);

    // 2. Synchronous 400 validation checks before job creation:
    // (a) Duplicate target user mapping
    let r = app
        .post("/Linlang/Import/Emby")
        .header("X-Emby-Authorization", emby_auth_header(&admin_token))
        .json(&json!({
            "ServerUrl": mock_url,
            "ApiKey": "mock-key",
            "UserIds": [mock_state.source_admin_id, mock_state.source_guest_id],
            "UserMappings": [
                { "SourceUserId": mock_state.source_admin_id, "TargetUserId": admin_id },
                { "SourceUserId": mock_state.source_guest_id, "TargetUserId": admin_id }
            ],
            "ImportUserData": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);

    // (b) Non-existent target user UUID
    let r = app
        .post("/Linlang/Import/Emby")
        .header("X-Emby-Authorization", emby_auth_header(&admin_token))
        .json(&json!({
            "ServerUrl": mock_url,
            "ApiKey": "mock-key",
            "UserIds": [mock_state.source_admin_id],
            "UserMappings": [
                { "SourceUserId": mock_state.source_admin_id, "TargetUserId": Uuid::new_v4() }
            ],
            "ImportUserData": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);

    // (c) User data toggle without any selected user
    let r = app
        .post("/Linlang/Import/Emby")
        .header("X-Emby-Authorization", emby_auth_header(&admin_token))
        .json(&json!({
            "ServerUrl": mock_url,
            "ApiKey": "mock-key",
            "LibraryIds": ["lib-boxsets"],
            "ImportUserData": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);

    // 3. ExpectedServerId drift aborts job cleanly without writing user data!
    let drift_resp = app
        .post("/Linlang/Import/Emby")
        .header("X-Emby-Authorization", emby_auth_header(&admin_token))
        .json(&json!({
            "ServerUrl": mock_url,
            "ApiKey": "mock-key",
            "ExpectedServerId": "wrong-server-id",
            "UserIds": [mock_state.source_admin_id],
            "UserMappings": [
                { "SourceUserId": mock_state.source_admin_id, "TargetUserId": admin_id }
            ],
            "ImportUserData": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(drift_resp.status(), StatusCode::ACCEPTED);
    let drift_job = wait_for_job_done(
        &app,
        &admin_token,
        drift_resp.json::<Value>().await.unwrap()["Id"]
            .as_str()
            .unwrap(),
    )
    .await;
    assert_eq!(drift_job["State"], "Failed");
    assert!(drift_job["Error"].as_str().unwrap_or("").contains("不一致"));
}

#[tokio::test]
#[ignore]
async fn test_emby_migration_rejects_explicit_and_autoresume_user_collision() {
    let app = TestApp::spawn().await;
    let pool = test_pool().await;
    let suffix = Uuid::new_v4().simple().to_string();
    let (_, admin_token) =
        create_and_login_admin(&app, &pool, &format!("mig_col_adm_{suffix}")).await;

    let source_server_id = format!("src-col-srv-{suffix}");
    let source_user_a = format!("src-user-a-{suffix}");
    let source_user_b = format!("src-user-b-{suffix}");
    let tmdb_a = unique_tmdb().to_string();
    let tmdb_b = unique_tmdb().to_string();

    // Pre-create local user X previously imported from source_user_a on source_server_id.
    let local_x = emby_db::repo::users::insert_imported(
        &pool,
        &format!("imported_a_{suffix}"),
        "pw",
        &json!({ "IsAdministrator": false, "IsDisabled": true }),
        &json!({}),
        &source_server_id,
        &source_user_a,
    )
    .await
    .unwrap();

    // Minimal Mock Emby with users A and B having distinct watched movies.
    let srv_id = source_server_id.clone();
    let uid_a = source_user_a.clone();
    let uid_b = source_user_b.clone();
    let t_a = tmdb_a.clone();
    let t_b = tmdb_b.clone();
    let router = Router::new()
        .route(
            "/System/Info",
            get(move || {
                let id = srv_id.clone();
                async move { Json(json!({ "Id": id, "ServerName": "ColSrc", "Version": "4.10.3.0" })) }
            }),
        )
        .route(
            "/Library/VirtualFolders",
            get(|| async { Json(json!([])) }),
        )
        .route(
            "/Users/Query",
            get({
                let uid_a = uid_a.clone();
                let uid_b = uid_b.clone();
                move || {
                    let uid_a = uid_a.clone();
                    let uid_b = uid_b.clone();
                    async move {
                        Json(json!({
                            "Items": [
                                { "Id": uid_a, "Name": "UserA", "Policy": {}, "Configuration": {} },
                                { "Id": uid_b, "Name": "UserB", "Policy": {}, "Configuration": {} }
                            ],
                            "TotalRecordCount": 2
                        }))
                    }
                }
            }),
        )
        .route(
            "/user_usage_stats/UserPlaylist",
            get(|| async { StatusCode::NOT_FOUND }),
        )
        .route(
            "/Users/{uid}/Items",
            get(move |AxumPath(uid): AxumPath<String>, Query(q): Query<HashMap<String, String>>| {
                let uid_a = uid_a.clone();
                let uid_b = uid_b.clone();
                let t_a = t_a.clone();
                let t_b = t_b.clone();
                async move {
                    if q.get("IsPlayed").map(String::as_str) == Some("true") {
                        if uid == uid_a {
                            return Json(json!({
                                "Items": [{
                                    "Id": "m-a", "Name": "MovieA", "Type": "Movie",
                                    "ProviderIds": { "Tmdb": t_a },
                                    "UserData": { "Played": true, "PlayCount": 1 }
                                }],
                                "TotalRecordCount": 1
                            }));
                        }
                        if uid == uid_b {
                            return Json(json!({
                                "Items": [{
                                    "Id": "m-b", "Name": "MovieB", "Type": "Movie",
                                    "ProviderIds": { "Tmdb": t_b },
                                    "UserData": { "Played": true, "PlayCount": 1 }
                                }],
                                "TotalRecordCount": 1
                            }));
                        }
                    }
                    Json(json!({ "Items": [], "TotalRecordCount": 0 }))
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    // Select both A (unmapped -> auto-resume to local_x) and B (explicitly mapped to local_x).
    let resp = app
        .post("/Linlang/Import/Emby")
        .header("X-Emby-Authorization", emby_auth_header(&admin_token))
        .json(&json!({
            "ServerUrl": mock_url,
            "ApiKey": "mock-key",
            "UserIds": [source_user_a, source_user_b],
            "UserMappings": [
                { "SourceUserId": source_user_b, "TargetUserId": local_x }
            ],
            "ImportUserData": true
        }))
        .send()
        .await
        .unwrap();

    // Must fail either synchronously (400) or immediately in job before writing ANY user data!
    if resp.status() == StatusCode::ACCEPTED {
        let job_id = resp.json::<Value>().await.unwrap()["Id"]
            .as_str()
            .unwrap()
            .to_string();
        let job = wait_for_job_done(&app, &admin_token, &job_id).await;
        assert_eq!(
            job["State"], "Failed",
            "explicit + auto-resume collision into same local user must fail"
        );
    } else {
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    let leaked_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM user_item_data WHERE user_id = $1 AND data_key IN ($2, $3)",
    )
    .bind(local_x)
    .bind(format!("movie:tmdb:{tmdb_a}"))
    .bind(format!("movie:tmdb:{tmdb_b}"))
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        leaked_count, 0,
        "collision must abort before writing any user data into local_x"
    );
}

#[tokio::test]
#[ignore]
async fn test_emby_migration_preserves_containers_on_post_lock_missing_and_malformed_dto() {
    let app = TestApp::spawn().await;
    let pool = test_pool().await;
    let suffix = Uuid::new_v4().simple().to_string();
    let (admin_id, admin_token) =
        create_and_login_admin(&app, &pool, &format!("mig_cnt_{suffix}")).await;

    let lib_id = emby_db::repo::libraries::insert(
        &pool,
        &format!("CntLib_{suffix}"),
        "movies",
        &json!([format!("/tmp/cnt_{suffix}")]),
        &json!({}),
    )
    .await
    .unwrap();
    let tmdb1 = unique_tmdb().to_string();
    let tmdb2 = unique_tmdb().to_string();
    let m1 = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            library_id: lib_id,
            item_type: "Movie".into(),
            name: "Movie One".into(),
            sort_name: Some("movie one".into()),
            path: Some(format!("/tmp/cnt_{suffix}/m1.mkv")),
            production_year: Some(2020),
            run_time_ticks: Some(1_000_000),
            provider_ids: json!({ "Tmdb": tmdb1 }),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let m2 = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            library_id: lib_id,
            item_type: "Movie".into(),
            name: "Movie Two".into(),
            sort_name: Some("movie two".into()),
            path: Some(format!("/tmp/cnt_{suffix}/m2.mkv")),
            production_year: Some(2021),
            run_time_ticks: Some(1_000_000),
            provider_ids: json!({ "Tmdb": tmdb2 }),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let source_server_id = format!("src-cnt-srv-{suffix}");
    let refs_full = vec![
        emby_db::repo::user_data_key::ResolvedMediaRef::local(m1),
        emby_db::repo::user_data_key::ResolvedMediaRef::local(m2),
    ];
    let col_outcome = emby_db::repo::collections::upsert_imported_with_refs(
        &pool,
        &source_server_id,
        "col-1",
        "Existing Col",
        None,
        &json!({}),
        false,
        &refs_full,
        true,
    )
    .await
    .unwrap();
    let col_id = col_outcome.id();
    let pl_outcome = emby_db::repo::playlists::upsert_imported_with_refs(
        &pool,
        admin_id,
        &source_server_id,
        "pl-1",
        "Existing PL",
        Some("Video"),
        &[
            emby_db::repo::user_data_key::ResolvedMediaRef::local(m1),
            emby_db::repo::user_data_key::ResolvedMediaRef::local(m2),
            emby_db::repo::user_data_key::ResolvedMediaRef::local(m1),
        ],
        true,
        false,
    )
    .await
    .unwrap();
    let pl_id = match pl_outcome {
        emby_db::repo::playlists::PlaylistUpsertOutcome::Created {
            id, member_count, ..
        } => {
            assert_eq!(member_count, 3);
            id
        }
        other => panic!("expected Created, got {other:?}"),
    };

    // (a) Post-lock missing version (simulating concurrent delete between outside resolution and DB tx):
    // must NOT wipe M2 from existing collection or playlist!
    let refs_with_vanished = vec![
        emby_db::repo::user_data_key::ResolvedMediaRef::local(m1),
        emby_db::repo::user_data_key::ResolvedMediaRef::local(999_999_999),
    ];
    let col_retry = emby_db::repo::collections::upsert_imported_with_refs(
        &pool,
        &source_server_id,
        "col-1",
        "Existing Col",
        None,
        &json!({}),
        false,
        &refs_with_vanished,
        true,
    )
    .await
    .unwrap();
    assert_eq!(
        col_retry,
        emby_db::repo::collections::CollectionUpsertOutcome::PreservedIncomplete { id: col_id }
    );
    let col_members: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM collection_items WHERE collection_id = $1")
            .bind(col_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        col_members, 2,
        "post-lock missing member must preserve existing collection members"
    );

    let pl_retry = emby_db::repo::playlists::upsert_imported_with_refs(
        &pool,
        admin_id,
        &source_server_id,
        "pl-1",
        "Existing PL",
        Some("Video"),
        &refs_with_vanished,
        true,
        false,
    )
    .await
    .unwrap();
    assert_eq!(
        pl_retry,
        emby_db::repo::playlists::PlaylistUpsertOutcome::PreservedIncomplete { id: pl_id }
    );
    let pl_members: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM playlist_items WHERE playlist_id = $1")
            .bind(pl_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        pl_members, 3,
        "post-lock missing member must preserve existing playlist members"
    );

    // (b) Malformed DTO (member missing Id) in Mock Emby playlist items with ReplaceExistingPlaylists=true
    // must also preserve existing 3 playlist items!
    let srv_id = source_server_id.clone();
    let src_uid = format!("src-cnt-u-{suffix}");
    let t1 = tmdb1.clone();
    let router = Router::new()
        .route(
            "/System/Info",
            get(move || {
                let id = srv_id.clone();
                async move { Json(json!({ "Id": id, "ServerName": "CntSrc", "Version": "4.10.3.0" })) }
            }),
        )
        .route("/Library/VirtualFolders", get(|| async { Json(json!([])) }))
        .route(
            "/Users/Query",
            get({
                let src_uid = src_uid.clone();
                move || {
                    let src_uid = src_uid.clone();
                    async move {
                        Json(json!({
                            "Items": [{ "Id": src_uid, "Name": "U", "Policy": {}, "Configuration": {} }],
                            "TotalRecordCount": 1
                        }))
                    }
                }
            }),
        )
        .route(
            "/user_usage_stats/UserPlaylist",
            get(|| async { StatusCode::NOT_FOUND }),
        )
        .route(
            "/Users/{uid}/Items",
            get(|Query(q): Query<HashMap<String, String>>| async move {
                if q.get("IncludeItemTypes").map(String::as_str) == Some("Playlist") {
                    return Json(json!({
                        "Items": [{ "Id": "pl-1", "Name": "Existing PL", "MediaType": "Video" }],
                        "TotalRecordCount": 1
                    }));
                }
                Json(json!({ "Items": [], "TotalRecordCount": 0 }))
            }),
        )
        .route(
            "/Playlists/{pid}/Items",
            get(move || {
                let t1 = t1.clone();
                async move {
                    Json(json!({
                        "Items": [
                            { "Id": "src-m1", "Type": "Movie", "ProviderIds": { "Tmdb": t1 } },
                            { "Type": "Movie", "Name": "Malformed missing Id" }
                        ],
                        "TotalRecordCount": 2
                    }))
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    let resp = app
        .post("/Linlang/Import/Emby")
        .header("X-Emby-Authorization", emby_auth_header(&admin_token))
        .json(&json!({
            "ServerUrl": mock_url,
            "ApiKey": "mock-key",
            "UserIds": [src_uid],
            "UserMappings": [{ "SourceUserId": src_uid, "TargetUserId": admin_id }],
            "ImportPlaylists": true,
            "ReplaceExistingPlaylists": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    let job_id = resp.json::<Value>().await.unwrap()["Id"]
        .as_str()
        .unwrap()
        .to_string();
    let _ = wait_for_job_done(&app, &admin_token, &job_id).await;

    let pl_members_after: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM playlist_items WHERE playlist_id = $1")
            .bind(pl_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        pl_members_after, 3,
        "malformed playlist member missing Id must prevent overwriting existing playlist"
    );
}

#[tokio::test]
#[ignore]
async fn test_emby_migration_locked_deferred_ambiguity_skips_prewrite() {
    let _app = TestApp::spawn().await;
    let pool = test_pool().await;
    let suffix = Uuid::new_v4().simple().to_string();
    let lib_a = emby_db::repo::libraries::insert(
        &pool,
        &format!("AmbLibA_{suffix}"),
        "movies",
        &json!([format!("/tmp/amb_a_{suffix}")]),
        &json!({}),
    )
    .await
    .unwrap();
    let lib_b = emby_db::repo::libraries::insert(
        &pool,
        &format!("AmbLibB_{suffix}"),
        "movies",
        &json!([format!("/tmp/amb_b_{suffix}")]),
        &json!({}),
    )
    .await
    .unwrap();

    let shared_imdb = format!("tt{}", unique_tmdb());
    let tmdb_a = unique_tmdb().to_string();
    let tmdb_b = unique_tmdb().to_string();

    for (lib_id, name, path, tmdb) in [
        (
            lib_a,
            "AmbMovieA",
            format!("/tmp/amb_a_{suffix}/a.mkv"),
            tmdb_a,
        ),
        (
            lib_b,
            "AmbMovieB",
            format!("/tmp/amb_b_{suffix}/b.mkv"),
            tmdb_b,
        ),
    ] {
        let ver_id = emby_db::repo::items::insert(
            &pool,
            &emby_db::repo::items::MediaItemInsert {
                library_id: lib_id,
                item_type: "Movie".into(),
                name: name.into(),
                sort_name: Some(name.to_ascii_lowercase()),
                path: Some(path),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        emby_db::repo::items::update_metadata(
            &pool,
            ver_id,
            &emby_db::repo::items::MediaItemUpdate {
                provider_ids: Some(json!({ "Imdb": shared_imdb, "Tmdb": tmdb })),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    }

    // Two distinct local UDKs exist for the same IMDb ID.
    // Under lock, resolve_media_refs_locked MUST detect ambiguity and return None
    // (NOT fall back to pre-writing `movie:imdb:{shared_imdb}`).
    let mut tx = pool.begin().await.unwrap();
    let resolved = emby_db::repo::user_data_key::resolve_media_refs_locked(
        &mut tx,
        &[
            emby_db::repo::user_data_key::ResolvedMediaRef::DeferredProviderKey {
                canonical_key: format!("movie:imdb:{shared_imdb}"),
                media_type: "Movie".into(),
                lookup_providers: vec![("imdb".into(), shared_imdb.clone())],
                item_providers: vec![("imdb".into(), shared_imdb.clone())],
                parent_index_number: None,
                index_number: None,
            },
        ],
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(
        resolved,
        vec![None],
        "ambiguous landed entities under lock must return None instead of pre-writing canonical_key"
    );
}

#[tokio::test]
#[ignore]
async fn test_emby_migration_deferred_attach_preserves_manual_mark_unplayed_zero_count_and_null_date()
 {
    let _app = TestApp::spawn().await;
    let pool = test_pool().await;
    let suffix = Uuid::new_v4().simple().to_string();
    let user_id = emby_db::repo::users::insert(
        &pool,
        &format!("def_unp_{suffix}"),
        "",
        &json!({ "IsAdministrator": false, "IsDisabled": false }),
        &json!({}),
    )
    .await
    .unwrap();
    let lib_id = emby_db::repo::libraries::insert(
        &pool,
        &format!("DefLib_{suffix}"),
        "movies",
        &json!([format!("/tmp/def_{suffix}")]),
        &json!({}),
    )
    .await
    .unwrap();

    // 1. Local unscraped movie starts with an `entity:*` key.
    let movie_ver = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            library_id: lib_id,
            item_type: "Movie".into(),
            name: "UnscrapedFilm".into(),
            sort_name: Some("unscrapedfilm".into()),
            path: Some(format!("/tmp/def_{suffix}/film.mkv")),
            provider_ids: json!({}),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let old_key: String = sqlx::query_scalar(
        "SELECT me.user_data_key FROM media_versions mv JOIN media_entities me ON me.id = mv.entity_id WHERE mv.id = $1",
    )
    .bind(movie_ver)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(old_key.starts_with("entity:"));

    // 2. User explicitly Marks Unplayed at NOW() -> played=false, play_count=0, last_played_date=NULL, playback_position_updated_at=NOW().
    emby_db::repo::playstate::mark_unplayed(&pool, user_id, movie_ver)
        .await
        .unwrap();

    // 3. Migration pre-writes an older watched + favorited record onto deferred `movie:tmdb:{tmdb}`.
    let tmdb = unique_tmdb().to_string();
    let target_key = format!("movie:tmdb:{tmdb}");
    let older_ts = Utc::now() - ChronoDuration::days(1);
    emby_db::repo::playstate::merge_imported_user_data_batch(
        &pool,
        user_id,
        &[emby_db::repo::playstate::ImportedUserItemData {
            media_ref: emby_db::repo::user_data_key::ResolvedMediaRef::DeferredProviderKey {
                canonical_key: target_key.clone(),
                media_type: "Movie".into(),
                lookup_providers: vec![("tmdb".into(), tmdb.clone())],
                item_providers: vec![("tmdb".into(), tmdb.clone())],
                parent_index_number: None,
                index_number: None,
            },
            played: true,
            play_count: 5,
            playback_position_ticks: 0,
            is_favorite: true,
            last_played_date: Some(older_ts),
            rating: None,
            hide_from_resume: None,
        }],
    )
    .await
    .unwrap();

    // 4. Subsequent scraping promotes `old_key` -> `target_key` via `merge_content_keys_in_tx`.
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("UPDATE media_entities SET user_data_key = $1 WHERE user_data_key = $2")
        .bind(&target_key)
        .bind(&old_key)
        .execute(&mut *tx)
        .await
        .unwrap();
    emby_db::repo::user_data_key::merge_content_keys_in_tx(
        &mut tx,
        &[old_key],
        std::slice::from_ref(&target_key),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    // 5. Final state MUST preserve manual Mark Unplayed (played=false, play_count=0, last_played_date=NULL)
    //    while merging is_favorite=true!
    let row: (bool, i32, i64, bool, Option<chrono::DateTime<Utc>>) = sqlx::query_as(
        "SELECT played, play_count, playback_position_ticks, is_favorite, last_played_date
           FROM user_item_data WHERE user_id = $1 AND data_key = $2",
    )
    .bind(user_id)
    .bind(&target_key)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(!row.0, "manual Mark Unplayed must keep played=false");
    assert_eq!(
        row.1, 0,
        "manual Mark Unplayed must NOT resurrect old play_count=5"
    );
    assert_eq!(row.2, 0);
    assert!(row.3, "is_favorite must still merge incrementally");
    assert_eq!(
        row.4, None,
        "manual Mark Unplayed must NOT resurrect old last_played_date"
    );
}

#[tokio::test]
#[ignore]
async fn test_emby_migration_cross_chunk_same_udk_preserves_max_play_count() {
    let app = TestApp::spawn().await;
    let pool = test_pool().await;
    let suffix = Uuid::new_v4().simple().to_string();
    let (admin_id, admin_token) =
        create_and_login_admin(&app, &pool, &format!("mig_chunk_{suffix}")).await;

    let shared_tmdb = unique_tmdb().to_string();
    let older_ts = (Utc::now() - ChronoDuration::days(10)).to_rfc3339();
    let newer_ts = (Utc::now() - ChronoDuration::days(1)).to_rfc3339();
    let src_uid = format!("src-chunk-u-{suffix}");
    let srv_id = format!("src-chunk-srv-{suffix}");

    // Build 260 items: 2 versions of `shared_tmdb` (older play_count=10, newer play_count=2)
    // plus 258 filler items so arbitrary HashMap order splits across 200-item chunks.
    let mut items_list = Vec::with_capacity(260);
    items_list.push(json!({
        "Id": "ver-newer",
        "Name": "SharedMovie Newer",
        "Type": "Movie",
        "ProviderIds": { "Tmdb": shared_tmdb },
        "UserData": {
            "Played": true,
            "PlayCount": 2,
            "PlaybackPositionTicks": 0,
            "LastPlayedDate": newer_ts
        }
    }));
    for i in 0..258 {
        items_list.push(json!({
            "Id": format!("filler-{i}"),
            "Name": format!("Filler {i}"),
            "Type": "Movie",
            "ProviderIds": { "Tmdb": format!("{}", 800_000_000 + i) },
            "UserData": { "Played": true, "PlayCount": 1, "LastPlayedDate": older_ts }
        }));
    }
    items_list.push(json!({
        "Id": "ver-older",
        "Name": "SharedMovie Older",
        "Type": "Movie",
        "ProviderIds": { "Tmdb": shared_tmdb },
        "UserData": {
            "Played": true,
            "PlayCount": 10,
            "PlaybackPositionTicks": 0,
            "LastPlayedDate": older_ts
        }
    }));
    let items_arc = Arc::new(items_list);

    let router = Router::new()
        .route(
            "/System/Info",
            get({
                let srv_id = srv_id.clone();
                move || {
                    let id = srv_id.clone();
                    async move { Json(json!({ "Id": id, "ServerName": "ChunkSrc", "Version": "4.10.3.0" })) }
                }
            }),
        )
        .route("/Library/VirtualFolders", get(|| async { Json(json!([])) }))
        .route(
            "/Users/Query",
            get({
                let src_uid = src_uid.clone();
                move || {
                    let src_uid = src_uid.clone();
                    async move {
                        Json(json!({
                            "Items": [{ "Id": src_uid, "Name": "U", "Policy": {}, "Configuration": {} }],
                            "TotalRecordCount": 1
                        }))
                    }
                }
            }),
        )
        .route(
            "/user_usage_stats/UserPlaylist",
            get(|| async { StatusCode::NOT_FOUND }),
        )
        .route(
            "/Users/{uid}/Items",
            get({
                let items_arc = Arc::clone(&items_arc);
                move |Query(q): Query<HashMap<String, String>>| {
                    let items_arc = Arc::clone(&items_arc);
                    async move {
                        if q.get("IsPlayed").map(String::as_str) == Some("true") {
                            let start: usize = q
                                .get("StartIndex")
                                .and_then(|v| v.parse().ok())
                                .unwrap_or(0);
                            let limit: usize = q
                                .get("Limit")
                                .and_then(|v| v.parse().ok())
                                .unwrap_or(250);
                            let slice: Vec<Value> = items_arc
                                .iter()
                                .skip(start)
                                .take(limit)
                                .cloned()
                                .collect();
                            return Json(json!({
                                "Items": slice,
                                "TotalRecordCount": items_arc.len()
                            }));
                        }
                        Json(json!({ "Items": [], "TotalRecordCount": 0 }))
                    }
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    // Run 3 times in fresh user accounts (or once; check deterministic grouping across chunks):
    // Wait: because HashMap iteration is randomized per run, checking deterministic play_count == 10
    // across 3 isolated runs catches random chunk splits reliably!
    for run in 0..3 {
        let uid = if run == 0 {
            admin_id
        } else {
            emby_db::repo::users::insert(
                &pool,
                &format!("mig_chunk_u{run}_{suffix}"),
                "",
                &json!({ "IsAdministrator": false, "IsDisabled": false }),
                &json!({}),
            )
            .await
            .unwrap()
        };
        let resp = app
            .post("/Linlang/Import/Emby")
            .header("X-Emby-Authorization", emby_auth_header(&admin_token))
            .json(&json!({
                "ServerUrl": mock_url,
                "ApiKey": "mock-key",
                "UserIds": [src_uid],
                "UserMappings": [{ "SourceUserId": src_uid, "TargetUserId": uid }],
                "ImportUserData": true
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::ACCEPTED);
        let job_id = resp.json::<Value>().await.unwrap()["Id"]
            .as_str()
            .unwrap()
            .to_string();
        let job = wait_for_job_done(&app, &admin_token, &job_id).await;
        assert_eq!(job["State"], "Completed");

        let play_count: i32 = sqlx::query_scalar(
            "SELECT play_count FROM user_item_data WHERE user_id = $1 AND data_key = $2",
        )
        .bind(uid)
        .bind(format!("movie:tmdb:{shared_tmdb}"))
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            play_count, 10,
            "run {run}: same-UDK versions split across 200-item chunks must preserve max play_count=10"
        );
    }
}

#[tokio::test]
#[ignore]
async fn test_emby_migration_episode_child_provider_conflict_is_rejected() {
    let app = TestApp::spawn().await;
    let pool = test_pool().await;
    let suffix = Uuid::new_v4().simple().to_string();
    let (admin_id, admin_token) =
        create_and_login_admin(&app, &pool, &format!("mig_ep_conf_{suffix}")).await;

    let lib_id = emby_db::repo::libraries::insert(
        &pool,
        &format!("EpConfLib_{suffix}"),
        "tvshows",
        &json!([format!("/tmp/ep_conf_{suffix}")]),
        &json!({}),
    )
    .await
    .unwrap();
    let series_tmdb = unique_tmdb().to_string();
    let local_ep_tmdb = unique_tmdb().to_string();
    let src_ep_tmdb = unique_tmdb().to_string();

    let series_id = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            library_id: lib_id,
            item_type: "Series".into(),
            name: "ConfShow".into(),
            sort_name: Some("confshow".into()),
            path: Some(format!("/tmp/ep_conf_{suffix}/ConfShow")),
            is_folder: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    emby_db::repo::items::update_metadata(
        &pool,
        series_id,
        &emby_db::repo::items::MediaItemUpdate {
            provider_ids: Some(json!({ "Tmdb": series_tmdb })),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let season_id = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            library_id: lib_id,
            parent_id: Some(series_id),
            series_id: Some(series_id),
            item_type: "Season".into(),
            name: "Season 1".into(),
            sort_name: Some("season 1".into()),
            path: Some(format!("/tmp/ep_conf_{suffix}/ConfShow/Season 01")),
            is_folder: true,
            index_number: Some(1),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let local_ep_ver = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            library_id: lib_id,
            parent_id: Some(season_id),
            series_id: Some(series_id),
            season_id: Some(season_id),
            item_type: "Episode".into(),
            name: "Ep 1".into(),
            sort_name: Some("ep 1".into()),
            path: Some(format!("/tmp/ep_conf_{suffix}/ConfShow/S01E01.mkv")),
            parent_index_number: Some(1),
            index_number: Some(1),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    emby_db::repo::items::update_metadata(
        &pool,
        local_ep_ver,
        &emby_db::repo::items::MediaItemUpdate {
            provider_ids: Some(json!({ "Tmdb": local_ep_tmdb })),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let local_ep_key: String = sqlx::query_scalar(
        "SELECT me.user_data_key FROM media_versions mv JOIN media_entities me ON me.id = mv.entity_id WHERE mv.id = $1",
    )
    .bind(local_ep_ver)
    .fetch_one(&pool)
    .await
    .unwrap();

    // Source Emby has an Episode under the SAME Series Tmdb + S01E01,
    // but its own Episode Tmdb ID CONFLICTS with local_ep_ver's Episode Tmdb ID.
    let srv_id = format!("src-epc-srv-{suffix}");
    let src_uid = format!("src-epc-u-{suffix}");
    let s_tmdb = series_tmdb.clone();
    let e_tmdb = src_ep_tmdb.clone();
    let router = Router::new()
        .route(
            "/System/Info",
            get(move || {
                let id = srv_id.clone();
                async move { Json(json!({ "Id": id, "ServerName": "EpConfSrc", "Version": "4.10.3.0" })) }
            }),
        )
        .route("/Library/VirtualFolders", get(|| async { Json(json!([])) }))
        .route(
            "/Users/Query",
            get({
                let src_uid = src_uid.clone();
                move || {
                    let src_uid = src_uid.clone();
                    async move {
                        Json(json!({
                            "Items": [{ "Id": src_uid, "Name": "U", "Policy": {}, "Configuration": {} }],
                            "TotalRecordCount": 1
                        }))
                    }
                }
            }),
        )
        .route(
            "/user_usage_stats/UserPlaylist",
            get(|| async { StatusCode::NOT_FOUND }),
        )
        .route(
            "/Items",
            get(move || {
                let s_tmdb = s_tmdb.clone();
                async move {
                    Json(json!({
                        "Items": [{
                            "Id": "src-series-conf",
                            "Type": "Series",
                            "ProviderIds": { "Tmdb": s_tmdb }
                        }],
                        "TotalRecordCount": 1
                    }))
                }
            }),
        )
        .route(
            "/Users/{uid}/Items",
            get(move |Query(q): Query<HashMap<String, String>>| {
                let e_tmdb = e_tmdb.clone();
                async move {
                    if q.get("IsPlayed").map(String::as_str) == Some("true") {
                        return Json(json!({
                            "Items": [{
                                "Id": "src-ep-conf",
                                "Name": "Conflicting Ep",
                                "Type": "Episode",
                                "SeriesId": "src-series-conf",
                                "ParentIndexNumber": 1,
                                "IndexNumber": 1,
                                "ProviderIds": { "Tmdb": e_tmdb },
                                "UserData": { "Played": true, "PlayCount": 3 }
                            }],
                            "TotalRecordCount": 1
                        }));
                    }
                    Json(json!({ "Items": [], "TotalRecordCount": 0 }))
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    let resp = app
        .post("/Linlang/Import/Emby")
        .header("X-Emby-Authorization", emby_auth_header(&admin_token))
        .json(&json!({
            "ServerUrl": mock_url,
            "ApiKey": "mock-key",
            "UserIds": [src_uid],
            "UserMappings": [{ "SourceUserId": src_uid, "TargetUserId": admin_id }],
            "ImportUserData": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    let job_id = resp.json::<Value>().await.unwrap()["Id"]
        .as_str()
        .unwrap()
        .to_string();
    let job = wait_for_job_done(&app, &admin_token, &job_id).await;
    assert_eq!(job["State"], "Completed");

    let wrongly_marked: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM user_item_data WHERE user_id = $1 AND data_key = $2",
    )
    .bind(admin_id)
    .bind(&local_ep_key)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        wrongly_marked, 0,
        "episode with conflicting child Tmdb ID must NOT bind onto local episode"
    );
}

#[tokio::test]
#[ignore]
async fn test_emby_migration_local_version_concurrent_reidentify_conflict_skips() {
    let _app = TestApp::spawn().await;
    let pool = test_pool().await;
    let suffix = Uuid::new_v4().simple().to_string();
    let lib_id = emby_db::repo::libraries::insert(
        &pool,
        &format!("ReIdLib_{suffix}"),
        "movies",
        &json!([format!("/tmp/reid_{suffix}")]),
        &json!({}),
    )
    .await
    .unwrap();
    let tmdb_100 = unique_tmdb().to_string();
    let tmdb_200 = unique_tmdb().to_string();

    // Local movie was concurrently re-identified from tmdb_100 -> tmdb_200 before DB lock.
    let movie_ver = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            library_id: lib_id,
            item_type: "Movie".into(),
            name: "ReidentifiedMovie".into(),
            sort_name: Some("reidentifiedmovie".into()),
            path: Some(format!("/tmp/reid_{suffix}/movie.mkv")),
            provider_ids: json!({ "Tmdb": tmdb_200 }),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    // Checked reference expecting tmdb_100 MUST return None under lock instead of
    // writing tmdb_100's watch state onto tmdb_200; legitimate enrichment (same tmdb_200) succeeds.
    let mut tx = pool.begin().await.unwrap();
    let resolved = emby_db::repo::user_data_key::resolve_media_refs_locked(
        &mut tx,
        &[
            emby_db::repo::user_data_key::ResolvedMediaRef::local_checked(
                movie_ver,
                "Movie",
                vec![("tmdb".into(), tmdb_100)],
            ),
            emby_db::repo::user_data_key::ResolvedMediaRef::local_checked(
                movie_ver,
                "Movie",
                vec![("tmdb".into(), tmdb_200.clone())],
            ),
        ],
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    assert_eq!(resolved[0], None, "conflicting re-identify must skip");
    assert_eq!(
        resolved[1],
        Some(emby_db::repo::user_data_key::ResolvedLockedKey {
            data_key: format!("movie:tmdb:{tmdb_200}"),
            is_deferred: false,
        })
    );
}

#[tokio::test]
#[ignore]
async fn test_emby_migration_history_same_second_reversed_order_media_backfill_failed_library_summary_and_self_reject()
 {
    let app = TestApp::spawn().await;
    let pool = test_pool().await;
    let suffix = Uuid::new_v4().simple().to_string();
    let (admin_id, admin_token) =
        create_and_login_admin(&app, &pool, &format!("mig_hist2_{suffix}")).await;

    // 1. Seed a local movie imported from `srv_id` + `src-hist-m1` so playback
    //    history import MUST backfill real `item_id`, `item_public_id`, and `entity_id`.
    let srv_id = format!("src-hist2-srv-{suffix}");
    let src_uid = format!("src-hist2-u-{suffix}");
    let lib_id = emby_db::repo::libraries::insert(
        &pool,
        &format!("Hist2Lib_{suffix}"),
        "movies",
        &json!([format!("/tmp/hist2_{suffix}")]),
        &json!({}),
    )
    .await
    .unwrap();
    let local_movie_ver = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            library_id: lib_id,
            item_type: "Movie".into(),
            name: "Backfilled Movie".into(),
            sort_name: Some("backfilled movie".into()),
            path: Some(format!("/tmp/hist2_{suffix}/movie.mkv")),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let local_entity_id: i64 =
        sqlx::query_scalar("SELECT entity_id FROM media_versions WHERE id = $1")
            .bind(local_movie_ver)
            .fetch_one(&pool)
            .await
            .unwrap();
    sqlx::query(
        "UPDATE media_entities SET extra_data = jsonb_set(COALESCE(extra_data, '{}'::jsonb), '{LinlangEmbyImport}', $1::jsonb) WHERE id = $2",
    )
    .bind(json!({ "ServerId": srv_id, "ItemId": "src-hist-m1" }))
    .bind(local_entity_id)
    .execute(&pool)
    .await
    .unwrap();

    let reverse_order = Arc::new(AtomicBool::new(false));
    let today_str = Local::now().format("%Y-%m-%d").to_string();
    let router = Router::new()
        .route(
            "/System/Info",
            get({
                let srv_id = srv_id.clone();
                move || {
                    let id = srv_id.clone();
                    async move { Json(json!({ "Id": id, "ServerName": "Hist2Src", "Version": "4.10.3.0" })) }
                }
            }),
        )
        .route(
            "/Library/VirtualFolders",
            get(|| async {
                Json(json!([{
                    "Id": "lib-broken",
                    "Name": "BrokenPathLib",
                    "CollectionType": "movies",
                    "ItemId": "lib-broken",
                    "Locations": ["/nonexistent/linlang/path/definitely_missing_xyz"]
                }]))
            }),
        )
        .route(
            "/Users/Query",
            get({
                let src_uid = src_uid.clone();
                move || {
                    let src_uid = src_uid.clone();
                    async move {
                        Json(json!({
                            "Items": [{ "Id": src_uid, "Name": "U", "Policy": {}, "Configuration": {} }],
                            "TotalRecordCount": 1
                        }))
                    }
                }
            }),
        )
        .route(
            "/user_usage_stats/type_filter_list",
            get(|| async { Json(json!(["Movie"])) }),
        )
        .route(
            "/user_usage_stats/UserPlaylist",
            get({
                let src_uid = src_uid.clone();
                let reverse_order = Arc::clone(&reverse_order);
                let today_str = today_str.clone();
                move || {
                    let src_uid = src_uid.clone();
                    let rev = reverse_order.load(Ordering::Relaxed);
                    let today_str = today_str.clone();
                    async move {
                        let durs = if rev { [90, 30] } else { [30, 90] };
                        Json(json!([
                            {
                                "date": today_str,
                                "time": "14:00:00",
                                "user_id": src_uid,
                                "item_id": "src-hist-m1",
                                "item_name": "Backfilled Movie",
                                "item_type": "Movie",
                                "client_name": "Emby Web",
                                "device_name": "Chrome",
                                "play_method": "DirectPlay",
                                "duration": durs[0]
                            },
                            {
                                "date": today_str,
                                "time": "14:00:00",
                                "user_id": src_uid,
                                "item_id": "src-hist-m1",
                                "item_name": "Backfilled Movie",
                                "item_type": "Movie",
                                "client_name": "Emby Web",
                                "device_name": "Chrome",
                                "play_method": "DirectPlay",
                                "duration": durs[1]
                            }
                        ]))
                    }
                }
            }),
        )
        .route(
            "/Users/{uid}/Items",
            get(|| async { Json(json!({ "Items": [], "TotalRecordCount": 0 })) }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    // Run 1: durations [30, 90] + broken-path library
    let resp1 = app
        .post("/Linlang/Import/Emby")
        .header("X-Emby-Authorization", emby_auth_header(&admin_token))
        .json(&json!({
            "ServerUrl": mock_url,
            "ApiKey": "mock-key",
            "LibraryIds": ["lib-broken"],
            "UserIds": [src_uid],
            "UserMappings": [{ "SourceUserId": src_uid, "TargetUserId": admin_id }],
            "ImportPlaybackHistory": true,
            "PlaybackHistoryDays": 7
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp1.status(), StatusCode::ACCEPTED);
    let job1 = wait_for_job_done(
        &app,
        &admin_token,
        resp1.json::<Value>().await.unwrap()["Id"].as_str().unwrap(),
    )
    .await;
    // P2-6: Broken-path library MUST increment SummaryJson.Libraries.Failed == 1!
    assert_eq!(
        job1["SummaryJson"]["Libraries"]["Failed"].as_u64(),
        Some(1),
        "invalid library target path must increment SummaryJson.Libraries.Failed"
    );
    let failure = &job1["SummaryJson"]["Failures"][0];
    assert_eq!(failure["Stage"], "library");
    assert_eq!(failure["LibraryName"], "BrokenPathLib");
    assert_eq!(failure["ItemName"], "BrokenPathLib");
    assert_eq!(failure["ItemType"], "Library");
    assert!(
        failure["Error"]
            .as_str()
            .unwrap()
            .contains("/nonexistent/linlang/path/definitely_missing_xyz")
    );

    // Run 2: same two events returned in REVERSED order [90, 30]
    reverse_order.store(true, Ordering::Relaxed);
    let resp2 = app
        .post("/Linlang/Import/Emby")
        .header("X-Emby-Authorization", emby_auth_header(&admin_token))
        .json(&json!({
            "ServerUrl": mock_url,
            "ApiKey": "mock-key",
            "UserIds": [src_uid],
            "UserMappings": [{ "SourceUserId": src_uid, "TargetUserId": admin_id }],
            "ImportPlaybackHistory": true,
            "PlaybackHistoryDays": 7
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp2.status(), StatusCode::ACCEPTED);
    let _ = wait_for_job_done(
        &app,
        &admin_token,
        resp2.json::<Value>().await.unwrap()["Id"].as_str().unwrap(),
    )
    .await;

    // P2-2 + P2-8: Total duration MUST remain 120 (not inflated to 180) AND real media IDs MUST be backfilled!
    let rows: Vec<(i32, Option<i64>, Option<i64>)> = sqlx::query_as(
        "SELECT play_duration_secs, item_id, entity_id
           FROM playback_activity
          WHERE user_id = $1 AND source_import_key LIKE 'emby-pr:%' AND item_name = 'Backfilled Movie'
          ORDER BY play_duration_secs ASC",
    )
    .bind(admin_id)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(rows.len(), 2);
    let total_dur: i32 = rows.iter().map(|r| r.0).sum();
    assert_eq!(
        total_dur, 120,
        "reversed-order same-second events must remain idempotent (30+90=120, not 90+90=180)"
    );
    for (_, item_id, entity_id) in &rows {
        assert_eq!(*item_id, Some(local_movie_ver));
        assert_eq!(*entity_id, Some(local_entity_id));
    }

    // 2. Self-migration guard: source ServerId == Linlang's own ServerId MUST fail cleanly!
    let self_info: Value = app
        .get("/System/Info/Public")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let self_server_id = self_info["Id"].as_str().unwrap().to_string();
    let self_router = Router::new()
        .route(
            "/System/Info",
            get(move || {
                let id = self_server_id.clone();
                async move { Json(json!({ "Id": id, "ServerName": "Self", "Version": "4.10.3.0" })) }
            }),
        )
        .route("/Library/VirtualFolders", get(|| async { Json(json!([])) }))
        .route(
            "/Users/Query",
            get(|| async { Json(json!({ "Items": [], "TotalRecordCount": 0 })) }),
        )
        .route(
            "/user_usage_stats/type_filter_list",
            get(|| async { StatusCode::NOT_FOUND }),
        );
    let self_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let self_mock_url = format!("http://{}", self_listener.local_addr().unwrap());
    tokio::spawn(async move {
        let _ = axum::serve(self_listener, self_router).await;
    });
    let self_resp = app
        .post("/Linlang/Import/Emby")
        .header("X-Emby-Authorization", emby_auth_header(&admin_token))
        .json(&json!({
            "ServerUrl": self_mock_url,
            "ApiKey": "mock-key",
            "ImportAllUsers": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(self_resp.status(), StatusCode::ACCEPTED);
    let self_job = wait_for_job_done(
        &app,
        &admin_token,
        self_resp.json::<Value>().await.unwrap()["Id"]
            .as_str()
            .unwrap(),
    )
    .await;
    assert_eq!(self_job["State"], "Failed");
}

#[tokio::test]
#[ignore]
async fn test_emby_migration_direct_episode_id_and_emby_import_index_usage() {
    let app = TestApp::spawn().await;
    let pool = test_pool().await;
    let suffix = Uuid::new_v4().simple().to_string();
    let (admin_id, admin_token) =
        create_and_login_admin(&app, &pool, &format!("mig_direp_{suffix}")).await;

    // 1. Verify PostgreSQL planner uses `media_entities_emby_import_idx`
    //    for `version_candidates_by_emby_import`'s query on an isolated DB with
    //    deterministic planner statistics (avoiding shared-DB tie-breaks under
    //    parallel integration tests).
    {
        let isolated_name = format!("linlang_emby_idx_test_{}", Uuid::new_v4().simple());
        let mut isolated_url = reqwest::Url::parse(&crate::common::test_database_url()).unwrap();
        isolated_url.set_path(&isolated_name);
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "CREATE DATABASE {isolated_name}"
        )))
        .execute(&pool)
        .await
        .unwrap();

        let check_result = tokio::spawn(async move {
            let iso_pool = emby_db::pool::create_pool(isolated_url.as_str(), 2)
                .await
                .unwrap();
            emby_db::pool::run_migrations(&iso_pool).await.unwrap();
            let iso_lib = emby_db::repo::libraries::insert(
                &iso_pool,
                "IdxCheckLib",
                "movies",
                &json!(["/tmp/idx-check"]),
                &json!({}),
            )
            .await
            .unwrap();
            for i in 0..100 {
                let mut row = crate::common::empty_media_insert(
                    format!("IdxCheckMovie_{i}"),
                    "Movie",
                    iso_lib,
                );
                row.path = Some(format!("/tmp/idx-check/movie_{i}.mkv"));
                row.extra_data = json!({
                    "LinlangEmbyImport": {
                        "ServerId": "srv-idx-check",
                        "ItemId": format!("item-{i}"),
                    }
                });
                emby_db::repo::items::insert(&iso_pool, &row).await.unwrap();
            }
            sqlx::query("ANALYZE media_entities")
                .execute(&iso_pool)
                .await
                .unwrap();
            let mut explain_tx = iso_pool.begin().await.unwrap();
            sqlx::query("SET LOCAL enable_seqscan = off")
                .execute(&mut *explain_tx)
                .await
                .unwrap();
            sqlx::query("SET LOCAL enable_bitmapscan = off")
                .execute(&mut *explain_tx)
                .await
                .unwrap();
            let plan_rows: Vec<(String,)> = sqlx::query_as(
                r#"EXPLAIN SELECT e.extra_data->'LinlangEmbyImport'->>'ItemId' AS source_item_id,
                                  e.primary_version_id AS version_id
                             FROM media_entities e
                            WHERE e.primary_version_id IS NOT NULL
                              AND e.extra_data->'LinlangEmbyImport'->>'ServerId' = $1
                              AND e.extra_data->'LinlangEmbyImport'->>'ItemId' = ANY($2)"#,
            )
            .bind("srv-idx-check")
            .bind(vec!["item-1".to_string()])
            .fetch_all(&mut *explain_tx)
            .await
            .unwrap();
            explain_tx.rollback().await.unwrap();
            let plan_text: String = plan_rows
                .into_iter()
                .map(|(line,)| line)
                .collect::<Vec<_>>()
                .join("\n");
            assert!(
                plan_text.contains("media_entities_emby_import_idx"),
                "PostgreSQL planner must use media_entities_emby_import_idx, got:\n{plan_text}"
            );
        })
        .await;

        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DROP DATABASE IF EXISTS {isolated_name} WITH (FORCE)"
        )))
        .execute(&pool)
        .await
        .unwrap();
        if let Err(error) = check_result {
            std::panic::resume_unwind(error.into_panic());
        }
    }

    // 2. Seed local Series + Season 1 + Episode S01E01 carrying BOTH parent Series Tmdb
    //    and direct Episode Tmdb (synced via update_metadata into media_entity_provider_ids).
    let lib_id = emby_db::repo::libraries::insert(
        &pool,
        &format!("DirEpLib_{suffix}"),
        "tvshows",
        &json!([format!("/tmp/direp_{suffix}")]),
        &json!({}),
    )
    .await
    .unwrap();
    let series_tmdb = unique_tmdb().to_string();
    let ep_tmdb = unique_tmdb().to_string();

    let series_id = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            library_id: lib_id,
            item_type: "Series".into(),
            name: "DirShow".into(),
            sort_name: Some("dirshow".into()),
            path: Some(format!("/tmp/direp_{suffix}/DirShow")),
            is_folder: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    emby_db::repo::items::update_metadata(
        &pool,
        series_id,
        &emby_db::repo::items::MediaItemUpdate {
            provider_ids: Some(json!({ "Tmdb": series_tmdb })),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let season_id = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            library_id: lib_id,
            parent_id: Some(series_id),
            series_id: Some(series_id),
            item_type: "Season".into(),
            name: "Season 1".into(),
            sort_name: Some("season 1".into()),
            path: Some(format!("/tmp/direp_{suffix}/DirShow/Season 01")),
            is_folder: true,
            index_number: Some(1),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let ep_ver = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            library_id: lib_id,
            parent_id: Some(season_id),
            series_id: Some(series_id),
            season_id: Some(season_id),
            item_type: "Episode".into(),
            name: "Pilot".into(),
            sort_name: Some("pilot".into()),
            path: Some(format!("/tmp/direp_{suffix}/DirShow/Season 01/S01E01.mkv")),
            parent_index_number: Some(1),
            index_number: Some(1),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    emby_db::repo::items::update_metadata(
        &pool,
        ep_ver,
        &emby_db::repo::items::MediaItemUpdate {
            provider_ids: Some(json!({ "Tmdb": ep_tmdb })),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let local_ep_key: String = sqlx::query_scalar(
        "SELECT me.user_data_key FROM media_versions mv JOIN media_entities me ON me.id = mv.entity_id WHERE mv.id = $1",
    )
    .bind(ep_ver)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(local_ep_key, format!("episode:tmdb:{series_tmdb}:s1:e1"));

    // A local match that lands after initial resolution must bind to the
    // selected local key, and still satisfy the source coordinates.
    use emby_db::repo::user_data_key::{
        ResolvedLockedKey, ResolvedMediaRef, resolve_media_refs_locked,
    };
    let direct = |number| ResolvedMediaRef::DeferredProviderKey {
        canonical_key: format!("episode:tmdb_id:{ep_tmdb}"),
        media_type: "Episode".into(),
        lookup_providers: vec![],
        item_providers: vec![("tmdb".into(), ep_tmdb.clone())],
        parent_index_number: Some(1),
        index_number: Some(number),
    };
    let by_series = ResolvedMediaRef::DeferredProviderKey {
        canonical_key: local_ep_key.clone(),
        media_type: "Episode".into(),
        lookup_providers: vec![("tmdb".into(), series_tmdb.clone())],
        item_providers: vec![],
        parent_index_number: Some(1),
        index_number: Some(1),
    };
    let mut tx = pool.begin().await.unwrap();
    let resolved = resolve_media_refs_locked(&mut tx, &[direct(1), direct(2), by_series])
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let local = Some(ResolvedLockedKey {
        data_key: local_ep_key.clone(),
        is_deferred: false,
    });
    assert_eq!(resolved, vec![local.clone(), None, local]);

    // Source Emby returns this Episode WITHOUT `SeriesId`, carrying only its own Episode Tmdb ID.
    let srv_id = format!("src-direp-srv-{suffix}");
    let src_uid = format!("src-direp-u-{suffix}");
    let ep_tmdb_clone = ep_tmdb.clone();
    let router = Router::new()
        .route(
            "/System/Info",
            get(move || {
                let id = srv_id.clone();
                async move { Json(json!({ "Id": id, "ServerName": "DirEpSrc", "Version": "4.10.3.0" })) }
            }),
        )
        .route("/Library/VirtualFolders", get(|| async { Json(json!([])) }))
        .route(
            "/Users/Query",
            get({
                let src_uid = src_uid.clone();
                move || {
                    let src_uid = src_uid.clone();
                    async move {
                        Json(json!({
                            "Items": [{ "Id": src_uid, "Name": "U", "Policy": {}, "Configuration": {} }],
                            "TotalRecordCount": 1
                        }))
                    }
                }
            }),
        )
        .route(
            "/user_usage_stats/type_filter_list",
            get(|| async { StatusCode::NOT_FOUND }),
        )
        .route(
            "/Users/{uid}/Items",
            get(move |Query(q): Query<HashMap<String, String>>| {
                let ep_tmdb_clone = ep_tmdb_clone.clone();
                async move {
                    if q.get("IsPlayed").map(String::as_str) == Some("true") {
                        return Json(json!({
                            "Items": [{
                                "Id": "src-ep-direct",
                                "Name": "Pilot",
                                "Type": "Episode",
                                "ParentIndexNumber": 1,
                                "IndexNumber": 1,
                                "ProviderIds": { "Tmdb": ep_tmdb_clone },
                                "UserData": { "Played": true, "PlayCount": 2 }
                            }],
                            "TotalRecordCount": 1
                        }));
                    }
                    Json(json!({ "Items": [], "TotalRecordCount": 0 }))
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    let resp = app
        .post("/Linlang/Import/Emby")
        .header("X-Emby-Authorization", emby_auth_header(&admin_token))
        .json(&json!({
            "ServerUrl": mock_url,
            "ApiKey": "mock-key",
            "UserIds": [src_uid],
            "UserMappings": [{ "SourceUserId": src_uid, "TargetUserId": admin_id }],
            "ImportUserData": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    let job = wait_for_job_done(
        &app,
        &admin_token,
        resp.json::<Value>().await.unwrap()["Id"].as_str().unwrap(),
    )
    .await;
    assert_eq!(job["State"], "Completed");

    let matched_on_canonical: Option<(bool, i32)> = sqlx::query_as(
        "SELECT played, play_count FROM user_item_data WHERE user_id = $1 AND data_key = $2",
    )
    .bind(admin_id)
    .bind(&local_ep_key)
    .fetch_optional(&pool)
    .await
    .unwrap();
    assert_eq!(
        matched_on_canonical,
        Some((true, 2)),
        "episode without SeriesId must match local episode via direct Episode Tmdb ID instead of writing orphaned episode:tmdb_id key"
    );
}

#[tokio::test]
#[ignore]
async fn test_emby_migration_playlist_replace_history_backfill_conflict_collection_fail_summary_and_concurrent_upgrade()
 {
    let app = TestApp::spawn().await;
    let pool = test_pool().await;
    let suffix = Uuid::new_v4().simple().to_string();
    let (admin_id, admin_token) =
        create_and_login_admin(&app, &pool, &format!("mig_mut_{suffix}")).await;
    let other_user_id = emby_db::repo::users::insert(
        &pool,
        &format!("mig_mut_other_{suffix}"),
        "",
        &json!({ "IsAdministrator": false, "IsDisabled": false }),
        &json!({}),
    )
    .await
    .unwrap();

    let srv_id = format!("src-mut-srv-{suffix}");
    let src_uid = format!("src-mut-u-{suffix}");
    let lib_id = emby_db::repo::libraries::insert(
        &pool,
        &format!("MutLib_{suffix}"),
        "movies",
        &json!([format!("/tmp/mut_{suffix}")]),
        &json!({}),
    )
    .await
    .unwrap();

    // Seed two movies for playlist replace test
    let tmdb1 = unique_tmdb().to_string();
    let tmdb2 = unique_tmdb().to_string();
    let m1 = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            library_id: lib_id,
            item_type: "Movie".into(),
            name: "PlMovie1".into(),
            sort_name: Some("plmovie1".into()),
            path: Some(format!("/tmp/mut_{suffix}/m1.mkv")),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    emby_db::repo::items::update_metadata(
        &pool,
        m1,
        &emby_db::repo::items::MediaItemUpdate {
            provider_ids: Some(json!({ "Tmdb": tmdb1 })),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let m2 = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            library_id: lib_id,
            item_type: "Movie".into(),
            name: "PlMovie2".into(),
            sort_name: Some("plmovie2".into()),
            path: Some(format!("/tmp/mut_{suffix}/m2.mkv")),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    emby_db::repo::items::update_metadata(
        &pool,
        m2,
        &emby_db::repo::items::MediaItemUpdate {
            provider_ids: Some(json!({ "Tmdb": tmdb2 })),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    // Pre-create imported playlist with 4 locally modified entries [m1, m2, m1, m2]
    let pl_outcome = emby_db::repo::playlists::upsert_imported_with_refs(
        &pool,
        admin_id,
        &srv_id,
        "pl-replace",
        "ReplaceMe",
        Some("Video"),
        &[
            emby_db::repo::user_data_key::ResolvedMediaRef::local(m1),
            emby_db::repo::user_data_key::ResolvedMediaRef::local(m2),
            emby_db::repo::user_data_key::ResolvedMediaRef::local(m1),
            emby_db::repo::user_data_key::ResolvedMediaRef::local(m2),
        ],
        true,
        false,
    )
    .await
    .unwrap();
    let pl_id = match pl_outcome {
        emby_db::repo::playlists::PlaylistUpsertOutcome::Created { id, .. } => id,
        other => panic!("expected Created, got {other:?}"),
    };

    let today_str = Local::now().format("%Y-%m-%d").to_string();
    let router = Router::new()
        .route(
            "/System/Info",
            get({
                let srv_id = srv_id.clone();
                move || {
                    let id = srv_id.clone();
                    async move { Json(json!({ "Id": id, "ServerName": "MutSrc", "Version": "4.10.3.0" })) }
                }
            }),
        )
        .route(
            "/Library/VirtualFolders",
            get(|| async {
                Json(json!([{
                    "Id": "lib-box-fail",
                    "ItemId": "lib-box-fail",
                    "Name": "BrokenBoxSets",
                    "CollectionType": "boxsets",
                    "Locations": []
                }]))
            }),
        )
        .route(
            "/Items",
            get(|Query(q): Query<HashMap<String, String>>| async move {
                if q.get("ParentId").map(String::as_str) == Some("lib-box-fail") {
                    return StatusCode::INTERNAL_SERVER_ERROR.into_response();
                }
                Json(json!({ "Items": [], "TotalRecordCount": 0 })).into_response()
            }),
        )
        .route(
            "/Users/Query",
            get({
                let src_uid = src_uid.clone();
                move || {
                    let src_uid = src_uid.clone();
                    async move {
                        Json(json!({
                            "Items": [{ "Id": src_uid, "Name": "U", "Policy": {}, "Configuration": {} }],
                            "TotalRecordCount": 1
                        }))
                    }
                }
            }),
        )
        .route(
            "/user_usage_stats/type_filter_list",
            get(|| async { Json(json!(["Movie"])) }),
        )
        .route(
            "/user_usage_stats/UserPlaylist",
            get({
                let src_uid = src_uid.clone();
                let today_str = today_str.clone();
                move || {
                    let src_uid = src_uid.clone();
                    let today_str = today_str.clone();
                    async move {
                        Json(json!([{
                            "date": today_str,
                            "time": "16:30:00",
                            "user_id": src_uid,
                            "item_id": "src-late-m1",
                            "item_name": "Late Backfill Film",
                            "item_type": "Movie",
                            "duration": 240
                        }]))
                    }
                }
            }),
        )
        .route(
            "/Users/{uid}/Items",
            get(|Query(q): Query<HashMap<String, String>>| async move {
                if q.get("IncludeItemTypes").map(String::as_str) == Some("Playlist") {
                    return Json(json!({
                        "Items": [{ "Id": "pl-replace", "Name": "ReplaceMe", "MediaType": "Video" }],
                        "TotalRecordCount": 1
                    }));
                }
                Json(json!({ "Items": [], "TotalRecordCount": 0 }))
            }),
        )
        .route(
            "/Playlists/{pid}/Items",
            get({
                let tmdb1 = tmdb1.clone();
                let tmdb2 = tmdb2.clone();
                move || {
                    let t1 = tmdb1.clone();
                    let t2 = tmdb2.clone();
                    async move {
                        Json(json!({
                            "Items": [
                                { "Id": "src-m1", "PlaylistItemId": "p1", "Type": "Movie", "ProviderIds": { "Tmdb": t1 } },
                                { "Id": "src-m2", "PlaylistItemId": "p2", "Type": "Movie", "ProviderIds": { "Tmdb": t2 } },
                                { "Id": "src-m1", "PlaylistItemId": "p3", "Type": "Movie", "ProviderIds": { "Tmdb": t1 } }
                            ],
                            "TotalRecordCount": 3
                        }))
                    }
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    // Run 1:
    // - Happy-path ReplaceExistingPlaylists: true replaces 4-item playlist -> 3 items [m1, m2, m1]
    // - Imports playback history BEFORE `src-late-m1` exists locally (item_id = NULL)
    // - Broken collection library increments SummaryJson.Libraries.Failed & Collections.Failed
    let r1 = app
        .post("/Linlang/Import/Emby")
        .header("X-Emby-Authorization", emby_auth_header(&admin_token))
        .json(&json!({
            "ServerUrl": mock_url,
            "ApiKey": "mock-key",
            "LibraryIds": ["lib-box-fail"],
            "UserIds": [src_uid],
            "UserMappings": [{ "SourceUserId": src_uid, "TargetUserId": admin_id }],
            "ImportPlaylists": true,
            "ReplaceExistingPlaylists": true,
            "ImportPlaybackHistory": true,
            "PlaybackHistoryDays": 7
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r1.status(), StatusCode::ACCEPTED);
    let job1 = wait_for_job_done(
        &app,
        &admin_token,
        r1.json::<Value>().await.unwrap()["Id"].as_str().unwrap(),
    )
    .await;

    // Verify Bug #7: failed collection library reflected in SummaryJson
    assert_eq!(
        job1["SummaryJson"]["Libraries"]["Failed"].as_u64(),
        Some(1),
        "failed collection library must increment SummaryJson.Libraries.Failed"
    );
    assert_eq!(
        job1["SummaryJson"]["Collections"]["Failed"].as_u64(),
        Some(1),
        "collection page HTTP 500 must increment SummaryJson.Collections.Failed"
    );
    let failure = &job1["SummaryJson"]["Failures"][0];
    assert_eq!(failure["Stage"], "collection");
    assert_eq!(failure["LibraryName"], "BrokenBoxSets");
    assert_eq!(failure["ItemName"], "BrokenBoxSets");
    assert_eq!(failure["ItemType"], "CollectionLibrary");

    // Verify happy-path playlist replacement (4 -> 3 items in exact order [tmdb1, tmdb2, tmdb1])
    let pl_keys: Vec<String> = sqlx::query_scalar(
        "SELECT data_key FROM playlist_items WHERE playlist_id = $1 ORDER BY sort_order ASC",
    )
    .bind(pl_id)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        pl_keys,
        vec![
            format!("movie:tmdb:{tmdb1}"),
            format!("movie:tmdb:{tmdb2}"),
            format!("movie:tmdb:{tmdb1}"),
        ]
    );

    // Verify history row initially has item_id IS NULL
    let before_backfill: (Option<i64>, Option<i64>) = sqlx::query_as(
        "SELECT item_id, entity_id FROM playback_activity
          WHERE user_id = $1 AND item_name = 'Late Backfill Film'",
    )
    .bind(admin_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(before_backfill.0, None);
    assert_eq!(before_backfill.1, None);

    // Now seed local movie matching `src-late-m1` and re-run history import -> verifies DO UPDATE backfill!
    let late_ver = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            library_id: lib_id,
            item_type: "Movie".into(),
            name: "Late Backfill Film".into(),
            sort_name: Some("late backfill film".into()),
            path: Some(format!("/tmp/mut_{suffix}/late.mkv")),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let late_entity_id: i64 =
        sqlx::query_scalar("SELECT entity_id FROM media_versions WHERE id = $1")
            .bind(late_ver)
            .fetch_one(&pool)
            .await
            .unwrap();
    sqlx::query(
        "UPDATE media_entities SET extra_data = jsonb_set(COALESCE(extra_data, '{}'::jsonb), '{LinlangEmbyImport}', $1::jsonb) WHERE id = $2",
    )
    .bind(json!({ "ServerId": srv_id, "ItemId": "src-late-m1" }))
    .bind(late_entity_id)
    .execute(&pool)
    .await
    .unwrap();

    let r2 = app
        .post("/Linlang/Import/Emby")
        .header("X-Emby-Authorization", emby_auth_header(&admin_token))
        .json(&json!({
            "ServerUrl": mock_url,
            "ApiKey": "mock-key",
            "UserIds": [src_uid],
            "UserMappings": [{ "SourceUserId": src_uid, "TargetUserId": admin_id }],
            "ImportPlaybackHistory": true,
            "PlaybackHistoryDays": 7
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r2.status(), StatusCode::ACCEPTED);
    let _ = wait_for_job_done(
        &app,
        &admin_token,
        r2.json::<Value>().await.unwrap()["Id"].as_str().unwrap(),
    )
    .await;

    let after_backfill: (Option<i64>, Option<i64>) = sqlx::query_as(
        "SELECT item_id, entity_id FROM playback_activity
          WHERE user_id = $1 AND item_name = 'Late Backfill Film'",
    )
    .bind(admin_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(after_backfill.0, Some(late_ver));
    assert_eq!(after_backfill.1, Some(late_entity_id));

    // Run 3: map the SAME source user to `other_user_id` -> cross-user conflict MUST skip without stealing admin_id's row!
    let r3 = app
        .post("/Linlang/Import/Emby")
        .header("X-Emby-Authorization", emby_auth_header(&admin_token))
        .json(&json!({
            "ServerUrl": mock_url,
            "ApiKey": "mock-key",
            "UserIds": [src_uid],
            "UserMappings": [{ "SourceUserId": src_uid, "TargetUserId": other_user_id }],
            "ImportPlaybackHistory": true,
            "PlaybackHistoryDays": 7
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r3.status(), StatusCode::ACCEPTED);
    let job3 = wait_for_job_done(
        &app,
        &admin_token,
        r3.json::<Value>().await.unwrap()["Id"].as_str().unwrap(),
    )
    .await;
    assert_eq!(
        job3["SummaryJson"]["PlaybackHistory"]["Skipped"].as_u64(),
        Some(1)
    );
    let other_hist_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM playback_activity WHERE user_id = $1 AND item_name = 'Late Backfill Film'",
    )
    .bind(other_user_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(other_hist_count, 0);

    // Concurrent race: `merge_imported_user_data_batch` (with hide_from_resume=Some(true))
    // racing `items::update_metadata` upgrading `entity:*` -> `movie:tmdb:{race_tmdb}`!
    let race_tmdb = unique_tmdb().to_string();
    let race_ver = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            library_id: lib_id,
            item_type: "Movie".into(),
            name: "RaceFilm".into(),
            sort_name: Some("racefilm".into()),
            path: Some(format!("/tmp/mut_{suffix}/race.mkv")),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let race_old_key: String = sqlx::query_scalar(
        "SELECT me.user_data_key FROM media_versions mv JOIN media_entities me ON me.id = mv.entity_id WHERE mv.id = $1",
    )
    .bind(race_ver)
    .fetch_one(&pool)
    .await
    .unwrap();
    let race_update = emby_db::repo::items::MediaItemUpdate {
        provider_ids: Some(json!({ "Tmdb": race_tmdb })),
        ..Default::default()
    };
    let race_batch = [emby_db::repo::playstate::ImportedUserItemData {
        media_ref: emby_db::repo::user_data_key::ResolvedMediaRef::local(race_ver),
        played: true,
        play_count: 1,
        playback_position_ticks: 0,
        is_favorite: true,
        last_played_date: Some(Utc::now()),
        rating: None,
        hide_from_resume: Some(true),
    }];
    let (res_upgrade, res_merge) = tokio::join!(
        emby_db::repo::items::update_metadata(&pool, race_ver, &race_update),
        emby_db::repo::playstate::merge_imported_user_data_batch(&pool, admin_id, &race_batch)
    );
    res_upgrade.unwrap();
    res_merge.unwrap();

    let race_canonical = format!("movie:tmdb:{race_tmdb}");
    let race_row: (bool, bool, bool) = sqlx::query_as(
        "SELECT played, is_favorite, hide_from_resume FROM user_item_data WHERE user_id = $1 AND data_key = $2",
    )
    .bind(admin_id)
    .bind(&race_canonical)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(race_row, (true, true, true));
    let orphan_old: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM user_item_data WHERE user_id = $1 AND data_key = $2",
    )
    .bind(admin_id)
    .bind(&race_old_key)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        orphan_old, 0,
        "no orphaned user_item_data on old entity:* key after concurrent upgrade"
    );
}

/// End-to-end verification of two high-risk migration boundaries:
/// 1. Restricted guest user whose source Emby `VirtualFolders.Guid` uses
///    hyphenated uppercase GUIDs while `User.Policy.EnabledFolders` uses
///    32-char compact lowercase GUIDs — after enabling the imported guest,
///    real `/Users/{id}/Views` and `/Users/{id}/Items` MUST expose only the
///    permitted library and hide the restricted one.
/// 2. Existing collection preservation when a re-run hits HTTP 500 on
///    collection members OR encounters an unresolved member alongside a
///    resolved member (asserting both DB preservation and `SummaryJson`).
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn test_emby_migration_guest_library_visibility_with_hyphenated_guid_and_collection_failure_preservation()
 {
    let pool = test_pool().await;
    let suffix = &Uuid::new_v4().simple().to_string()[..8];

    let tmp_root = std::env::temp_dir().join(format!("linlang_mig_vis_{suffix}"));
    let movie_dir = tmp_root.join("movies");
    let tv_dir = tmp_root.join("tv");
    std::fs::create_dir_all(&movie_dir).unwrap();
    std::fs::create_dir_all(tv_dir.join("Restricted Show/Season 1")).unwrap();
    let movie_file = movie_dir.join("Visible Film (2024).mkv");
    let ep_file = tv_dir.join("Restricted Show/Season 1/Restricted Show - S01E01.mkv");
    std::fs::write(&movie_file, b"movie").unwrap();
    std::fs::write(&ep_file, b"episode").unwrap();

    let app = TestApp::spawn().await;
    let (admin_id, admin_token) =
        create_and_login_admin(&app, &pool, &format!("mig_vis_admin_{suffix}")).await;
    let _ = admin_id;

    let srv_id = format!("srv-vis-{suffix}");
    let movie_tmdb = unique_tmdb().to_string();
    let series_tmdb = unique_tmdb().to_string();
    let movies_guid_hyphen = Uuid::new_v4().hyphenated().to_string().to_uppercase();
    let movies_guid_compact = Uuid::parse_str(&movies_guid_hyphen)
        .unwrap()
        .simple()
        .to_string();
    let tv_guid_hyphen = Uuid::new_v4().hyphenated().to_string().to_uppercase();
    let tv_guid_compact = Uuid::parse_str(&tv_guid_hyphen)
        .unwrap()
        .simple()
        .to_string();
    let guest_name = format!("mig_vis_guest_{suffix}");
    let guest_src_id = format!("src-guest-{suffix}");

    let col_mode = Arc::new(AtomicI32::new(0)); // 0 = ok, 1 = HTTP 500, 2 = unresolved member
    let col_mode_router = Arc::clone(&col_mode);

    let srv_id_c = srv_id.clone();
    let movie_dir_s = movie_dir.to_string_lossy().into_owned();
    let tv_dir_s = tv_dir.to_string_lossy().into_owned();
    let movie_file_s = movie_file.to_string_lossy().into_owned();
    let ep_file_s = ep_file.to_string_lossy().into_owned();
    let movies_guid_hyphen_c = movies_guid_hyphen.clone();
    let tv_guid_hyphen_c = tv_guid_hyphen.clone();
    let movies_guid_compact_c = movies_guid_compact.clone();
    let tv_guid_compact_c = tv_guid_compact.clone();
    let guest_src_id_c = guest_src_id.clone();
    let guest_name_c = guest_name.clone();
    let movie_tmdb_c = movie_tmdb.clone();
    let series_tmdb_c = series_tmdb.clone();

    let mock_router = Router::new()
        .route(
            "/System/Info",
            get(move || {
                let srv_id = srv_id_c.clone();
                async move {
                    Json(json!({
                        "ServerName": "VisEmby",
                        "Version": "4.9.1.0",
                        "Id": srv_id
                    }))
                }
            }),
        )
        .route(
            "/Library/VirtualFolders",
            get(move || {
                let movie_dir = movie_dir_s.clone();
                let tv_dir = tv_dir_s.clone();
                let mg = movies_guid_hyphen_c.clone();
                let tg = tv_guid_hyphen_c.clone();
                async move {
                    Json(json!([
                        {
                            "Id": "lib-movies",
                            "Guid": mg,
                            "ItemId": "lib-movies",
                            "Name": "AllowedMovies",
                            "CollectionType": "movies",
                            "Locations": [movie_dir],
                            "LibraryOptions": {}
                        },
                        {
                            "Id": "lib-tv",
                            "Guid": tg,
                            "ItemId": "lib-tv",
                            "Name": "SecretTV",
                            "CollectionType": "tvshows",
                            "Locations": [tv_dir],
                            "LibraryOptions": {}
                        },
                        {
                            "Id": "lib-boxsets",
                            "Guid": "guid-boxsets-vis",
                            "ItemId": "lib-boxsets",
                            "Name": "Collections",
                            "CollectionType": "boxsets",
                            "Locations": [],
                            "LibraryOptions": {}
                        }
                    ]))
                }
            }),
        )
        .route(
            "/Users/Query",
            get(move || {
                let gid = guest_src_id_c.clone();
                let gname = guest_name_c.clone();
                let mg = movies_guid_compact_c.clone();
                let tg = tv_guid_compact_c.clone();
                async move {
                    Json(json!({
                        "Items": [{
                            "Id": gid,
                            "Name": gname,
                            "HasPassword": false,
                            "Policy": {
                                "IsAdministrator": false,
                                "EnableAllFolders": false,
                                "EnabledFolders": [mg],
                                "BlockedMediaFolders": [tg, "LegacyTag"]
                            },
                            "Configuration": {
                                "OrderedViews": [mg]
                            }
                        }],
                        "TotalRecordCount": 1
                    }))
                }
            }),
        )
        .route(
            "/Items",
            get(move |Query(q): Query<HashMap<String, String>>| {
                let movie_file = movie_file_s.clone();
                let ep_file = ep_file_s.clone();
                let movie_tmdb = movie_tmdb_c.clone();
                let series_tmdb = series_tmdb_c.clone();
                let col_mode = Arc::clone(&col_mode_router);
                async move {
                    let parent = q.get("ParentId").map(String::as_str).unwrap_or("");
                    let include = q.get("IncludeItemTypes").map(String::as_str).unwrap_or("");
                    if parent == "lib-movies" && include.contains("Movie") {
                        return Json(json!({
                            "Items": [{
                                "Id": "src-vis-m1",
                                "Name": "Visible Film",
                                "Type": "Movie",
                                "Path": movie_file,
                                "ProviderIds": { "Tmdb": movie_tmdb }
                            }],
                            "TotalRecordCount": 1
                        }))
                        .into_response();
                    }
                    if parent == "lib-tv" && include.contains("Episode") {
                        return Json(json!({
                            "Items": [{
                                "Id": "src-vis-ep1",
                                "Name": "Secret Pilot",
                                "Type": "Episode",
                                "SeriesId": "src-vis-s1",
                                "ParentId": "src-vis-sn1",
                                "ParentIndexNumber": 1,
                                "IndexNumber": 1,
                                "Path": ep_file,
                                "ProviderIds": {}
                            }],
                            "TotalRecordCount": 1
                        }))
                        .into_response();
                    }
                    if parent == "lib-tv" && include.contains("Series") {
                        return Json(json!({
                            "Items": [{
                                "Id": "src-vis-s1",
                                "Name": "Restricted Show",
                                "Type": "Series",
                                "ProviderIds": { "Tmdb": series_tmdb }
                            }],
                            "TotalRecordCount": 1
                        }))
                        .into_response();
                    }
                    if parent == "lib-boxsets" && include == "BoxSet" {
                        return Json(json!({
                            "Items": [{
                                "Id": "src-vis-col1",
                                "Name": "Curated Saga",
                                "Type": "BoxSet",
                                "ProviderIds": {}
                            }],
                            "TotalRecordCount": 1
                        }))
                        .into_response();
                    }
                    if parent == "src-vis-col1" {
                        match col_mode.load(Ordering::SeqCst) {
                            1 => {
                                return (
                                    StatusCode::INTERNAL_SERVER_ERROR,
                                    "upstream collection member failure",
                                )
                                    .into_response();
                            }
                            2 => {
                                return Json(json!({
                                    "Items": [
                                        {
                                            "Id": "src-vis-m1",
                                            "Name": "Visible Film",
                                            "Type": "Movie",
                                            "Path": movie_file,
                                            "ProviderIds": { "Tmdb": movie_tmdb }
                                        },
                                        {
                                            "Id": "src-vis-unmatched",
                                            "Name": "Missing Home Video",
                                            "Type": "Movie",
                                            "Path": "/unmapped/missing.mkv",
                                            "ProviderIds": {}
                                        }
                                    ],
                                    "TotalRecordCount": 2
                                }))
                                .into_response();
                            }
                            _ => {
                                return Json(json!({
                                    "Items": [{
                                        "Id": "src-vis-m1",
                                        "Name": "Visible Film",
                                        "Type": "Movie",
                                        "Path": movie_file,
                                        "ProviderIds": { "Tmdb": movie_tmdb }
                                    }],
                                    "TotalRecordCount": 1
                                }))
                                .into_response();
                            }
                        }
                    }
                    Json(json!({ "Items": [], "TotalRecordCount": 0 })).into_response()
                }
            }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, mock_router).await.unwrap() });

    // Run 1: Import both libraries, collection, and restricted guest user.
    let resp = app
        .post("/Linlang/Import/Emby")
        .header("X-Emby-Authorization", emby_auth_header(&admin_token))
        .json(&json!({
            "ServerUrl": mock_url,
            "ApiKey": "mock-key",
            "ImportAllLibraries": true,
            "ImportAllUsers": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    let job1 = wait_for_job_done(
        &app,
        &admin_token,
        resp.json::<Value>().await.unwrap()["Id"].as_str().unwrap(),
    )
    .await;
    assert_eq!(job1["State"], "Completed", "job1: {job1}");

    // Enable the imported guest user with an empty password so we can log in
    // and exercise REAL library-visibility routes (`/Views` and `/Items`).
    let guest_row = emby_db::repo::users::get_by_name(&pool, &guest_name)
        .await
        .unwrap()
        .expect("guest user must be imported");
    let mut guest_policy = guest_row.policy.clone();
    guest_policy["IsDisabled"] = json!(false);
    emby_db::repo::users::update_policy(&pool, guest_row.id, &guest_policy)
        .await
        .unwrap();
    emby_db::repo::users::update_password(&pool, guest_row.id, "")
        .await
        .unwrap();

    let login = app
        .post("/Users/AuthenticateByName")
        .header(
            "X-Emby-Authorization",
            r#"MediaBrowser Client="GuestApp", Device="Dev", DeviceId="guest-vis-dev", Version="1.0""#,
        )
        .json(&json!({ "Username": guest_name, "Pw": "" }))
        .send()
        .await
        .unwrap();
    assert_eq!(login.status(), StatusCode::OK);
    let guest_token = login.json::<Value>().await.unwrap()["AccessToken"]
        .as_str()
        .unwrap()
        .to_string();

    let views_body: Value = app
        .get_auth(&format!("/Users/{}/Views", guest_row.id), &guest_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let view_names: Vec<&str> = views_body["Items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v["Name"].as_str())
        .collect();
    assert!(
        view_names.contains(&"AllowedMovies"),
        "guest MUST see AllowedMovies after GUID format normalization; got views: {view_names:?}"
    );
    assert!(
        !view_names.contains(&"SecretTV"),
        "guest MUST NOT see restricted SecretTV library; got views: {view_names:?}"
    );

    let items_body: Value = app
        .get_auth(
            &format!(
                "/Users/{}/Items?Recursive=true&IncludeItemTypes=Movie,Series",
                guest_row.id
            ),
            &guest_token,
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let visible_names: Vec<&str> = items_body["Items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v["Name"].as_str())
        .collect();
    assert_eq!(
        visible_names,
        vec!["Visible Film"],
        "guest browse MUST return only the permitted library's items"
    );

    // Verify collection was created with 1 member.
    let col_id = emby_db::repo::collections::id_by_source_identity(&pool, &srv_id, "src-vis-col1")
        .await
        .unwrap()
        .expect("collection must exist");
    let count_before: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM collection_items WHERE collection_id = $1")
            .bind(col_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(count_before, 1);

    // Run 2: Collection members endpoint returns HTTP 500 -> existing members preserved & Failed == 1.
    col_mode.store(1, Ordering::SeqCst);
    let r2 = app
        .post("/Linlang/Import/Emby")
        .header("X-Emby-Authorization", emby_auth_header(&admin_token))
        .json(&json!({
            "ServerUrl": mock_url,
            "ApiKey": "mock-key",
            "LibraryIds": ["lib-boxsets"]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r2.status(), StatusCode::ACCEPTED);
    let job2 = wait_for_job_done(
        &app,
        &admin_token,
        r2.json::<Value>().await.unwrap()["Id"].as_str().unwrap(),
    )
    .await;
    assert_eq!(
        job2["SummaryJson"]["Collections"]["Failed"].as_u64(),
        Some(1)
    );
    let failure = &job2["SummaryJson"]["Failures"][0];
    assert_eq!(failure["Stage"], "collection");
    assert_eq!(failure["LibraryName"], "Collections");
    assert_eq!(failure["ItemName"], "Curated Saga");
    assert_eq!(failure["ItemType"], "BoxSet");
    let count_after_500: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM collection_items WHERE collection_id = $1")
            .bind(col_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        count_after_500, 1,
        "HTTP 500 on collection members MUST preserve existing collection items"
    );

    // Run 3: Collection members has 1 resolved + 1 unresolved -> existing members preserved & Skipped == 1.
    col_mode.store(2, Ordering::SeqCst);
    let r3 = app
        .post("/Linlang/Import/Emby")
        .header("X-Emby-Authorization", emby_auth_header(&admin_token))
        .json(&json!({
            "ServerUrl": mock_url,
            "ApiKey": "mock-key",
            "LibraryIds": ["lib-boxsets"]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r3.status(), StatusCode::ACCEPTED);
    let job3 = wait_for_job_done(
        &app,
        &admin_token,
        r3.json::<Value>().await.unwrap()["Id"].as_str().unwrap(),
    )
    .await;
    assert_eq!(
        job3["SummaryJson"]["Collections"]["Skipped"].as_u64(),
        Some(1)
    );
    let count_after_unmatched: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM collection_items WHERE collection_id = $1")
            .bind(col_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        count_after_unmatched, 1,
        "unresolved collection member MUST preserve existing collection items"
    );

    let _ = std::fs::remove_dir_all(&tmp_root);
}

/// Regression test for cross-provider / unscraped multi-version chunk boundary:
/// When two source Emby versions resolve to physical versions of the SAME local
/// movie entity (sharing one `entity.user_data_key`), one carrying `Tmdb` and
/// the other either unscraped (`{}`) or carrying only `Imdb`, separating them
/// across a 200-item batch boundary MUST NOT split them into separate batches
/// and lose the higher equal-timestamp `play_count`.
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn test_emby_migration_cross_chunk_cross_provider_and_unscraped_multiversion_merge() {
    let app = TestApp::spawn().await;
    let pool = test_pool().await;
    let suffix = &Uuid::new_v4().simple().to_string()[..8];
    let (admin_id, admin_token) =
        create_and_login_admin(&app, &pool, &format!("mig_xprov_admin_{suffix}")).await;

    let lib_id = emby_db::repo::libraries::insert(
        &pool,
        &format!("CrossProvLib_{suffix}"),
        "movies",
        &json!([format!("/tmp/xprov_{suffix}")]),
        &json!({}),
    )
    .await
    .unwrap();

    // Entity 1: Tmdb + unscraped sibling physical version sharing one entity_id.
    let tmdb_a = unique_tmdb().to_string();
    let path_a1 = format!("/tmp/xprov_{suffix}/movie_a_1080p.mkv");
    let path_a2 = format!("/tmp/xprov_{suffix}/movie_a_4k.mkv");
    let ver_a1 = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            library_id: lib_id,
            item_type: "Movie".into(),
            name: "MultiVer A".into(),
            sort_name: Some("multiver a".into()),
            path: Some(path_a1.clone()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    emby_db::repo::items::update_metadata(
        &pool,
        ver_a1,
        &emby_db::repo::items::MediaItemUpdate {
            provider_ids: Some(json!({ "Tmdb": tmdb_a })),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let ver_a2 = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            library_id: lib_id,
            item_type: "Movie".into(),
            name: "MultiVer A".into(),
            sort_name: Some("multiver a".into()),
            path: Some(path_a2.clone()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    emby_db::repo::items::merge_versions_into_primary(&pool, ver_a1, &[ver_a2])
        .await
        .unwrap();

    // Entity 2: Tmdb (9...) + Imdb (tt9...) on local entity; source sends one Imdb-only item
    // (`k:movie:imdb:...`, sorts BEFORE `8...` fillers -> batch 1) and one Tmdb-only item
    // (`k:movie:tmdb:9...`, sorts AFTER `8...` fillers -> batch 2).
    let tmdb_b = (900_000_000u64 + (Uuid::new_v4().as_u128() % 90_000_000) as u64).to_string();
    let imdb_b = format!("tt9{}", &unique_tmdb().to_string()[..7]);
    let path_b1 = format!("/tmp/xprov_{suffix}/movie_b_1080p.mkv");
    let path_b2 = format!("/tmp/xprov_{suffix}/movie_b_4k.mkv");
    let ver_b1 = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            library_id: lib_id,
            item_type: "Movie".into(),
            name: "MultiVer B".into(),
            sort_name: Some("multiver b".into()),
            path: Some(path_b1.clone()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    emby_db::repo::items::update_metadata(
        &pool,
        ver_b1,
        &emby_db::repo::items::MediaItemUpdate {
            provider_ids: Some(json!({ "Tmdb": tmdb_b, "Imdb": imdb_b })),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let ver_b2 = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            library_id: lib_id,
            item_type: "Movie".into(),
            name: "MultiVer B".into(),
            sort_name: Some("multiver b".into()),
            path: Some(path_b2.clone()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    emby_db::repo::items::merge_versions_into_primary(&pool, ver_b1, &[ver_b2])
        .await
        .unwrap();

    let srv_id = format!("srv-xprov-{suffix}");
    let src_uid = format!("src-xprov-u1-{suffix}");
    let shared_ts = "2025-07-01T12:00:00Z";

    // Build 210 filler deferred items whose canonical keys (`k:movie:tmdb:999...`)
    // sort strictly between `k:movie:imdb:tt9...` / `k:movie:tmdb:7...` and `v:<uuid>`,
    // forcing A1/A2 and B1/B2 into DIFFERENT 200-item batches unless grouped by
    // the resolved local `entity.user_data_key`.
    let mut played_items = Vec::new();
    played_items.push(json!({
        "Id": "a-001",
        "Name": "MultiVer A (Tmdb)",
        "Type": "Movie",
        "Path": path_a1,
        "ProviderIds": { "Tmdb": tmdb_a },
        "UserData": { "Played": true, "PlayCount": 1, "LastPlayedDate": shared_ts }
    }));
    played_items.push(json!({
        "Id": "a-002",
        "Name": "MultiVer A (Unscraped)",
        "Type": "Movie",
        "Path": path_a2,
        "ProviderIds": {},
        "UserData": { "Played": true, "PlayCount": 7, "LastPlayedDate": shared_ts }
    }));
    played_items.push(json!({
        "Id": "b-001",
        "Name": "MultiVer B (Tmdb)",
        "Type": "Movie",
        "Path": path_b1,
        "ProviderIds": { "Tmdb": tmdb_b },
        "UserData": { "Played": true, "PlayCount": 9, "LastPlayedDate": shared_ts }
    }));
    played_items.push(json!({
        "Id": "b-002",
        "Name": "MultiVer B (Imdb only)",
        "Type": "Movie",
        "Path": path_b2,
        "ProviderIds": { "Imdb": imdb_b },
        "UserData": { "Played": true, "PlayCount": 2, "LastPlayedDate": shared_ts }
    }));
    let filler_base = 800_000_000u64 + (Uuid::new_v4().as_u128() % 90_000_000) as u64;
    for i in 0..210u64 {
        played_items.push(json!({
            "Id": format!("f-{i:04}"),
            "Name": format!("Filler {i}"),
            "Type": "Movie",
            "ProviderIds": { "Tmdb": (filler_base + i).to_string() },
            "UserData": { "Played": true, "PlayCount": 1, "LastPlayedDate": shared_ts }
        }));
    }
    let played_items = Arc::new(played_items);
    let srv_id_c = srv_id.clone();
    let src_uid_c = src_uid.clone();

    let mock_router = Router::new()
        .route(
            "/System/Info",
            get(move || {
                let srv_id = srv_id_c.clone();
                async move {
                    Json(json!({
                        "ServerName": "XProvEmby",
                        "Version": "4.9.1.0",
                        "Id": srv_id
                    }))
                }
            }),
        )
        .route("/Library/VirtualFolders", get(|| async { Json(json!([])) }))
        .route(
            "/Users/Query",
            get(move || {
                let uid = src_uid_c.clone();
                async move {
                    Json(json!({
                        "Items": [{
                            "Id": uid,
                            "Name": "XProvUser",
                            "HasPassword": false,
                            "Policy": {},
                            "Configuration": {}
                        }],
                        "TotalRecordCount": 1
                    }))
                }
            }),
        )
        .route(
            "/Users/{uid}/Items",
            get(move |Query(q): Query<HashMap<String, String>>| {
                let items = Arc::clone(&played_items);
                async move {
                    if q.get("IsPlayed").map(String::as_str) != Some("true") {
                        return Json(json!({ "Items": [], "TotalRecordCount": 0 }));
                    }
                    let start: usize = q
                        .get("StartIndex")
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(0);
                    let limit: usize = q.get("Limit").and_then(|v| v.parse().ok()).unwrap_or(250);
                    let slice = items
                        .iter()
                        .skip(start)
                        .take(limit)
                        .cloned()
                        .collect::<Vec<_>>();
                    Json(json!({
                        "Items": slice,
                        "TotalRecordCount": items.len()
                    }))
                }
            }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, mock_router).await.unwrap() });

    let resp = app
        .post("/Linlang/Import/Emby")
        .header("X-Emby-Authorization", emby_auth_header(&admin_token))
        .json(&json!({
            "ServerUrl": mock_url,
            "ApiKey": "mock-key",
            "UserIds": [src_uid],
            "UserMappings": [{ "SourceUserId": src_uid, "TargetUserId": admin_id }],
            "ImportUserData": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    let job = wait_for_job_done(
        &app,
        &admin_token,
        resp.json::<Value>().await.unwrap()["Id"].as_str().unwrap(),
    )
    .await;
    assert_eq!(job["State"], "Completed", "job: {job}");

    let row_a = emby_db::repo::playstate::get(&pool, admin_id, ver_a1)
        .await
        .unwrap()
        .expect("MultiVer A watch state must exist");
    assert_eq!(
        row_a.play_count, 7,
        "unscraped second physical version sharing local entity_id MUST aggregate in the same batch as Tmdb version"
    );

    let row_b = emby_db::repo::playstate::get(&pool, admin_id, ver_b1)
        .await
        .unwrap()
        .expect("MultiVer B watch state must exist");
    assert_eq!(
        row_b.play_count, 9,
        "Imdb-only second physical version sharing local entity_id MUST aggregate in the same batch as Tmdb version"
    );
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn test_emby_direct_migration_without_scanner_skips_ghosts_and_supports_cancel() {
    let pool = test_pool().await;
    let suffix = &Uuid::new_v4().simple().to_string()[..8];
    let root = std::env::temp_dir().join(format!("linlang-direct-mig-{suffix}"));
    let movie_dir = root.join("movies");
    let tv_dir = root.join("tv");
    std::fs::create_dir_all(movie_dir.join("Direct Film (2024)")).unwrap();
    std::fs::create_dir_all(movie_dir.join("Strm Film (2024)")).unwrap();
    std::fs::create_dir_all(tv_dir.join("Direct Show/Season 00")).unwrap();
    std::fs::create_dir_all(tv_dir.join("Direct Show/Season 01")).unwrap();

    let m1080 = movie_dir.join("Direct Film (2024)/Direct Film 1080p.mkv");
    let m4k = movie_dir.join("Direct Film (2024)/Direct Film 4K.mkv");
    let mstrm = movie_dir.join("Strm Film (2024)/Strm Film.strm");
    let ep0 = tv_dir.join("Direct Show/Season 00/Direct Show S00E01.mkv");
    let ep1 = tv_dir.join("Direct Show/Season 01/Direct Show S01E01.mkv");
    std::fs::write(&m1080, b"1080p").unwrap();
    std::fs::write(&m4k, b"4k").unwrap();
    std::fs::write(&mstrm, b"https://cdn.example.test/strm-film.mkv\n").unwrap();
    std::fs::write(&ep0, b"special").unwrap();
    std::fs::write(&ep1, b"ep1").unwrap();

    // Deliberately spawn WITHOUT `library_scan_tx` to prove direct migration
    // does NOT require a pre-scan.
    let app = TestApp::spawn().await;
    let (admin_id, admin_token) =
        create_and_login_admin(&app, &pool, &format!("direct_mig_admin_{suffix}")).await;
    let (_, regular_token, _) = app
        .create_and_login_user(&pool, &format!("direct_mig_user_{suffix}"), false)
        .await;

    let srv_id = format!("srv-direct-{suffix}");
    let movie_tmdb = unique_tmdb().to_string();
    let movie_imdb = format!("tt{}", unique_tmdb());
    let strm_tmdb = unique_tmdb().to_string();
    let series_tmdb = unique_tmdb().to_string();
    let actor_tmdb = unique_tmdb().to_string();
    // Seed pre-existing IMDb watch history to prove `insert_migrated_item`
    // upgrades alias keys (`movie:imdb:*` -> `movie:tmdb:*`) on fresh insert.
    sqlx::query(
        r#"INSERT INTO user_item_data (user_id, data_key, played, play_count, is_favorite)
           VALUES ($1, $2, TRUE, 4, TRUE)"#,
    )
    .bind(admin_id)
    .bind(format!("movie:imdb:{movie_imdb}"))
    .execute(&pool)
    .await
    .unwrap();
    // Valid 1x1 transparent PNG (67 bytes).
    let tiny_png: Vec<u8> = vec![
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00,
        0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49,
        0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];

    let stall_items = Arc::new(AtomicBool::new(false));
    let entered_stall = Arc::new(tokio::sync::Notify::new());
    let release_stall = Arc::new(tokio::sync::Notify::new());
    let stall_images = Arc::new(AtomicBool::new(false));
    let entered_image_stall = Arc::new(tokio::sync::Notify::new());
    let release_image_stall = Arc::new(tokio::sync::Notify::new());

    let movie_dir_s = movie_dir.to_string_lossy().into_owned();
    let tv_dir_s = tv_dir.to_string_lossy().into_owned();
    let m1080_s = m1080.to_string_lossy().into_owned();
    let m4k_s = m4k.to_string_lossy().into_owned();
    let mstrm_s = mstrm.to_string_lossy().into_owned();
    let ghost_movie_s = movie_dir
        .join("Ghost Film/Ghost.mkv")
        .to_string_lossy()
        .into_owned();
    let ep0_s = ep0.to_string_lossy().into_owned();
    let ep1_s = ep1.to_string_lossy().into_owned();
    let ghost_ep_s = tv_dir
        .join("Ghost Show/Season 01/Ghost S01E01.mkv")
        .to_string_lossy()
        .into_owned();

    let srv_c = srv_id.clone();
    let movie_dir_c = movie_dir_s.clone();
    let tv_dir_c = tv_dir_s.clone();
    let movie_tmdb_c = movie_tmdb.clone();
    let movie_imdb_c = movie_imdb.clone();
    let strm_tmdb_c = strm_tmdb.clone();
    let series_tmdb_c = series_tmdb.clone();
    let actor_tmdb_c = actor_tmdb.clone();
    let m1080_c = m1080_s.clone();
    let m4k_c = m4k_s.clone();
    let mstrm_c = mstrm_s.clone();
    let ghost_movie_c = ghost_movie_s.clone();
    let ep0_c = ep0_s.clone();
    let ep1_c = ep1_s.clone();
    let ghost_ep_c = ghost_ep_s.clone();
    let png_c = tiny_png.clone();
    let stall_c = Arc::clone(&stall_items);
    let entered_c = Arc::clone(&entered_stall);
    let release_c = Arc::clone(&release_stall);
    let stall_img_c = Arc::clone(&stall_images);
    let entered_img_c = Arc::clone(&entered_image_stall);
    let release_img_c = Arc::clone(&release_image_stall);

    let mock_router = Router::new()
        .route(
            "/System/Info",
            get(move || {
                let srv = srv_c.clone();
                async move {
                    Json(json!({ "ServerName": "DirectEmby", "Version": "4.9.1.0", "Id": srv }))
                }
            }),
        )
        .route(
            "/Library/VirtualFolders",
            get(move || {
                let md = movie_dir_c.clone();
                let td = tv_dir_c.clone();
                async move {
                    Json(json!([
                        {
                            "Id": "lib-movies",
                            "ItemId": "lib-movies",
                            "Name": "Direct Movies",
                            "CollectionType": "movies",
                            "Locations": [md],
                            "LibraryOptions": {}
                        },
                        {
                            "Id": "lib-tv",
                            "ItemId": "lib-tv",
                            "Name": "Direct TV",
                            "CollectionType": "tvshows",
                            "Locations": [td],
                            "LibraryOptions": {}
                        }
                    ]))
                }
            }),
        )
        .route(
            "/Users/Query",
            get(|| async { Json(json!({ "Items": [], "TotalRecordCount": 0 })) }),
        )
        .route(
            "/user_usage_stats/type_filter_list",
            get(|| async { StatusCode::NOT_FOUND }),
        )
        .route(
            "/Items/{id}/Images/{image_type}",
            get({
                let png = png_c.clone();
                let stall_img = Arc::clone(&stall_img_c);
                let entered_img = Arc::clone(&entered_img_c);
                let release_img = Arc::clone(&release_img_c);
                move |AxumPath((id, _image_type)): AxumPath<(String, String)>| {
                    let png = png.clone();
                    let stall_img = Arc::clone(&stall_img);
                    let entered_img = Arc::clone(&entered_img);
                    let release_img = Arc::clone(&release_img);
                    async move {
                        if id == "m-1080" && stall_img.load(Ordering::SeqCst) {
                            entered_img.notify_one();
                            release_img.notified().await;
                        }
                        (
                            StatusCode::OK,
                            [(axum::http::header::CONTENT_TYPE, "image/png")],
                            png,
                        )
                    }
                }
            }),
        )
        .route(
            "/Items/{id}/Images/{image_type}/{index}",
            get(move || {
                let png = png_c.clone();
                async move {
                    (
                        StatusCode::OK,
                        [(axum::http::header::CONTENT_TYPE, "image/png")],
                        png,
                    )
                }
            }),
        )
        .route(
            "/Items",
            get(move |Query(q): Query<HashMap<String, String>>| {
                let movie_tmdb = movie_tmdb_c.clone();
                let movie_imdb = movie_imdb_c.clone();
                let strm_tmdb = strm_tmdb_c.clone();
                let series_tmdb = series_tmdb_c.clone();
                let actor_tmdb = actor_tmdb_c.clone();
                let m1080 = m1080_c.clone();
                let m4k = m4k_c.clone();
                let mstrm = mstrm_c.clone();
                let ghost_movie = ghost_movie_c.clone();
                let ep0 = ep0_c.clone();
                let ep1 = ep1_c.clone();
                let ghost_ep = ghost_ep_c.clone();
                let stall = Arc::clone(&stall_c);
                let entered = Arc::clone(&entered_c);
                let release = Arc::clone(&release_c);
                async move {
                    if stall.load(Ordering::SeqCst) {
                        entered.notify_one();
                        release.notified().await;
                    }
                    if let Some(ids) = q.get("Ids") {
                        if ids.contains("p-actor-1") {
                            return Json(json!({
                                "Items": [{
                                    "Id": "p-actor-1",
                                    "Name": "Direct Actor",
                                    "ProviderIds": { "Tmdb": actor_tmdb },
                                    "ImageTags": { "Primary": "actor-img" },
                                    "Overview": "Famous actor"
                                }],
                                "TotalRecordCount": 1
                            }));
                        }
                        return Json(json!({ "Items": [], "TotalRecordCount": 0 }));
                    }
                    let parent_id = q.get("ParentId").map(String::as_str).unwrap_or("");
                    let include_types = q.get("IncludeItemTypes").map(String::as_str).unwrap_or("");
                    if parent_id == "lib-movies" {
                        if include_types.contains("Movie") {
                            let items = vec![
                                json!({
                                    "Id": "m-1080",
                                    "Name": "Direct Film",
                                    "Type": "Movie",
                                    "ProductionYear": 2024,
                                    "Path": m1080,
                                    "ProviderIds": { "Tmdb": movie_tmdb, "Imdb": movie_imdb },
                                    "ImageTags": { "Primary": "m-poster" },
                                    "People": [{ "Id": "p-actor-1", "Name": "Direct Actor", "Type": "Actor", "Role": "Lead" }],
                                    "MediaSources": [{
                                        "Id": "emby-src-1",
                                        "Path": m1080,
                                        "Container": "mkv",
                                        "Size": 4_000_000_000i64,
                                        "Bitrate": 8_000_000,
                                        "RunTimeTicks": 60_000_000_000i64,
                                        "MediaStreams": [
                                            { "Index": 0, "Type": "Video", "Codec": "hevc", "Width": 1920, "Height": 1080 },
                                            { "Index": 1, "Type": "Audio", "Codec": "aac" }
                                        ]
                                    }],
                                    "Chapters": [{ "StartPositionTicks": 0, "Name": "Intro", "ImagePath": "/emby-private/ch0.jpg" }]
                                }),
                                json!({
                                    "Id": "m-4k",
                                    "Name": "Direct Film",
                                    "Type": "Movie",
                                    "ProductionYear": 2024,
                                    "Path": m4k,
                                    "ProviderIds": { "Tmdb": movie_tmdb },
                                    "MediaSources": [{
                                        "Id": "emby-src-2",
                                        "Path": m4k,
                                        "Container": "mkv",
                                        "Size": 12_000_000_000i64,
                                        "Bitrate": 24_000_000,
                                        "RunTimeTicks": 60_000_000_000i64,
                                        "MediaStreams": [
                                            { "Index": 0, "Type": "Video", "Codec": "hevc", "Width": 3840, "Height": 2160 },
                                            { "Index": 1, "Type": "Audio", "Codec": "eac3" }
                                        ]
                                    }]
                                }),
                                json!({
                                    "Id": "m-strm",
                                    "Name": "Strm Film",
                                    "Type": "Movie",
                                    "ProductionYear": 2024,
                                    "Path": mstrm,
                                    "ProviderIds": { "Tmdb": strm_tmdb }
                                }),
                                json!({
                                    "Id": "m-ghost",
                                    "Name": "Ghost Film",
                                    "Type": "Movie",
                                    "Path": ghost_movie,
                                    "ProviderIds": { "Tmdb": "9999991" }
                                }),
                            ];
                            return Json(json!({ "Items": items, "TotalRecordCount": 4 }));
                        }
                    } else if parent_id == "lib-tv" {
                        if include_types.contains("Episode") {
                            let items = vec![
                                json!({
                                    "Id": "ep-0",
                                    "Name": "Special",
                                    "Type": "Episode",
                                    "SeriesId": "tv-series-1",
                                    "SeriesName": "Direct Show",
                                    "ParentId": "tv-s0",
                                    "ParentIndexNumber": 0,
                                    "IndexNumber": 1,
                                    "Path": ep0,
                                    "RunTimeTicks": 15_000_000_000i64,
                                    "ProviderIds": {}
                                }),
                                json!({
                                    "Id": "ep-1",
                                    "Name": "Pilot",
                                    "Type": "Episode",
                                    "SeriesId": "tv-series-1",
                                    "SeriesName": "Direct Show",
                                    "ParentId": "tv-s1",
                                    "ParentIndexNumber": 1,
                                    "IndexNumber": 1,
                                    "Path": ep1,
                                    "RunTimeTicks": 25_000_000_000i64,
                                    "ProviderIds": {},
                                    "People": [{ "Id": "p-actor-1", "Name": "Direct Actor", "Type": "Actor", "Role": "Guest" }],
                                    "MediaSources": [{
                                        "Id": "emby-ep1",
                                        "Path": ep1,
                                        "Container": "mkv",
                                        "Size": 1_500_000_000i64,
                                        "Bitrate": 5_000_000,
                                        "RunTimeTicks": 25_000_000_000i64,
                                        "MediaStreams": [
                                            { "Index": 0, "Type": "Video", "Codec": "h264", "Width": 1920, "Height": 1080 },
                                            { "Index": 1, "Type": "Audio", "Codec": "aac" }
                                        ]
                                    }],
                                    "Chapters": [{ "StartPositionTicks": 1_000_000_000i64, "Name": "Opening", "MarkerType": "IntroStart" }]
                                }),
                                json!({
                                    "Id": "ep-ghost",
                                    "Name": "Ghost Ep",
                                    "Type": "Episode",
                                    "SeriesId": "tv-series-ghost",
                                    "SeriesName": "Ghost Show",
                                    "ParentId": "tv-ghost-s1",
                                    "ParentIndexNumber": 1,
                                    "IndexNumber": 1,
                                    "Path": ghost_ep,
                                    "ProviderIds": {}
                                }),
                            ];
                            return Json(json!({ "Items": items, "TotalRecordCount": 3 }));
                        }
                        if include_types.contains("Series") {
                            let items = vec![
                                json!({
                                    "Id": "tv-series-1",
                                    "Name": "Direct Show",
                                    "Type": "Series",
                                    "Overview": "Direct show overview",
                                    "ProviderIds": { "Tmdb": series_tmdb },
                                    "ImageTags": { "Primary": "s-poster" }
                                }),
                                json!({
                                    "Id": "tv-s0",
                                    "Name": "Specials",
                                    "Type": "Season",
                                    "SeriesId": "tv-series-1",
                                    "IndexNumber": 0,
                                    "ProviderIds": {}
                                }),
                                json!({
                                    "Id": "tv-s1",
                                    "Name": "Season 1",
                                    "Type": "Season",
                                    "SeriesId": "tv-series-1",
                                    "IndexNumber": 1,
                                    "ProviderIds": {}
                                }),
                                json!({
                                    "Id": "tv-series-ghost",
                                    "Name": "Ghost Show",
                                    "Type": "Series",
                                    "ProviderIds": { "Tmdb": "9999992" }
                                }),
                            ];
                            return Json(json!({ "Items": items, "TotalRecordCount": 4 }));
                        }
                    }
                    Json(json!({ "Items": [], "TotalRecordCount": 0 }))
                }
            }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, mock_router).await.unwrap() });

    // 1. Direct incremental migration WITHOUT any scanner!
    let start_resp = app
        .post("/Linlang/Import/Emby")
        .header("X-Emby-Authorization", emby_auth_header(&admin_token))
        .json(&json!({
            "ServerUrl": mock_url,
            "ApiKey": "mock-key",
            "ExpectedServerId": srv_id,
            "LibraryIds": ["lib-movies", "lib-tv"]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(start_resp.status(), StatusCode::ACCEPTED);
    let job_id = start_resp.json::<Value>().await.unwrap()["Id"]
        .as_str()
        .unwrap()
        .to_owned();
    let job = wait_for_job_done(&app, &admin_token, &job_id).await;
    assert_eq!(job["State"], "Completed", "direct migration failed: {job}");
    assert_eq!(job["Failed"], 0, "unexpected failures: {job}");
    assert!(
        job["Skipped"].as_i64().unwrap_or(0) >= 3,
        "ghost movie + ghost episode + ghost series must be skipped: {job}"
    );

    // Multi-version movies share ONE canonical entity with proper mediasource_{id},
    // chapters stripped of Emby ImagePath, and people containing PublicId + PrimaryImageTag!
    let v1080 = emby_db::repo::items::get_by_path(&pool, &m1080_s)
        .await
        .unwrap()
        .expect("1080p movie must be imported directly");
    let v4k = emby_db::repo::items::get_by_path(&pool, &m4k_s)
        .await
        .unwrap()
        .expect("4K movie must be imported directly");
    assert_eq!(
        v1080.entity_id, v4k.entity_id,
        "multi-version movies sharing Tmdb ID must merge onto one canonical entity"
    );
    assert_eq!(
        v1080.media_sources[0]["Id"],
        format!("mediasource_{}", v1080.id)
    );
    assert_eq!(
        v4k.media_sources[0]["Id"],
        format!("mediasource_{}", v4k.id)
    );
    assert!(
        v1080.chapters[0].get("ImagePath").is_none(),
        "source Emby private ImagePath must be stripped from chapters"
    );
    let first_person = &v1080.people[0];
    assert!(
        first_person["PublicId"]
            .as_str()
            .is_some_and(|s| !s.is_empty()),
        "people must carry PublicId without cache_item_person_projection: {first_person}"
    );
    assert!(
        first_person["PrimaryImageTag"]
            .as_str()
            .is_some_and(|s| !s.is_empty()),
        "people must carry PrimaryImageTag from PersonImportCache: {first_person}"
    );

    // STRM target parsed directly from .strm file!
    let vstrm = emby_db::repo::items::get_by_path(&pool, &mstrm_s)
        .await
        .unwrap()
        .expect("strm movie must be imported directly");
    assert_eq!(
        vstrm.strm_target.as_deref(),
        Some("https://cdn.example.test/strm-film.mkv")
    );

    // Ghost files & ghost series must NOT exist in DB!
    assert!(
        emby_db::repo::items::get_by_path(&pool, &ghost_movie_s)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        emby_db::repo::items::get_by_path(&pool, &ghost_ep_s)
            .await
            .unwrap()
            .is_none()
    );
    let ghost_series_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM media_entities WHERE name = 'Ghost Show' AND library_id = $1",
    )
    .bind(
        emby_db::repo::items::get_by_path(&pool, &ep1_s)
            .await
            .unwrap()
            .unwrap()
            .library_id,
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        ghost_series_count, 0,
        "ghost Series with no disk files must not be created"
    );

    // TV hierarchy + user_data_key + chapters + library_item_counts verified!
    let ep1_row = emby_db::repo::items::get_by_path(&pool, &ep1_s)
        .await
        .unwrap()
        .expect("Episode 1 must be imported directly");
    assert!(ep1_row.series_id.is_some() && ep1_row.season_id.is_some());
    assert_eq!(ep1_row.intro_start_ticks, Some(1_000_000_000));
    let ep1_udk: String =
        sqlx::query_scalar("SELECT user_data_key FROM media_entities WHERE id = $1")
            .bind(ep1_row.entity_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(ep1_udk, format!("episode:tmdb:{series_tmdb}:s1:e1"));

    let movie_count: i64 = sqlx::query_scalar(
        "SELECT item_count FROM library_item_counts WHERE library_id = $1 AND item_type = 'Movie'",
    )
    .bind(v1080.library_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        movie_count, 2,
        "2 unique movie entities (Direct Film + Strm Film)"
    );

    // Pre-existing IMDb watch history must have upgraded to TMDB canonical key on fresh insert.
    let upgraded_ud: (bool, i32, bool) = sqlx::query_as(
        "SELECT played, play_count, is_favorite FROM user_item_data WHERE user_id = $1 AND data_key = $2",
    )
    .bind(admin_id)
    .bind(format!("movie:tmdb:{movie_tmdb}"))
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(upgraded_ud, (true, 4, true));

    // Non-admin Cancel must be rejected with 403; Cancel on finished job returns 404.
    let forbidden_cancel = app
        .post(&format!("/Linlang/Import/Emby/{job_id}/Cancel"))
        .header("X-Emby-Authorization", emby_auth_header(&regular_token))
        .send()
        .await
        .unwrap();
    assert_eq!(forbidden_cancel.status(), StatusCode::FORBIDDEN);
    let finished_cancel = app
        .post(&format!("/Linlang/Import/Emby/{job_id}/Cancel"))
        .header("X-Emby-Authorization", emby_auth_header(&admin_token))
        .send()
        .await
        .unwrap();
    assert_eq!(finished_cancel.status(), StatusCode::NOT_FOUND);

    // 2. Idempotent re-run succeeds with 0 failures and no duplicate versions!
    let rerun_resp = app
        .post("/Linlang/Import/Emby")
        .header("X-Emby-Authorization", emby_auth_header(&admin_token))
        .json(&json!({
            "ServerUrl": mock_url,
            "ApiKey": "mock-key",
            "ExpectedServerId": srv_id,
            "LibraryIds": ["lib-movies", "lib-tv"]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(rerun_resp.status(), StatusCode::ACCEPTED);
    let rerun_id = rerun_resp.json::<Value>().await.unwrap()["Id"]
        .as_str()
        .unwrap()
        .to_owned();
    let rerun_job = wait_for_job_done(&app, &admin_token, &rerun_id).await;
    assert_eq!(rerun_job["State"], "Completed", "rerun failed: {rerun_job}");
    assert_eq!(rerun_job["Failed"], 0);

    // 3. Cancel / Stop running migration job via POST /Linlang/Import/Emby/{id}/Cancel!
    stall_items.store(true, Ordering::SeqCst);
    let cancel_start = app
        .post("/Linlang/Import/Emby")
        .header("X-Emby-Authorization", emby_auth_header(&admin_token))
        .json(&json!({
            "ServerUrl": mock_url,
            "ApiKey": "mock-key",
            "ExpectedServerId": srv_id,
            "LibraryIds": ["lib-movies", "lib-tv"]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(cancel_start.status(), StatusCode::ACCEPTED);
    let cancel_job_id = cancel_start.json::<Value>().await.unwrap()["Id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Wait until the worker is actively blocked fetching /Items.
    tokio::time::timeout(Duration::from_secs(5), entered_stall.notified())
        .await
        .expect("worker must enter stalled /Items request");

    let cancel_resp = app
        .post(&format!("/Linlang/Import/Emby/{cancel_job_id}/Cancel"))
        .header("X-Emby-Authorization", emby_auth_header(&admin_token))
        .send()
        .await
        .unwrap();
    assert_eq!(cancel_resp.status(), StatusCode::ACCEPTED);

    let cancelled_job = wait_for_job_done(&app, &admin_token, &cancel_job_id).await;
    assert_eq!(
        cancelled_job["State"], "Cancelled",
        "job must finish in Cancelled state: {cancelled_job}"
    );
    assert_eq!(cancelled_job["Phase"], "cancelled");
    assert!(cancelled_job["Error"].is_null());
    assert!(
        cancelled_job["Libraries"]
            .as_array()
            .unwrap()
            .iter()
            .any(|l| l["State"] == "Cancelled")
    );

    // Cancelled job can be deleted cleanly AND releases the migration semaphore!
    let del_resp = app
        .delete(&format!("/Linlang/Import/Emby/{cancel_job_id}"))
        .header("X-Emby-Authorization", emby_auth_header(&admin_token))
        .send()
        .await
        .unwrap();
    assert_eq!(del_resp.status(), StatusCode::NO_CONTENT);

    stall_items.store(false, Ordering::SeqCst);
    release_stall.notify_waiters();
    let after_cancel = app
        .post("/Linlang/Import/Emby")
        .header("X-Emby-Authorization", emby_auth_header(&admin_token))
        .json(&json!({
            "ServerUrl": mock_url,
            "ApiKey": "mock-key",
            "ExpectedServerId": srv_id,
            "LibraryIds": ["lib-movies"]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        after_cancel.status(),
        StatusCode::ACCEPTED,
        "semaphore must be released after cancellation"
    );
    let after_id = after_cancel.json::<Value>().await.unwrap()["Id"]
        .as_str()
        .unwrap()
        .to_owned();
    let after_job = wait_for_job_done(&app, &admin_token, &after_id).await;
    assert_eq!(after_job["State"], "Completed");

    // 4. Cancel during stalled artwork download MUST abort immediately (never hang in join()).
    stall_images.store(true, Ordering::SeqCst);
    let art_cancel_start = app
        .post("/Linlang/Import/Emby")
        .header("X-Emby-Authorization", emby_auth_header(&admin_token))
        .json(&json!({
            "ServerUrl": mock_url,
            "ApiKey": "mock-key",
            "ExpectedServerId": srv_id,
            "LibraryIds": ["lib-movies"]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(art_cancel_start.status(), StatusCode::ACCEPTED);
    let art_cancel_id = art_cancel_start.json::<Value>().await.unwrap()["Id"]
        .as_str()
        .unwrap()
        .to_owned();
    tokio::time::timeout(Duration::from_secs(5), entered_image_stall.notified())
        .await
        .expect("artwork pipeline must enter stalled image download");
    let art_cancel_resp = app
        .post(&format!("/Linlang/Import/Emby/{art_cancel_id}/Cancel"))
        .header("X-Emby-Authorization", emby_auth_header(&admin_token))
        .send()
        .await
        .unwrap();
    assert_eq!(art_cancel_resp.status(), StatusCode::ACCEPTED);
    // Must complete promptly BEFORE `release_image_stall` is ever notified!
    let art_cancelled = tokio::time::timeout(
        Duration::from_secs(3),
        wait_for_job_done(&app, &admin_token, &art_cancel_id),
    )
    .await
    .expect("cancelling during artwork drain must abort immediately without waiting on join()");
    assert_eq!(art_cancelled["State"], "Cancelled");
    stall_images.store(false, Ordering::SeqCst);
    release_image_stall.notify_waiters();

    let _ = std::fs::remove_dir_all(&root);
}

mod lazy_tv {
    use super::*;
    use crate::common::empty_media_insert;
    use emby_db::{
        PgPool,
        models::MediaItemRow,
        repo::{items, libraries},
    };
    use tokio::sync::{Mutex, Notify};

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Scenario {
        Fresh,
        Existing,
        LockedCollision,
        SeasonCollision,
        TwoSeasons { numbered: bool },
        MixedUnnumbered { explicit_first: bool },
        Reimport,
        CancelAfterFailure,
        CancelPrefetch,
        FailPrefetch,
    }

    struct TvSource {
        server_id: String,
        tmdb: String,
        tvdb: String,
        scenario: Scenario,
        reimport_episodes: Mutex<Vec<Value>>,
        requests: Mutex<Vec<String>>,
        paused: Notify,
        resume: Notify,
    }

    impl TvSource {
        fn hierarchy(&self) -> Vec<Value> {
            let mut series = json!({
                "Id": "series-a", "Name": "Series A", "Type": "Series", "Path": "/tv/A",
                "Overview": "Imported overview", "ProviderIds": {"Tmdb": self.tmdb},
                "People": [{"Id": "actor-a", "Name": "Actor A", "Type": "Actor"}]
            });
            if self.scenario == Scenario::LockedCollision {
                series["ProviderIds"]["Tvdb"] = json!(self.tvdb);
            }
            if matches!(self.scenario, Scenario::Fresh | Scenario::LockedCollision) {
                series["ImageTags"] = json!({"Logo": "corrupt"});
            }
            if matches!(
                self.scenario,
                Scenario::MixedUnnumbered { .. }
                    | Scenario::Reimport
                    | Scenario::CancelAfterFailure
            ) {
                return vec![
                    series,
                    json!({
                        "Id": "season-u", "Type": "Season", "SeriesId": "series-a",
                        "Name": "Volume U", "Overview": "Explicit overview"
                    }),
                ];
            }
            if self.scenario == Scenario::SeasonCollision {
                let shared = json!({"Tmdb": format!("{}:1", self.tmdb)});
                return vec![
                    series,
                    json!({
                        "Id": "season-a", "Type": "Season", "SeriesId": "series-a",
                        "Name": "Volume A", "IndexNumber": 1, "ProviderIds": shared
                    }),
                    json!({
                        "Id": "series-b", "Type": "Series", "Name": "Series B",
                        "ProviderIds": {"Tmdb": self.tvdb}
                    }),
                    json!({
                        "Id": "season-b", "Type": "Season", "SeriesId": "series-b",
                        "Name": "Volume B", "IndexNumber": 1, "ProviderIds": shared
                    }),
                ];
            }
            if let Scenario::TwoSeasons { numbered } = self.scenario {
                let mut items = vec![series];
                for n in 1..=2 {
                    let mut season = json!({
                        "Id": format!("season-{n}"), "Type": "Season", "SeriesId": "series-a",
                        "Name": format!("Volume {n}"), "Overview": format!("Overview {n}")
                    });
                    if numbered {
                        season["IndexNumber"] = json!(n);
                    }
                    items.push(season);
                }
                return items;
            }
            vec![
                series,
                json!({
                    "Id": "season-a", "Name": "First season", "Type": "Season",
                    "SeriesId": "series-a", "IndexNumber": 1,
                    "ProviderIds": {"Tmdb": format!("{}:1", self.tmdb)}
                }),
                json!({
                    "Id": "series-b", "Name": "Series B", "Type": "Series",
                    "People": [{"Id": "actor-b", "Name": "Actor B", "Type": "Actor"}]
                }),
                json!({
                    "Id": "season-b", "Name": "Empty season", "Type": "Season",
                    "SeriesId": "series-b", "IndexNumber": 1
                }),
            ]
        }

        async fn episodes(&self) -> Vec<Value> {
            if self.scenario == Scenario::Reimport {
                return self.reimport_episodes.lock().await.clone();
            }
            if self.scenario == Scenario::CancelAfterFailure {
                return vec![malformed_episode(), episode(2, "season-u", Some(7))];
            }
            if self.scenario == Scenario::SeasonCollision {
                let mut second = episode(2, "season-b", Some(1));
                second["SeriesId"] = json!("series-b");
                second["Path"] = json!("/tv/B/Season 01/E2.mkv");
                return vec![episode(1, "season-a", Some(1)), second];
            }
            if let Scenario::MixedUnnumbered { explicit_first } = self.scenario {
                let order = if explicit_first { [2, 1] } else { [1, 2] };
                return order
                    .into_iter()
                    .map(|n| episode(n, if n == 1 { "series-a" } else { "season-u" }, None))
                    .collect();
            }
            if matches!(self.scenario, Scenario::TwoSeasons { .. }) {
                // Share the folder so only ParentId identifies the season.
                return (1..=2)
                    .map(|n| {
                        json!({
                            "Id": format!("ep-{n}"), "Type": "Episode", "SeriesId": "series-a",
                            "ParentId": format!("season-{n}"), "IndexNumber": 1,
                            "Path": format!("/tv/A/Season 01/E{n}.mkv")
                        })
                    })
                    .collect();
            }
            (1..=3)
                .map(|n| {
                    json!({
                        "Id": format!("ep-{n}"), "Name": format!("Episode {n}"),
                        "Type": "Episode", "SeriesId": "series-a", "SeriesName": "A",
                        "ParentId": if n == 1 { "series-a" } else { "season-a" },
                        "ParentIndexNumber": 1, "IndexNumber": n,
                        "Path": format!("/tv/A/Season 01/E{n}.mkv")
                    })
                })
                .collect()
        }

        async fn page(
            State(source): State<Arc<Self>>,
            Query(query): Query<HashMap<String, String>>,
        ) -> axum::response::Response {
            if let Some(ids) = query.get("Ids") {
                source.requests.lock().await.push(format!("Ids={ids}"));
                if matches!(
                    source.scenario,
                    Scenario::Fresh | Scenario::CancelAfterFailure
                ) {
                    // Observe committed episode rows before finalization updates the parent.
                    source.paused.notify_one();
                    source.resume.notified().await;
                }
                return Json(json!({"Items": [{"Id": "actor-a", "Name": "Actor A"}]}))
                    .into_response();
            }
            let types = query.get("IncludeItemTypes").cloned().unwrap_or_default();
            source.requests.lock().await.push(types.clone());
            match types.as_str() {
                "Series,Season" => {
                    let mut items = source.hierarchy();
                    let total = items.len();
                    if matches!(
                        source.scenario,
                        Scenario::CancelPrefetch | Scenario::FailPrefetch
                    ) {
                        if query["StartIndex"] == "0" {
                            items.truncate(2);
                        } else if source.scenario == Scenario::FailPrefetch {
                            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
                        } else {
                            source.paused.notify_one();
                            source.resume.notified().await;
                            items = items.split_off(2);
                        }
                    }
                    Json(json!({"Items": items, "TotalRecordCount": total})).into_response()
                }
                "Movie,Episode,Video" => {
                    let items = source.episodes().await;
                    Json(json!({"Items": items, "TotalRecordCount": items.len()})).into_response()
                }
                _ => StatusCode::BAD_REQUEST.into_response(),
            }
        }
    }

    struct Fixture {
        app: TestApp,
        pool: PgPool,
        token: String,
        root: tempfile::TempDir,
        source: Arc<TvSource>,
    }

    impl Fixture {
        async fn new(scenario: Scenario) -> Self {
            let app = TestApp::spawn().await;
            let pool = test_pool().await;
            let server_id = format!("lazy-tv-{}", Uuid::new_v4().simple());
            let (_, token) = create_and_login_admin(&app, &pool, &server_id).await;
            let root = tempfile::tempdir().unwrap();
            let season = root.path().join("A/Season 01");
            tokio::fs::create_dir_all(&season).await.unwrap();
            for n in 1..=3 {
                tokio::fs::write(season.join(format!("E{n}.mkv")), b"episode")
                    .await
                    .unwrap();
            }
            let source = Arc::new(TvSource {
                server_id,
                tmdb: unique_tmdb().to_string(),
                tvdb: unique_tmdb().to_string(),
                scenario,
                reimport_episodes: Mutex::default(),
                requests: Mutex::default(),
                paused: Notify::new(),
                resume: Notify::new(),
            });
            Self {
                app,
                pool,
                token,
                root,
                source,
            }
        }

        async fn start(&self) -> String {
            let router = Router::new()
                .route(
                    "/System/Info",
                    get(|State(s): State<Arc<TvSource>>| async move {
                        Json(json!({"Id": s.server_id, "ServerName": "TV source"}))
                    }),
                )
                .route(
                    "/Library/VirtualFolders",
                    get(|| async {
                        Json(json!([{
                            "Id": "tv", "Name": "TV library", "CollectionType": "tvshows",
                            "Locations": ["/tv"]
                        }]))
                    }),
                )
                .route("/Users/Query", get(|| async { Json(json!({"Items": []})) }))
                .route("/Items", get(TvSource::page))
                .route(
                    "/Items/series-a/Images/Logo",
                    get(|State(s): State<Arc<TvSource>>| async move {
                        s.requests.lock().await.push("Logo".into());
                        ([(axum::http::header::CONTENT_TYPE, "image/png")], "bad png")
                    }),
                )
                .with_state(Arc::clone(&self.source));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
            let response = self
                .app
                .post_auth("/Linlang/Import/Emby", &self.token)
                .json(&json!({
                    "ServerUrl": url, "ApiKey": "mock-key", "LibraryIds": ["tv"],
                    "PathMappings": [{"From": "/tv", "To": self.root.path()}]
                }))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::ACCEPTED);
            response.json::<Value>().await.unwrap()["Id"]
                .as_str()
                .unwrap()
                .to_owned()
        }

        async fn wait_paused(&self) {
            tokio::time::timeout(Duration::from_secs(5), self.source.paused.notified())
                .await
                .expect("the expected source request did not arrive");
        }

        async fn run_episodes(&self, episodes: Vec<Value>) -> Value {
            *self.source.reimport_episodes.lock().await = episodes;
            let id = self.start().await;
            let job = wait_for_job_done(&self.app, &self.token, &id).await;
            assert_eq!(job["State"], "Completed", "{job}");
            job
        }

        async fn import_episodes(&self, episodes: Vec<Value>, expected_imported: usize) {
            let job = self.run_episodes(episodes).await;
            assert_eq!(job["Failed"], 0, "{job}");
            assert_eq!(job["Imported"], expected_imported, "{job}");
        }

        async fn seed_library(&self) -> i64 {
            libraries::insert(
                &self.pool,
                &self.source.server_id,
                "tvshows",
                &json!([self.root.path()]),
                &json!({}),
            )
            .await
            .unwrap()
        }

        async fn library_id(&self) -> i64 {
            sqlx::query_scalar(
                "SELECT id FROM libraries WHERE options->'LinlangEmbyImport'->>'ServerId' = $1",
            )
            .bind(&self.source.server_id)
            .fetch_one(&self.pool)
            .await
            .unwrap()
        }

        async fn hierarchy_counts(&self) -> (i64, i64) {
            sqlx::query_as(
                r#"SELECT
                    (SELECT count(*) FROM media_entities
                     WHERE library_id = $1 AND type IN ('Series', 'Season')),
                    (SELECT count(*) FROM media_versions
                     WHERE library_id = $1 AND is_synthetic)"#,
            )
            .bind(self.library_id().await)
            .fetch_one(&self.pool)
            .await
            .unwrap()
        }

        async fn series(&self) -> MediaItemRow {
            items::find_canonical_entity_row_by_provider(
                &self.pool,
                self.library_id().await,
                "Series",
                "Tmdb",
                &self.source.tmdb,
            )
            .await
            .unwrap()
            .unwrap()
        }

        async fn episode_at(&self, library_id: i64, n: i32) -> MediaItemRow {
            let path = self.root.path().join(format!("A/Season 01/E{n}.mkv"));
            items::get_by_path_in_library(&self.pool, library_id, &path.to_string_lossy())
                .await
                .unwrap()
                .unwrap()
        }

        async fn key_and_xmin(&self, entity_id: i64) -> (String, i64) {
            sqlx::query_as(
                "SELECT user_data_key, xmin::text::bigint FROM media_entities WHERE id = $1",
            )
            .bind(entity_id)
            .fetch_one(&self.pool)
            .await
            .unwrap()
        }

        async fn episodes(&self, series_id: i64) -> Vec<(i64, String, i64)> {
            let rows: Vec<(i64, String, i64)> = sqlx::query_as(
                r#"SELECT id, user_data_key, xmin::text::bigint FROM media_entities
                   WHERE series_id = $1 AND type = 'Episode' ORDER BY index_number"#,
            )
            .bind(series_id)
            .fetch_all(&self.pool)
            .await
            .unwrap();
            assert_eq!(rows.len(), 3);
            for (offset, (_, key, _)) in rows.iter().enumerate() {
                assert_eq!(
                    key,
                    &format!("episode:tmdb:{}:s1:e{}", self.source.tmdb, offset + 1)
                );
            }
            rows
        }
    }

    #[tokio::test]
    #[ignore = "requires a disposable PostgreSQL 18 test database"]
    async fn fresh_import_finalizes_series_without_rewriting_episode_keys() {
        let f = Fixture::new(Scenario::Fresh).await;
        let id = f.start().await;
        f.wait_paused().await;
        let series = f.series().await;
        assert_eq!(series.overview.as_deref(), Some("Imported overview"));
        assert_eq!(series.people, json!([]));
        let season =
            items::find_synthetic_season_by_number(&f.pool, series.library_id, series.id, Some(1))
                .await
                .unwrap()
                .unwrap();
        assert_eq!(season.name, "First season");
        assert_eq!(season.provider_ids["Tmdb"], format!("{}:1", f.source.tmdb));
        let before = f.episodes(series.id).await;
        f.source.resume.notify_one();

        let job = wait_for_job_done(&f.app, &f.token, &id).await;
        assert_eq!(job["State"], "Completed", "{job}");
        assert_eq!(job["Total"], 7);
        assert_eq!(job["Processed"], 7);
        assert_eq!(job["Imported"], 5);
        assert_eq!(job["Skipped"], 2, "empty series and season");
        assert_eq!(f.hierarchy_counts().await, (2, 2));
        let empty_folders: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM media_entities
               WHERE library_id = $1 AND name IN ('Series B', 'Empty season')"#,
        )
        .bind(series.library_id)
        .fetch_one(&f.pool)
        .await
        .unwrap();
        assert_eq!(empty_folders, 0);
        assert_eq!(
            *f.source.requests.lock().await,
            [
                "Series,Season",
                "Movie,Episode,Video",
                "Ids=actor-a",
                "Logo"
            ]
        );

        let finalized = f.series().await;
        assert_eq!(finalized.people[0]["Name"], "Actor A");
        let series_xmin: i64 =
            sqlx::query_scalar("SELECT xmin::text::bigint FROM media_entities WHERE id = $1")
                .bind(finalized.entity_id)
                .fetch_one(&f.pool)
                .await
                .unwrap();
        let after = f.episodes(finalized.id).await;
        assert_eq!(
            before, after,
            "episode IDs, keys and xmin must stay unchanged"
        );
        for (_, _, episode_xmin) in after {
            assert!(episode_xmin < series_xmin);
        }

        assert_eq!(job["Failed"], 1, "{job}");
        let failures = job["SummaryJson"]["Failures"].as_array().unwrap();
        assert_eq!(failures.len(), 1);
        let failure = &failures[0];
        assert_eq!(failure["Stage"], "artwork");
        assert_eq!(failure["LibraryName"], "TV library");
        assert_eq!(failure["ItemName"], "Series A");
        assert_eq!(failure["ItemType"], "Series");
        assert_eq!(failure["Path"], json!(f.root.path().join("A")));
        assert!(failure["Error"].as_str().is_some_and(|e| !e.is_empty()));
    }

    async fn import_over_existing_series(same_provider: bool) {
        let f = Fixture::new(Scenario::Existing).await;
        let library = f.seed_library().await;
        let mut seed = empty_media_insert("Original".into(), "Series", library);
        seed.is_folder = true;
        seed.is_synthetic = true;
        let survivor = if same_provider {
            seed.provider_ids = json!({"Tmdb": f.source.tmdb});
            items::insert_migrated_item(&f.pool, &seed).await.unwrap().0
        } else {
            seed.path = Some(f.root.path().join("A").to_string_lossy().into_owned());
            items::insert(&f.pool, &seed).await.unwrap()
        };

        let id = f.start().await;
        let job = wait_for_job_done(&f.app, &f.token, &id).await;
        assert_eq!(job["State"], "Completed", "{job}");
        assert_eq!(job["Failed"], 0, "{job}");
        let series = f.series().await;
        assert_eq!(series.id, survivor);
        assert_eq!(series.provider_ids["Tmdb"], f.source.tmdb);
        assert_eq!(series.name, "Series A");
        assert_eq!(series.overview.as_deref(), Some("Imported overview"));
        assert_eq!(series.people[0]["Name"], "Actor A");
        assert_eq!(f.hierarchy_counts().await, (2, 2));
        f.episodes(survivor).await;
    }

    #[tokio::test]
    #[ignore = "requires a disposable PostgreSQL 18 test database"]
    async fn reimport_upgrades_a_scanner_placeholder_in_place() {
        import_over_existing_series(false).await;
    }

    #[tokio::test]
    #[ignore = "requires a disposable PostgreSQL 18 test database"]
    async fn provider_collision_links_children_to_the_surviving_series_version() {
        import_over_existing_series(true).await;
    }

    #[tokio::test]
    #[ignore = "requires a disposable PostgreSQL 18 test database"]
    async fn locked_tvdb_collision_preserves_metadata_artwork_and_episode_keys() {
        let f = Fixture::new(Scenario::LockedCollision).await;
        let library = f.seed_library().await;
        let mut seed = empty_media_insert("Curated Locked Show".into(), "Series", library);
        seed.is_folder = true;
        seed.is_synthetic = true;
        seed.is_locked = true;
        seed.overview = Some("Curated overview".into());
        seed.people = json!([{"Id": "curated", "Name": "Curated Actor", "Type": "Actor"}]);
        seed.image_tags = json!({"Logo": "curated-logo"});
        seed.provider_ids = json!({"Tvdb": f.source.tvdb});
        let (series_id, entity_id) = items::insert_migrated_item(&f.pool, &seed).await.unwrap();

        let mut child = empty_media_insert("Existing episode".into(), "Episode", library);
        child.series_id = Some(series_id);
        child.parent_index_number = Some(1);
        child.index_number = Some(9);
        let path = f.root.path().join("A/Existing.mkv");
        child.path = Some(path.to_string_lossy().into_owned());
        let (_, child_entity) = items::insert_migrated_item(&f.pool, &child).await.unwrap();
        let series_before = f.key_and_xmin(entity_id).await;
        let child_before = f.key_and_xmin(child_entity).await;
        assert_eq!(series_before.0, format!("series:tvdb:{}", f.source.tvdb));
        assert_eq!(
            child_before.0,
            format!("episode:tvdb:{}:s1:e9", f.source.tvdb)
        );

        for _ in 0..2 {
            f.source.requests.lock().await.clear();
            let id = f.start().await;
            let job = wait_for_job_done(&f.app, &f.token, &id).await;
            assert_eq!(job["State"], "Completed", "{job}");
            assert_eq!(job["Failed"], 0, "{job}");
            assert_eq!(job["Total"], 7);
            assert_eq!(job["Processed"], 7);
            assert_eq!(job["Imported"], 5);
            assert_eq!(job["Skipped"], 2);
            assert_eq!(
                *f.source.requests.lock().await,
                ["Series,Season", "Movie,Episode,Video"],
                "the preserved series must not fetch cast or artwork"
            );
            assert_eq!(f.hierarchy_counts().await, (2, 2));
            let series = items::get_by_id(&f.pool, series_id).await.unwrap().unwrap();
            assert_eq!(series.entity_id, entity_id);
            assert!(series.is_locked);
            assert_eq!(series.name, seed.name);
            assert_eq!(series.overview, seed.overview);
            assert_eq!(series.people, seed.people);
            assert_eq!(series.image_tags, seed.image_tags);
            assert_eq!(series.provider_ids, seed.provider_ids);
            assert_eq!(f.key_and_xmin(entity_id).await, series_before);
            assert_eq!(f.key_and_xmin(child_entity).await, child_before);
            for n in 1..=3 {
                let episode = f.episode_at(library, n).await;
                assert_eq!(episode.series_id, Some(series_id));
                assert_eq!(
                    f.key_and_xmin(episode.entity_id).await.0,
                    format!("episode:tvdb:{}:s1:e{n}", f.source.tvdb)
                );
            }
        }
    }

    #[tokio::test]
    #[ignore = "requires a disposable PostgreSQL 18 test database"]
    async fn locked_season_on_an_existing_path_preserves_curated_fields() {
        let f = Fixture::new(Scenario::Reimport).await;
        let episodes = vec![episode(1, "season-u", Some(7))];
        f.import_episodes(episodes.clone(), 3).await;
        let child = f.episode_at(f.library_id().await, 1).await;
        let id = child.season_id.unwrap();
        let curated = items::MediaItemUpdate {
            name: Some("Curated Volume".into()),
            is_locked: Some(true),
            provider_ids: Some(json!({"Tvdb": f.source.tvdb})),
            people: Some(json!([{"Name": "Curated Actor"}])),
            image_tags: Some(json!({"Logo": "curated"})),
            ..Default::default()
        };
        items::update_metadata(&f.pool, id, &curated).await.unwrap();
        let before = items::get_by_id(&f.pool, id).await.unwrap().unwrap();
        let key = f.key_and_xmin(before.entity_id).await;
        // The write itself must still respect a lock acquired after cast selection.
        let write = items::MediaItemUpdate {
            name: Some("Stale".into()),
            ..Default::default()
        }
        .apply_migration(&f.pool, id, true)
        .await
        .unwrap();
        assert!(write.preserved_locked_target);
        f.import_episodes(episodes, 3).await;
        let after = items::get_by_id(&f.pool, id).await.unwrap().unwrap();
        assert!(after.is_locked);
        assert_eq!(after.name, before.name);
        assert_eq!(after.people, before.people);
        assert_eq!(after.image_tags, before.image_tags);
        assert_eq!(after.provider_ids, before.provider_ids);
        assert_eq!(f.key_and_xmin(after.entity_id).await, key);
    }

    #[tokio::test]
    #[ignore = "requires a disposable PostgreSQL 18 test database"]
    async fn finalization_redirect_to_a_locked_series_skips_artwork() {
        let f = Fixture::new(Scenario::LockedCollision).await;
        let library = f.seed_library().await;
        let mut survivor = empty_media_insert("Curated".into(), "Series", library);
        survivor.is_folder = true;
        survivor.is_synthetic = true;
        survivor.is_locked = true;
        survivor.provider_ids = json!({"Tvdb": f.source.tvdb});
        survivor.image_tags = json!({"Logo": "original"});
        let (id, entity) = items::insert_migrated_item(&f.pool, &survivor)
            .await
            .unwrap();
        let before = f.key_and_xmin(entity).await;
        // The direct folder path wins in the physical pass. The collision
        // becomes visible only when the placeholder receives provider IDs.
        let mut placeholder = empty_media_insert("Scanned".into(), "Series", library);
        placeholder.is_folder = true;
        placeholder.is_synthetic = true;
        placeholder.path = Some(f.root.path().join("A").to_string_lossy().into_owned());
        items::insert(&f.pool, &placeholder).await.unwrap();

        let job_id = f.start().await;
        let job = wait_for_job_done(&f.app, &f.token, &job_id).await;
        assert_eq!(job["State"], "Completed", "{job}");
        assert_eq!(job["Failed"], 0, "{job}");
        assert!(!f.source.requests.lock().await.iter().any(|r| r == "Logo"));
        assert_eq!(f.hierarchy_counts().await, (2, 2));
        let actual = items::get_by_id(&f.pool, id).await.unwrap().unwrap();
        assert_eq!(actual.name, survivor.name);
        assert_eq!(actual.people, survivor.people);
        assert_eq!(actual.image_tags, survivor.image_tags);
        assert_eq!(actual.provider_ids, survivor.provider_ids);
        assert_eq!(f.key_and_xmin(entity).await, before);
        for n in 1..=3 {
            let child = f.episode_at(library, n).await;
            assert_eq!(child.series_id, Some(id));
            assert_eq!(
                f.key_and_xmin(child.entity_id).await.0,
                format!("episode:tvdb:{}:s1:e{n}", f.source.tvdb)
            );
        }
    }

    #[tokio::test]
    #[ignore = "requires a disposable PostgreSQL 18 test database"]
    async fn season_provider_collision_cannot_link_episodes_across_series() {
        let f = Fixture::new(Scenario::SeasonCollision).await;
        let folder = f.root.path().join("B/Season 01");
        tokio::fs::create_dir_all(&folder).await.unwrap();
        let path = folder.join("E2.mkv");
        tokio::fs::write(&path, b"episode B").await.unwrap();

        for _ in 0..2 {
            let id = f.start().await;
            let job = wait_for_job_done(&f.app, &f.token, &id).await;
            assert_eq!(job["State"], "Completed", "{job}");
            assert_eq!(job["Failed"], 0, "{job}");
            assert_eq!(job["Imported"], 6, "{job}");
            assert_eq!(f.hierarchy_counts().await, (4, 4));
            let library = f.library_id().await;
            let a = f.episode_at(library, 1).await;
            let b = items::get_by_path_in_library(&f.pool, library, &path.to_string_lossy())
                .await
                .unwrap()
                .unwrap();
            assert_ne!(a.series_id, b.series_id);
            assert_ne!(a.season_id, b.season_id);
            for (child, suffix) in [(&a, "A"), (&b, "B")] {
                let season = items::get_by_id(&f.pool, child.season_id.unwrap())
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(child.parent_id, Some(season.id));
                assert_eq!(season.series_id, child.series_id);
                assert_eq!(season.parent_id, child.series_id);
                assert_eq!(season.name, format!("Volume {suffix}"));
                assert_eq!(
                    season.extra_data["LinlangEmbyImport"]["ItemId"],
                    format!("season-{}", suffix.to_lowercase())
                );
                if suffix == "A" {
                    assert_eq!(season.provider_ids["Tmdb"], format!("{}:1", f.source.tmdb));
                } else {
                    assert!(season.provider_ids.get("Tmdb").is_none());
                }
            }
        }
    }

    async fn assert_distinct_seasons(numbered: bool) {
        let f = Fixture::new(Scenario::TwoSeasons { numbered }).await;
        let id = f.start().await;
        let job = wait_for_job_done(&f.app, &f.token, &id).await;
        assert_eq!(job["State"], "Completed", "{job}");
        assert_eq!(job["Failed"], 0, "{job}");
        assert_eq!(job["Imported"], 5, "{job}");
        assert_eq!(f.hierarchy_counts().await, (3, 3));
        let series = f.series().await;
        let mut season_ids = Vec::new();
        for n in 1..=2 {
            let episode = f.episode_at(series.library_id, n).await;
            let season_id = episode.season_id.unwrap();
            season_ids.push(season_id);
            assert_eq!(episode.parent_id, Some(season_id));
            assert_eq!(episode.series_id, Some(series.id));
            assert_eq!(episode.parent_index_number, numbered.then_some(n));
            let season = items::get_by_id(&f.pool, season_id).await.unwrap().unwrap();
            assert_eq!(season.r#type, "Season");
            assert_eq!(season.series_id, Some(series.id));
            assert_eq!(season.parent_id, Some(series.id));
            assert_eq!(season.index_number, numbered.then_some(n));
            assert_eq!(season.name, format!("Volume {n}"));
            assert_eq!(season.overview, Some(format!("Overview {n}")));
            assert_eq!(
                season.extra_data["LinlangEmbyImport"]["ItemId"],
                format!("season-{n}")
            );
            if numbered {
                assert_eq!(
                    f.key_and_xmin(episode.entity_id).await.0,
                    format!("episode:tmdb:{}:s{n}:e1", f.source.tmdb)
                );
            }
        }
        assert_ne!(season_ids[0], season_ids[1]);
    }

    #[tokio::test]
    #[ignore = "requires a disposable PostgreSQL 18 test database"]
    async fn explicit_parents_use_distinct_prefetched_season_numbers() {
        assert_distinct_seasons(true).await;
    }

    #[tokio::test]
    #[ignore = "requires a disposable PostgreSQL 18 test database"]
    async fn explicit_parents_keep_unnumbered_seasons_distinct() {
        assert_distinct_seasons(false).await;
    }

    #[tokio::test]
    #[ignore = "requires a disposable PostgreSQL 18 test database"]
    async fn mixed_unnumbered_parents_keep_the_same_seasons_in_both_orders() {
        for explicit_first in [false, true] {
            let f = Fixture::new(Scenario::MixedUnnumbered { explicit_first }).await;
            let id = f.start().await;
            let job = wait_for_job_done(&f.app, &f.token, &id).await;
            assert_eq!(job["State"], "Completed", "{job}");
            assert_eq!(job["Failed"], 0, "{job}");
            assert_eq!(job["Imported"], 4, "{job}");
            assert_eq!(f.hierarchy_counts().await, (3, 3));

            let series = f.series().await;
            let implicit = f.episode_at(series.library_id, 1).await;
            let explicit = f.episode_at(series.library_id, 2).await;
            let folder = f.root.path().join("A/Season 01");
            assert_ne!(implicit.season_id, explicit.season_id);

            // Repeat the lookup with both seasons present and no cache.
            let lookup = async |server_id: &str, source_id: Option<&str>| {
                items::MigrationSeasonTarget::find_without_season_number(
                    &f.pool,
                    series.library_id,
                    series.id,
                    server_id,
                    source_id,
                )
                .await
                .unwrap()
            };
            assert_eq!(lookup("another-server", Some("season-u")).await, None);
            for (episode, source_id) in [(&implicit, None), (&explicit, Some("season-u"))] {
                let target = lookup(&f.source.server_id, source_id).await.unwrap();
                assert_eq!(target.index_number, None);
                let season_id = target.id;
                assert_eq!(episode.series_id, Some(series.id));
                assert_eq!(episode.season_id, Some(season_id));
                assert_eq!(episode.parent_id, Some(season_id));
                assert_eq!(episode.parent_index_number, None);
                let season = items::get_by_id(&f.pool, season_id).await.unwrap().unwrap();
                assert_eq!(season.r#type, "Season");
                assert_eq!(season.series_id, Some(series.id));
                assert_eq!(season.parent_id, Some(series.id));
                assert_eq!(season.index_number, None);
                if let Some(pid) = source_id {
                    assert_eq!(season.name, "Volume U");
                    assert_eq!(season.overview.as_deref(), Some("Explicit overview"));
                    assert_eq!(season.path.as_deref(), folder.to_str());
                    assert_eq!(
                        season.extra_data["LinlangEmbyImport"],
                        json!({"ServerId": f.source.server_id, "ItemId": pid})
                    );
                } else {
                    assert_eq!(season.name, "Season Unknown");
                    assert_eq!(season.overview, None);
                    assert_eq!(season.path, None);
                    assert!(season.extra_data.get("LinlangEmbyImport").is_none());
                }
            }
        }
    }

    fn episode(n: i32, parent: &str, number: Option<i32>) -> Value {
        let mut item = json!({
            "Id": format!("ep-{n}"), "Type": "Episode", "SeriesId": "series-a",
            "ParentId": parent, "IndexNumber": n, "Path": format!("/tv/A/Season 01/E{n}.mkv")
        });
        if let Some(number) = number {
            item["ParentIndexNumber"] = json!(number);
        }
        item
    }

    fn reimport_order(parent: &str, existing_first: bool, old_number: Option<i32>) -> Vec<Value> {
        // Keep a new episode after the path match to detect a cache overwrite.
        let mut episodes = vec![
            episode(1, parent, old_number),
            episode(2, parent, None),
            episode(3, parent, None),
        ];
        if !existing_first {
            episodes.swap(0, 1);
        }
        episodes
    }

    #[tokio::test]
    #[ignore = "requires a disposable PostgreSQL 18 test database"]
    async fn explicit_reimport_reuses_the_numbered_season_without_provider_ids() {
        for (existing_first, old_number) in [
            (false, Some(7)),
            (true, Some(7)),
            (false, None),
            (true, None),
        ] {
            let f = Fixture::new(Scenario::Reimport).await;
            f.import_episodes(vec![episode(1, "season-u", Some(7))], 3)
                .await;
            let series = f.series().await;
            let original = f.episode_at(series.library_id, 1).await;
            let season_id = original.season_id.unwrap();
            let season = items::get_by_id(&f.pool, season_id).await.unwrap().unwrap();
            assert_eq!(season.index_number, Some(7));
            assert_eq!(season.provider_ids, json!({}));
            assert_eq!(
                season.extra_data["LinlangEmbyImport"],
                json!({"ServerId": f.source.server_id, "ItemId": "season-u"})
            );

            if old_number.is_none() {
                // A previous import could leave the episode with only a fallback key.
                sqlx::query(
                    "UPDATE media_entities SET parent_index_number = NULL,
                         user_data_key = 'entity:' || id::text WHERE id = $1",
                )
                .bind(original.entity_id)
                .execute(&f.pool)
                .await
                .unwrap();
            }
            f.import_episodes(reimport_order("season-u", existing_first, old_number), 5)
                .await;
            assert_eq!(f.hierarchy_counts().await, (2, 2));
            for n in 1..=3 {
                let row = f.episode_at(series.library_id, n).await;
                assert_eq!(row.series_id, Some(series.id));
                assert_eq!(row.season_id, Some(season_id));
                assert_eq!(row.parent_id, Some(season_id));
                assert_eq!(row.parent_index_number, Some(7));
                assert_eq!(
                    f.key_and_xmin(row.entity_id).await.0,
                    format!("episode:tmdb:{}:s7:e{n}", f.source.tmdb)
                );
            }
        }
    }

    #[tokio::test]
    #[ignore = "requires a disposable PostgreSQL 18 test database"]
    async fn explicit_reimport_adds_a_season_number_in_both_episode_orders() {
        for existing_first in [false, true] {
            let f = Fixture::new(Scenario::Reimport).await;
            f.import_episodes(vec![episode(1, "season-u", None)], 3)
                .await;
            let series = f.series().await;
            let first = f.episode_at(series.library_id, 1).await;
            let season_id = first.season_id.unwrap();
            let season = items::get_by_id(&f.pool, season_id).await.unwrap().unwrap();
            assert_eq!(season.index_number, None);
            assert_eq!(season.provider_ids, json!({}));
            assert_eq!(first.parent_index_number, None);

            let mut episodes = vec![
                episode(1, "season-u", None),
                episode(2, "season-u", Some(7)),
                episode(3, "season-u", None),
            ];
            if !existing_first {
                episodes.swap(0, 1);
            }
            f.import_episodes(episodes, 5).await;
            assert_eq!(f.hierarchy_counts().await, (2, 2));
            let updated = items::get_by_id(&f.pool, season_id).await.unwrap().unwrap();
            assert_eq!(updated.entity_id, season.entity_id);
            assert_eq!(updated.index_number, Some(7));
            assert_eq!(updated.provider_ids, json!({}));
            assert_eq!(
                updated.extra_data["LinlangEmbyImport"],
                json!({"ServerId": f.source.server_id, "ItemId": "season-u"})
            );
            assert_eq!(
                f.key_and_xmin(updated.entity_id).await.0,
                format!("season:tmdb:{}:s7", f.source.tmdb)
            );
            for n in 1..=3 {
                let child = f.episode_at(series.library_id, n).await;
                assert_eq!(child.parent_id, Some(season_id));
                assert_eq!(child.season_id, Some(season_id));
                assert_eq!(child.series_id, Some(series.id));
                assert_eq!(child.parent_index_number, Some(7));
                assert_eq!(
                    f.key_and_xmin(child.entity_id).await.0,
                    format!("episode:tmdb:{}:s7:e{n}", f.source.tmdb)
                );
            }
        }
    }

    #[tokio::test]
    #[ignore = "requires a disposable PostgreSQL 18 test database"]
    async fn missing_series_id_uses_the_prefetched_parent_on_insert_and_path_match() {
        let f = Fixture::new(Scenario::Reimport).await;
        let mut item = episode(1, "season-u", Some(7));
        item.as_object_mut().unwrap().remove("SeriesId");
        f.import_episodes(vec![item.clone()], 3).await;
        let series = f.series().await;
        let child = f.episode_at(series.library_id, 1).await;
        assert_eq!(child.series_id, Some(series.id));
        assert_eq!(
            f.key_and_xmin(child.entity_id).await.0,
            format!("episode:tmdb:{}:s7:e1", f.source.tmdb)
        );
        assert_eq!(series.extra_data["LinlangEmbyImport"]["ItemId"], "series-a");
        assert_eq!(series.people[0]["Name"], "Actor A");

        // A path match alone must make the unlocked series eligible again.
        items::update_metadata(
            &f.pool,
            series.id,
            &items::MediaItemUpdate {
                name: Some("Stale".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        f.import_episodes(vec![item], 3).await;
        let refreshed = f.series().await;
        assert_eq!(refreshed.id, series.id);
        assert_eq!(refreshed.name, "Series A");
        let matched = f.episode_at(series.library_id, 1).await;
        assert_eq!(matched.id, child.id);
        assert_eq!(matched.series_id, child.series_id);
        assert_eq!(matched.season_id, child.season_id);
        assert_eq!(f.hierarchy_counts().await, (2, 2));
    }

    fn malformed_episode() -> Value {
        let mut item = episode(1, "season-u", Some(7));
        item["Name"] = json!("Bro\0ken smb://user:pass@host/share?token=secret");
        item
    }

    #[tokio::test]
    #[ignore = "requires a disposable PostgreSQL 18 test database"]
    async fn nul_failure_keeps_the_terminal_summary_and_the_next_valid_episode() {
        let f = Fixture::new(Scenario::Reimport).await;
        let job = f
            .run_episodes(vec![malformed_episode(), episode(2, "season-u", Some(7))])
            .await;
        assert_eq!(job["Failed"], 1, "{job}");
        assert_eq!(job["Processed"], 4, "{job}");
        assert_eq!(job["Imported"], 3, "{job}");
        let failures = job["SummaryJson"]["Failures"].as_array().unwrap();
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0]["Stage"], "metadata");
        assert_eq!(
            failures[0]["ItemName"],
            "Broken smb://***@host/share?token=[REDACTED]"
        );
        let stored = job.to_string();
        for forbidden in ["\\u0000", "user:pass", "secret"] {
            assert!(!stored.contains(forbidden), "{stored}");
        }
        let series = f.series().await;
        let valid = f.episode_at(series.library_id, 2).await;
        assert_eq!(valid.series_id, Some(series.id));
        assert_eq!(valid.extra_data["LinlangEmbyImport"]["ItemId"], "ep-2");
        assert_eq!(f.hierarchy_counts().await, (2, 2));
    }

    #[tokio::test]
    #[ignore = "requires a disposable PostgreSQL 18 test database"]
    async fn cancellation_after_metadata_failure_persists_the_sanitized_summary() {
        let f = Fixture::new(Scenario::CancelAfterFailure).await;
        let id = f.start().await;
        f.wait_paused().await;
        let response = f
            .app
            .post_auth(&format!("/Linlang/Import/Emby/{id}/Cancel"), &f.token)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let job = wait_for_job_done(&f.app, &f.token, &id).await;
        f.source.resume.notify_one();
        assert_eq!(job["State"], "Cancelled", "{job}");
        assert_eq!(job["Failed"], 1);
        assert_eq!(job["Imported"], 1);
        assert_eq!(job["SummaryJson"]["Failures"][0]["Stage"], "metadata");
        assert_eq!(
            job["SummaryJson"]["Failures"][0]["ItemName"],
            "Broken smb://***@host/share?token=[REDACTED]"
        );
        assert_eq!(f.hierarchy_counts().await, (2, 2));
    }

    #[tokio::test]
    #[ignore = "requires a disposable PostgreSQL 18 test database"]
    async fn failed_first_episode_removes_new_parents_and_skips_finalization() {
        let f = Fixture::new(Scenario::Reimport).await;
        let job = f.run_episodes(vec![malformed_episode()]).await;
        assert_eq!(job["Failed"], 1, "{job}");
        assert_eq!(job["Imported"], 0, "{job}");
        assert_eq!(job["Skipped"], 2, "{job}");
        assert_eq!(job["Processed"], 3, "{job}");
        assert_eq!(job["SummaryJson"]["Failures"][0]["Stage"], "metadata");
        assert_eq!(f.hierarchy_counts().await, (0, 0));
        assert_eq!(
            *f.source.requests.lock().await,
            ["Series,Season", "Movie,Episode,Video"]
        );
    }

    #[tokio::test]
    #[ignore = "requires a disposable PostgreSQL 18 test database"]
    async fn failed_first_episode_keeps_a_redirected_existing_series() {
        let f = Fixture::new(Scenario::Reimport).await;
        let library = f.seed_library().await;
        let mut seed = empty_media_insert("Curated".into(), "Series", library);
        seed.is_folder = true;
        seed.is_synthetic = true;
        seed.is_locked = true;
        seed.provider_ids = json!({"Tmdb": f.source.tmdb});
        let (id, entity) = items::insert_migrated_item(&f.pool, &seed).await.unwrap();
        let before = f.key_and_xmin(entity).await;
        let job = f.run_episodes(vec![malformed_episode()]).await;
        assert_eq!(job["Failed"], 1, "{job}");
        assert_eq!(job["Imported"], 0, "{job}");
        assert_eq!(job["Skipped"], 2, "{job}");
        assert_eq!(f.hierarchy_counts().await, (1, 1));
        assert_eq!(f.series().await.id, id);
        assert_eq!(f.key_and_xmin(entity).await, before);
    }

    #[tokio::test]
    #[ignore = "requires a disposable PostgreSQL 18 test database"]
    async fn locked_physical_redirect_preserves_entity_but_imports_version_media_and_chapters() {
        let f = Fixture::new(Scenario::Reimport).await;
        let library = f.seed_library().await;
        let ep_tmdb = unique_tmdb().to_string();

        // Seed an existing locked Episode entity backed by a 1080p physical file.
        let existing_path = f.root.path().join("A/Season 01/E1-1080p.mkv");
        tokio::fs::write(&existing_path, b"1080p").await.unwrap();
        let mut seed = empty_media_insert("Curated Ep 1".into(), "Episode", library);
        seed.is_locked = true;
        seed.path = Some(existing_path.to_string_lossy().into_owned());
        seed.provider_ids = json!({"Tmdb": ep_tmdb});
        seed.run_time_ticks = Some(18_000_000_000);
        let (locked_ver_id, locked_entity_id) =
            items::insert_migrated_item(&f.pool, &seed).await.unwrap();
        let before_entity = f.key_and_xmin(locked_entity_id).await;

        // Migrate a second physical version (4K) matching the same TMDB ID with
        // full media streams, chapters, runtime, and conflicting catalog metadata.
        let incoming = json!({
            "Id": "ep-4k",
            "Name": "Incoming Overwrite Title",
            "Type": "Episode",
            "SeriesId": "series-a",
            "SeriesName": "Alpha",
            "ParentId": "season-u",
            "SeasonName": "Season 1",
            "ParentIndexNumber": 1,
            "IndexNumber": 1,
            "Path": "/tv/A/Season 01/E1.mkv",
            "ProviderIds": {"Tmdb": ep_tmdb, "Tvdb": "999999"},
            "RunTimeTicks": 27_000_000_000_i64,
            "ImageTags": {"Primary": "incoming-ep-tag"},
            "MediaSources": [{
                "Path": "/tv/A/Season 01/E1.mkv",
                "Container": "mkv",
                "Size": 4096,
                "Bitrate": 25_000_000,
                "RunTimeTicks": 27_000_000_000_i64,
                "MediaStreams": [
                    {"Type": "Video", "Codec": "hevc", "Width": 3840, "Height": 2160, "Index": 0},
                    {"Type": "Audio", "Codec": "aac", "Index": 1}
                ]
            }],
            "Chapters": [
                {"Name": "Opening", "StartPositionTicks": 0}
            ]
        });
        f.import_episodes(vec![incoming], 3).await;

        let incoming_row = f.episode_at(library, 1).await;
        assert_ne!(incoming_row.id, locked_ver_id);
        assert_eq!(incoming_row.entity_id, locked_entity_id);
        // Locked entity catalog metadata, provider IDs, canonical key, and artwork stay untouched.
        assert_eq!(incoming_row.name, "Curated Ep 1");
        assert!(incoming_row.is_locked);
        assert_eq!(incoming_row.provider_ids, json!({"Tmdb": ep_tmdb}));
        assert_eq!(incoming_row.image_tags, json!({}));
        assert_eq!(f.key_and_xmin(locked_entity_id).await.0, before_entity.0);
        // Incoming physical version receives its own runtime, streams, and chapters.
        assert_eq!(incoming_row.run_time_ticks, Some(27_000_000_000));
        assert_eq!(incoming_row.video_codec.as_deref(), Some("hevc"));
        assert_eq!(incoming_row.width, Some(3840));
        assert_eq!(incoming_row.media_streams.as_array().map(Vec::len), Some(2));
        assert_eq!(incoming_row.chapters.as_array().map(Vec::len), Some(1));
        // Original locked version keeps its own runtime untouched.
        let locked_ver = items::get_by_id(&f.pool, locked_ver_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(locked_ver.run_time_ticks, Some(18_000_000_000));
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum PreviousSeason {
        Marked,
        Numbered,
        Physical,
        Eligible,
    }

    async fn seed_previous_season(f: &Fixture, previous: PreviousSeason) -> MediaItemRow {
        let first = match previous {
            PreviousSeason::Marked => episode(1, "season-u", None),
            PreviousSeason::Numbered => episode(1, "series-a", Some(7)),
            PreviousSeason::Physical | PreviousSeason::Eligible => episode(1, "series-a", None),
        };
        let imported = if previous == PreviousSeason::Marked {
            3
        } else {
            2
        };
        f.import_episodes(vec![first], imported).await;
        let original = f.episode_at(f.library_id().await, 1).await;
        if previous == PreviousSeason::Physical {
            let path = f.root.path().join("A/Season 01");
            sqlx::query("UPDATE media_versions SET path = $1, is_synthetic = FALSE WHERE id = $2")
                .bind(path.to_string_lossy().as_ref())
                .bind(original.season_id.unwrap())
                .execute(&f.pool)
                .await
                .unwrap();
        }
        original
    }

    #[tokio::test]
    #[ignore = "requires a disposable PostgreSQL 18 test database"]
    async fn implicit_reimport_uses_only_markerless_synthetic_unnumbered_seasons_in_both_orders() {
        for previous in [
            PreviousSeason::Marked,
            PreviousSeason::Numbered,
            PreviousSeason::Physical,
            PreviousSeason::Eligible,
        ] {
            for existing_first in [false, true] {
                let f = Fixture::new(Scenario::Reimport).await;
                let original = seed_previous_season(&f, previous).await;
                f.import_episodes(reimport_order("series-a", existing_first, None), 4)
                    .await;
                let existing = f.episode_at(original.library_id, 1).await;
                assert_eq!(existing.id, original.id);
                assert_eq!(existing.season_id, original.season_id);
                assert_eq!(existing.parent_index_number, original.parent_index_number);
                let target = items::MigrationSeasonTarget::find_without_season_number(
                    &f.pool,
                    original.library_id,
                    original.series_id.unwrap(),
                    &f.source.server_id,
                    None,
                )
                .await
                .unwrap()
                .unwrap();
                assert_eq!(target.index_number, None);
                let season = items::get_by_id(&f.pool, target.id).await.unwrap().unwrap();
                assert_eq!(season.name, "Season Unknown");
                assert!(season.extra_data.get("LinlangEmbyImport").is_none());
                let eligible = previous == PreviousSeason::Eligible;
                assert_eq!(
                    Some(target.id) == original.season_id,
                    eligible,
                    "{previous:?}, existing_first={existing_first}"
                );
                let counts = match previous {
                    PreviousSeason::Eligible => (2, 2),
                    PreviousSeason::Physical => (3, 2),
                    _ => (3, 3),
                };
                assert_eq!(f.hierarchy_counts().await, counts);
                for n in [2, 3] {
                    let row = f.episode_at(original.library_id, n).await;
                    assert_eq!(row.series_id, original.series_id);
                    assert_eq!(row.parent_id, Some(target.id));
                    assert_eq!(row.season_id, Some(target.id));
                    assert_eq!(row.parent_index_number, None);
                    assert_eq!(
                        f.key_and_xmin(row.entity_id).await.0,
                        format!("entity:{}", row.entity_id)
                    );
                }
            }
        }
    }

    #[tokio::test]
    #[ignore = "requires a disposable PostgreSQL 18 test database"]
    async fn cancellation_on_second_prefetch_page_leaves_no_hierarchy() {
        let f = Fixture::new(Scenario::CancelPrefetch).await;
        let id = f.start().await;
        f.wait_paused().await;
        let response = f
            .app
            .post_auth(&format!("/Linlang/Import/Emby/{id}/Cancel"), &f.token)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let job = wait_for_job_done(&f.app, &f.token, &id).await;
        f.source.resume.notify_one();
        assert_eq!(job["State"], "Cancelled", "{job}");
        assert_eq!(job["Processed"], 0);
        assert_eq!(job["Total"], 1);
        assert_eq!(
            *f.source.requests.lock().await,
            ["Series,Season", "Series,Season"]
        );
        assert_eq!(f.hierarchy_counts().await, (0, 0));
    }

    #[tokio::test]
    #[ignore = "requires a disposable PostgreSQL 18 test database"]
    async fn failed_prefetch_page_records_one_error_and_finalizes_the_first_page() {
        let f = Fixture::new(Scenario::FailPrefetch).await;
        let id = f.start().await;
        let job = wait_for_job_done(&f.app, &f.token, &id).await;
        assert_eq!(job["State"], "Completed", "{job}");
        assert_eq!(job["Failed"], 1, "{job}");
        assert_eq!(job["Total"], 5);
        assert_eq!(job["Processed"], 5);
        let failures = job["SummaryJson"]["Failures"].as_array().unwrap();
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0]["Stage"], "library");
        assert_eq!(failures[0]["LibraryName"], "TV library");
        assert_eq!(failures[0]["ItemName"], "TV library");
        assert_eq!(failures[0]["ItemType"], "Library");
        assert!(failures[0]["Error"].as_str().unwrap().contains("500"));
        let series = f.series().await;
        assert_eq!(series.people[0]["Name"], "Actor A");
        f.episodes(series.id).await;
    }
}

mod verified_playback {
    use super::*;
    use crate::common::{empty_media_insert, insert_test_library, insert_test_series_and_episodes};
    use chrono::DateTime;
    use emby_db::PgPool;
    use emby_db::repo::{
        items, playstate,
        user_data_key::{self, ResolvedMediaRef},
    };

    async fn fixture() -> (TestApp, PgPool, Uuid) {
        let app = TestApp::spawn().await;
        let pool = test_pool().await;
        let name = format!("migration_watch_{}", Uuid::new_v4().simple());
        let user = emby_db::repo::users::insert(&pool, &name, "", &json!({}), &json!({}))
            .await
            .unwrap();
        (app, pool, user)
    }

    async fn movie(pool: &PgPool, tmdb: &str) -> i64 {
        let name = format!("MigrationMovie_{}", Uuid::new_v4().simple());
        let library = insert_test_library(pool, &name, "movies").await;
        let mut row = empty_media_insert(name.clone(), "Movie", library);
        row.path = Some(format!("/media/{name}.mkv"));
        row.provider_ids = json!({"Tmdb": tmdb});
        items::insert(pool, &row).await.unwrap()
    }

    fn watch(media_ref: ResolvedMediaRef) -> playstate::ImportedUserItemData {
        playstate::ImportedUserItemData {
            media_ref,
            played: true,
            play_count: 3,
            playback_position_ticks: 0,
            is_favorite: false,
            last_played_date: None,
            rating: None,
            hide_from_resume: None,
        }
    }

    async fn assert_rejected(pool: &PgPool, user: Uuid, reference: &ResolvedMediaRef) {
        let batch = [watch(reference.clone())];
        let stats = playstate::merge_imported_user_data_batch(pool, user, &batch)
            .await
            .unwrap();
        assert_eq!((stats.merged, stats.skipped, stats.deferred), (0, 1, 0));
        let count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM user_item_data WHERE user_id = $1")
                .bind(user)
                .fetch_one(pool)
                .await
                .unwrap();
        assert_eq!(count, 0);
    }

    #[tokio::test]
    #[ignore = "requires PostgreSQL 18"]
    async fn test_emby_migration_rejects_disjoint_providers_and_changed_canonical_keys() {
        let (_app, pool, user) = fixture().await;
        let tmdb = unique_tmdb().to_string();
        let id = movie(&pool, &tmdb).await;
        let targets = user_data_key::migration_targets_for_versions(&pool, &[id])
            .await
            .unwrap();
        assert_eq!(targets[&id].user_data_key, format!("movie:tmdb:{tmdb}"));
        let providers = vec![("tmdb".to_owned(), tmdb.clone())];
        let pinned = ResolvedMediaRef::local_target(
            targets[&id].clone(),
            "Movie".into(),
            providers.clone(),
            vec![],
            None,
            None,
        );

        // Re-identification keeps the version addressable under an unrelated IMDb ID.
        let imdb = format!("tt{}", unique_tmdb());
        sqlx::query(
            "UPDATE media_entities SET provider_ids = $2, user_data_key = $3
             WHERE id = (SELECT entity_id FROM media_versions WHERE id = $1)",
        )
        .bind(id)
        .bind(json!({"Imdb": imdb}))
        .bind(format!("movie:imdb:{imdb}"))
        .execute(&pool)
        .await
        .unwrap();
        let checked = ResolvedMediaRef::local_checked(id, "Movie", providers);
        assert_rejected(&pool, user, &checked).await;
        assert_rejected(&pool, user, &pinned).await;

        // Even a matching provider cannot authorize a different canonical key.
        sqlx::query(
            "UPDATE media_entities SET provider_ids = $2
             WHERE id = (SELECT entity_id FROM media_versions WHERE id = $1)",
        )
        .bind(id)
        .bind(json!({"Tmdb": tmdb, "Imdb": imdb}))
        .execute(&pool)
        .await
        .unwrap();
        assert_rejected(&pool, user, &pinned).await;
    }

    #[tokio::test]
    #[ignore = "requires PostgreSQL 18"]
    async fn test_emby_migration_rechecks_episode_coordinates_and_parent_series() {
        let (_app, pool, user) = fixture().await;
        let name = format!("Show_{}", Uuid::new_v4().simple());
        let library = insert_test_library(&pool, &name, "tvshows").await;
        let tmdb = unique_tmdb();
        let (series, episodes) = insert_test_series_and_episodes(
            &pool,
            library,
            &name,
            tmdb,
            10_000_000_000,
            &[(0, 1, "Special")],
        )
        .await;
        let id = episodes[0];
        let targets = user_data_key::migration_targets_for_versions(&pool, &[id])
            .await
            .unwrap();
        let reference = ResolvedMediaRef::local_target(
            targets[&id].clone(),
            "Episode".into(),
            vec![],
            vec![("tmdb".into(), tmdb.to_string())],
            Some(0),
            Some(1),
        );

        // Leave the child's stored key untouched to test independent hierarchy checks.
        for (season, episode) in [(1, 1), (0, 2), (0, 1)] {
            sqlx::query(
                "UPDATE media_entities SET parent_index_number = $2, index_number = $3
                 WHERE id = (SELECT entity_id FROM media_versions WHERE id = $1)",
            )
            .bind(id)
            .bind(season)
            .bind(episode)
            .execute(&pool)
            .await
            .unwrap();
            if (season, episode) != (0, 1) {
                assert_rejected(&pool, user, &reference).await;
            }
        }
        sqlx::query(
            "UPDATE media_entities SET provider_ids = $2
             WHERE id = (SELECT entity_id FROM media_versions WHERE id = $1)",
        )
        .bind(series)
        .bind(json!({"Imdb": "tt999"}))
        .execute(&pool)
        .await
        .unwrap();
        assert_rejected(&pool, user, &reference).await;

        sqlx::query(
            "UPDATE media_entities SET provider_ids = $2
             WHERE id = (SELECT entity_id FROM media_versions WHERE id = $1)",
        )
        .bind(series)
        .bind(json!({"Tmdb": tmdb.to_string(), "Imdb": "tt999"}))
        .execute(&pool)
        .await
        .unwrap();
        let stats = playstate::merge_imported_user_data_batch(&pool, user, &[watch(reference)])
            .await
            .unwrap();
        assert_eq!((stats.merged, stats.skipped), (1, 0));
        assert!(
            playstate::get(&pool, user, id)
                .await
                .unwrap()
                .unwrap()
                .played
        );
    }

    #[tokio::test]
    #[ignore = "requires PostgreSQL 18"]
    async fn test_emby_migration_alias_promotion_preserves_undated_watch_and_favorite() {
        let (_app, pool, user) = fixture().await;
        let key = format!("movie:tmdb:{}", unique_tmdb());
        // A synthetic inactive entity key sorts before the IMDb alias.
        let old = [
            format!("entity:9{}", unique_tmdb()),
            format!("movie:imdb:tt{}", unique_tmdb()),
        ];
        let mut tx = pool.begin().await.unwrap();
        sqlx::query(
            "INSERT INTO user_item_data (user_id, data_key, played, play_count, is_favorite)
             VALUES ($1, $2, FALSE, 0, TRUE), ($1, $3, TRUE, 3, FALSE)",
        )
        .bind(user)
        .bind(&old[0])
        .bind(&old[1])
        .execute(&mut *tx)
        .await
        .unwrap();
        user_data_key::merge_content_keys_in_tx(&mut tx, &old, &[key.clone(), key.clone()])
            .await
            .unwrap();
        tx.commit().await.unwrap();
        let rows: Vec<(String, bool, i32, bool)> = sqlx::query_as(
            "SELECT data_key, played, play_count, is_favorite
             FROM user_item_data WHERE user_id = $1",
        )
        .bind(user)
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(rows, vec![(key, true, 3, true)]);
    }

    #[tokio::test]
    #[ignore = "requires PostgreSQL 18"]
    async fn test_emby_migration_alias_ties_use_source_count_and_newer_reset_wins() {
        let (_app, pool, user) = fixture().await;
        let suffix = Uuid::new_v4().simple().to_string();
        let old = ["a", "b", "c", "d"].map(|id| format!("movie:imdb:tt{suffix}{id}"));
        let watched = format!("movie:tmdb:{suffix}1");
        let reset = format!("movie:tmdb:{suffix}2");
        let new = [watched.clone(), watched.clone(), reset.clone(), reset];
        let mut tx = pool.begin().await.unwrap();
        sqlx::query(
            "INSERT INTO user_item_data
                (user_id, data_key, played, play_count, hide_from_resume,
                 last_played_date, playback_position_updated_at)
             VALUES ($1, $2, TRUE, 1, FALSE, NOW(), NOW()),
                    ($1, $3, TRUE, 3, TRUE, NOW(), NOW()),
                    ($1, $4, TRUE, 7, TRUE, NOW() - INTERVAL '1 day', NULL),
                    ($1, $5, FALSE, 0, FALSE, NULL, NOW())",
        )
        .bind(user)
        .bind(&old[0])
        .bind(&old[1])
        .bind(&old[2])
        .bind(&old[3])
        .execute(&mut *tx)
        .await
        .unwrap();
        user_data_key::merge_content_keys_in_tx(&mut tx, &old, &new)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        let row: (i32, bool) = sqlx::query_as(
            "SELECT play_count, hide_from_resume FROM user_item_data
             WHERE user_id = $1 AND data_key = $2",
        )
        .bind(user)
        .bind(watched)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row, (3, true));
        reset_watermark(&pool, user).await;
    }

    async fn reset_watermark(pool: &PgPool, user: Uuid) -> DateTime<Utc> {
        sqlx::query_scalar(
            "SELECT playback_position_updated_at FROM user_item_data
             WHERE user_id = $1 AND NOT played AND play_count = 0
               AND playback_position_ticks = 0 AND last_played_date IS NULL
               AND NOT hide_from_resume",
        )
        .bind(user)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    #[tokio::test]
    #[ignore = "requires PostgreSQL 18"]
    async fn test_emby_migration_delayed_start_and_progress_cannot_undo_reset() {
        let (_app, pool, user) = fixture().await;
        let id = movie(&pool, &unique_tmdb().to_string()).await;
        playstate::mark_unplayed(&pool, user, id).await.unwrap();
        let t30 = reset_watermark(&pool, user).await;
        let t10 = t30 - ChronoDuration::seconds(20);
        let t20 = t30 - ChronoDuration::seconds(10);
        playstate::record_playback_started(&pool, user, id, t10)
            .await
            .unwrap();
        assert_eq!(reset_watermark(&pool, user).await, t30);
        playstate::record_playback_progress(&pool, user, id, 500_000_000, None, None, t20)
            .await
            .unwrap();
        assert_eq!(reset_watermark(&pool, user).await, t30);

        // Concurrent starts on an active watch still count in either arrival order.
        let t50 = t30 + ChronoDuration::seconds(20);
        for time in [t50, t30 + ChronoDuration::seconds(10)] {
            playstate::record_playback_started(&pool, user, id, time)
                .await
                .unwrap();
        }
        let row: (i32, DateTime<Utc>, DateTime<Utc>) = sqlx::query_as(
            "SELECT play_count, last_played_date, playback_position_updated_at
             FROM user_item_data WHERE user_id = $1",
        )
        .bind(user)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row, (2, t50, t50));
    }

    #[tokio::test]
    #[ignore = "requires PostgreSQL 18"]
    async fn test_emby_migration_direct_zero_count_reset_blocks_older_watch() {
        let (_app, pool, user) = fixture().await;
        let id = movie(&pool, &unique_tmdb().to_string()).await;
        let old = Utc::now() - ChronoDuration::days(1);
        playstate::record_playback_started(&pool, user, id, old)
            .await
            .unwrap();
        playstate::set_hide_from_resume(&pool, user, id, true)
            .await
            .unwrap();
        playstate::update_from_user_data(&pool, user, id, 0, false, None)
            .await
            .unwrap();
        let partial = playstate::get(&pool, user, id).await.unwrap().unwrap();
        assert_eq!(partial.play_count, 1);
        assert!(partial.last_played_date.is_some());
        playstate::update_from_user_data(&pool, user, id, 0, false, Some(0))
            .await
            .unwrap();
        let reset = reset_watermark(&pool, user).await;
        assert!(reset > old);
        let mut imported = watch(ResolvedMediaRef::local(id));
        imported.last_played_date = Some(old);
        playstate::merge_imported_user_data_batch(&pool, user, &[imported])
            .await
            .unwrap();
        assert_eq!(reset_watermark(&pool, user).await, reset);
    }
}
