use std::{collections::HashMap, sync::Arc, time::Duration};

use axum::{
    Extension, Json, Router,
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode},
    response::IntoResponse,
};
use emby_app::emby_migration::{SourceEmby, test_support::*};
use emby_core::{config::AppConfig, error::AppError, jobs::CancelReason, state::AppState};
use emby_media::transcode::TranscodeManager;
use reqwest::Url;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

use super::{ApiState, AuthenticatedUser, router};

async fn migration_router(is_admin: bool) -> Result<(Router, ApiState), AppError> {
    let config = AppConfig {
        database_url: "postgres://localhost/unused".into(),
        database_max_connections: 2,
        redis_url: None,
        redis_key_prefix: "test".into(),
        server_host: "127.0.0.1".into(),
        server_port: 0,
        ffmpeg_path: "ffmpeg".into(),
        ffprobe_path: "ffprobe".into(),
        transcode_dir: std::env::temp_dir(),
        cache_dir: std::env::temp_dir(),
        config_dir: std::env::temp_dir(),
        data_dir: std::env::temp_dir(),
        server_id: "migration-test".into(),
        web_dir: None,
    };
    // These paths must return before any database access.
    let pool = emby_db::PgPool::connect_lazy(&config.database_url)?;
    pool.close().await;
    let transcode = TranscodeManager::new(config.ffmpeg_path.clone(), config.transcode_dir.clone());
    let (fs_tx, _fs_rx) = tokio::sync::mpsc::channel(1);
    let (app, _, _) = AppState::new(pool, config, fs_tx, None);
    let state = ApiState::new(app, Arc::new(transcode));
    let auth = AuthenticatedUser {
        user_id: Uuid::new_v4(),
        user_name: None,
        is_admin,
        is_api_key: false,
        device_id: "test".into(),
        client_name: None,
        token: String::new(),
        session_id: String::new(),
    };
    let routes = router().with_state(state.clone()).layer(Extension(auth));
    Ok((routes, state))
}

#[tokio::test]
async fn all_migration_routes_require_admin() -> Result<(), Box<dyn std::error::Error>> {
    let (routes, _) = migration_router(false).await?;
    let root = "/Linlang/Import/Emby";
    let id = Uuid::new_v4();
    for (method, uri) in [
        (Method::POST, format!("{root}/Preview")),
        (Method::POST, root.to_owned()),
        (Method::GET, root.to_owned()),
        (Method::DELETE, format!("{root}/{id}")),
        (Method::POST, format!("{root}/{id}/Cancel")),
    ] {
        let body = json!({"ServerUrl": "http://localhost", "ApiKey": "key"});
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))?;
        let response = routes.clone().oneshot(request).await?;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }
    Ok(())
}

#[tokio::test]
async fn import_validates_defaults_before_permit() -> Result<(), Box<dyn std::error::Error>> {
    let (routes, state) = migration_router(true).await?;
    let _permit = state.try_begin_emby_migration()?;
    let mut payload = json!({"ServerUrl": "http://localhost", "ApiKey": "key"});
    for expected in [
        "Select at least one library or user",
        "An Emby migration is already running",
    ] {
        let request = Request::post("/Linlang/Import/Emby")
            .header("content-type", "application/json")
            .body(Body::from(payload.to_string()))?;
        let response = routes.clone().oneshot(request).await?;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = to_bytes(response.into_body(), 4096).await?;
        let error: Value = serde_json::from_slice(&body)?;
        assert_eq!(error["error_code"], "ValidationError");
        assert_eq!(error["message"], format!("验证错误: {expected}"));
        payload["ImportAllLibraries"] = json!(true);
    }
    Ok(())
}

#[tokio::test]
async fn cancel_returns_accepted_and_signals_the_job() -> Result<(), Box<dyn std::error::Error>> {
    let (routes, state) = migration_router(true).await?;
    let id = Uuid::new_v4();
    let (rx, _guard) = state
        .inner
        .register_job_cancellation(format!("import:{id}"));
    let request = Request::post(format!("/Linlang/Import/Emby/{id}/Cancel")).body(Body::empty())?;
    let response = routes.oneshot(request).await?;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let body = to_bytes(response.into_body(), 4096).await?;
    assert_eq!(
        serde_json::from_slice::<Value>(&body)?,
        json!({"Id": id, "State": "Cancelling"})
    );
    assert_eq!(*rx.borrow(), Some(CancelReason::UserRequested));
    Ok(())
}

async fn spawn_mock_source(router: axum::Router) -> SourceEmby {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    SourceEmby::new(&format!("http://{addr}"), "test-key").unwrap()
}

#[tokio::test]
async fn paginator_rejects_early_empty_page_when_total_not_reached() {
    use axum::{Json, extract::Query, routing::get};
    let router = axum::Router::new().route(
        "/Items",
        get(|Query(q): Query<HashMap<String, String>>| async move {
            let start: usize = q
                .get("StartIndex")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            if start == 0 {
                Json(json!({
                    "Items": [{ "Id": "a" }, { "Id": "b" }],
                    "TotalRecordCount": 5
                }))
            } else {
                Json(json!({
                    "Items": [],
                    "TotalRecordCount": 5
                }))
            }
        }),
    );
    let source = spawn_mock_source(router).await;
    let err = source
        .fetch_paginated_items("early empty test", |start| {
            let mut url = source.endpoint(&["Items"])?;
            url.query_pairs_mut()
                .append_pair("StartIndex", &start.to_string());
            Ok(url)
        })
        .await
        .expect_err("early empty page before TotalRecordCount must fail");
    assert!(
        err.to_string().contains("TotalRecordCount") || err.to_string().contains("truncated"),
        "unexpected error: {err}"
    );
}

#[tokio::test]
async fn paginator_continues_when_total_omitted_and_page_smaller_than_limit() {
    use axum::{Json, extract::Query, routing::get};
    let router = axum::Router::new().route(
        "/Items",
        get(|Query(q): Query<HashMap<String, String>>| async move {
            let start: usize = q
                .get("StartIndex")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            match start {
                0 => Json(json!({ "Items": [{ "Id": "a" }, { "Id": "b" }] })),
                2 => Json(json!({ "Items": [{ "Id": "c" }, { "Id": "d" }] })),
                _ => Json(json!({ "Items": [] })),
            }
        }),
    );
    let source = spawn_mock_source(router).await;
    let items = source
        .fetch_paginated_items("missing total test", |start| {
            let mut url = source.endpoint(&["Items"])?;
            url.query_pairs_mut()
                .append_pair("StartIndex", &start.to_string());
            Ok(url)
        })
        .await
        .unwrap();
    assert_eq!(items.len(), 4);
}

#[tokio::test]
async fn paginator_rejects_non_adjacent_cycle() {
    use axum::{Json, extract::Query, routing::get};
    let router = axum::Router::new().route(
        "/Items",
        get(|Query(q): Query<HashMap<String, String>>| async move {
            let start: usize = q
                .get("StartIndex")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            if start.is_multiple_of(2) {
                Json(json!({ "Items": [{ "Id": "a" }], "TotalRecordCount": 100 }))
            } else {
                Json(json!({ "Items": [{ "Id": "b" }], "TotalRecordCount": 100 }))
            }
        }),
    );
    let source = spawn_mock_source(router).await;
    let err = source
        .fetch_paginated_items("non-adjacent cycle test", |start| {
            let mut url = source.endpoint(&["Items"])?;
            url.query_pairs_mut()
                .append_pair("StartIndex", &start.to_string());
            Ok(url)
        })
        .await
        .expect_err("non-adjacent repeated page must fail");
    assert!(
        matches!(err, AppError::BadGateway(_)) && err.to_string().contains("重复分页"),
        "unexpected error: {err}"
    );
}

#[tokio::test]
async fn item_page_rejects_missing_items_field() {
    use axum::{Json, routing::get};
    let router = axum::Router::new().route("/Items", get(|| async { Json(json!({})) }));
    let source = spawn_mock_source(router).await;
    assert!(
        source.item_page("parent-1", "Movie", 0).await.is_err(),
        "item_page must reject response missing Items array"
    );
}

#[tokio::test]
async fn playback_history_bisection_clips_each_subwindow_so_clamped_days_zero_never_duplicates() {
    use axum::{
        Json,
        body::Body,
        extract::Query,
        http::{Response, StatusCode},
        response::IntoResponse,
        routing::get,
    };

    // Mock server:
    // - `days >= 2` streams >32 MiB to trigger `JsonFetchError::TooLarge` bisection cleanly
    // - `days == 0` clamps to 1 day (like Linlang's own Playback Reporting API),
    //   returning BOTH `end_date - 1` AND `end_date`!
    let router = axum::Router::new().route(
        "/user_usage_stats/UserPlaylist",
        get(|Query(q): Query<HashMap<String, String>>| async move {
            let days: i64 = q.get("days").and_then(|v| v.parse().ok()).unwrap_or(0);
            let end_date = q.get("end_date").cloned().unwrap_or_default();
            if days >= 2 {
                // Stream 33 MiB so `get_json_bounded` hits `JsonFetchError::TooLarge`
                // and triggers window bisection cleanly over real HTTP.
                let chunk = bytes::Bytes::from(vec![b' '; 1024 * 1024]);
                let stream = futures_util::stream::iter(
                    (0..33).map(move |_| Ok::<_, std::io::Error>(chunk.clone())),
                );
                let mut resp = Response::new(Body::from_stream(stream));
                *resp.status_mut() = StatusCode::OK;
                return resp;
            }
            let end = chrono::NaiveDate::parse_from_str(&end_date, "%Y-%m-%d").unwrap();
            let clamped_days = days.max(1);
            let start = end - chrono::Duration::days(clamped_days);
            let mut rows = Vec::new();
            let mut d = start;
            while d <= end {
                rows.push(json!({
                    "date": d.format("%Y-%m-%d").to_string(),
                    "time": "20:00:00",
                    "user_id": "u1",
                    "item_id": "m1",
                    "item_name": "Movie One",
                    "item_type": "Movie",
                    "duration": 120
                }));
                d += chrono::Duration::days(1);
            }
            Json(json!(rows)).into_response()
        }),
    );

    let source = spawn_mock_source(router).await;
    let win_start = chrono::NaiveDate::from_ymd_opt(2026, 12, 20).unwrap();
    let win_end = chrono::NaiveDate::from_ymd_opt(2026, 12, 22).unwrap();
    let rows = source
        .user_playback_history_window("u1", win_start, win_end)
        .await
        .unwrap();
    let dates: Vec<String> = rows.into_iter().map(|r| r.date).collect();
    assert_eq!(
        dates,
        vec![
            "2026-12-20".to_string(),
            "2026-12-21".to_string(),
            "2026-12-22".to_string(),
        ],
        "bisected sub-window must clip rows to its own [start, end] so clamped days=0 never duplicates Dec 21"
    );
}

#[tokio::test]
async fn preview_maps_source_auth_redirect_and_upstream_http_errors_without_500() {
    use axum::http::header;

    let unauth_source = spawn_mock_source(axum::Router::new().route(
        "/System/Info",
        axum::routing::get(|| async { StatusCode::UNAUTHORIZED }),
    ))
    .await;
    let err = unauth_source.preview().await.unwrap_err();
    let resp = err.into_response();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let msg = serde_json::from_slice::<Value>(&body).unwrap()["message"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(msg.contains("401"), "unexpected message: {msg}");
    assert!(
        msg.contains("host.docker.internal"),
        "loopback 401 should hint Docker host.docker.internal: {msg}"
    );

    let remote_url = Url::parse("http://192.168.50.10:8096/").unwrap();
    let remote_401 =
        classify_source_http_status("system info", StatusCode::UNAUTHORIZED, &remote_url);
    assert!(matches!(remote_401, AppError::ValidationError(_)));
    assert!(!remote_401.to_string().contains("host.docker.internal"));

    let forbidden_source = spawn_mock_source(axum::Router::new().route(
        "/System/Info",
        axum::routing::get(|| async { StatusCode::FORBIDDEN }),
    ))
    .await;
    assert!(matches!(
        forbidden_source.preview().await.unwrap_err(),
        AppError::ValidationError(_)
    ));

    let redirect_source = spawn_mock_source(axum::Router::new().route(
        "/System/Info",
        axum::routing::get(|| async {
            (
                StatusCode::FOUND,
                [(header::LOCATION, "https://emby.example.com/System/Info")],
            )
        }),
    ))
    .await;
    let redirect_err = redirect_source.preview().await.unwrap_err();
    assert!(matches!(redirect_err, AppError::ValidationError(_)));
    assert!(redirect_err.to_string().contains("重定向"));

    let not_found_source = spawn_mock_source(axum::Router::new().route(
        "/System/Info",
        axum::routing::get(|| async { StatusCode::NOT_FOUND }),
    ))
    .await;
    assert!(matches!(
        not_found_source.preview().await.unwrap_err(),
        AppError::ValidationError(_)
    ));

    let rate_limited_source = spawn_mock_source(axum::Router::new().route(
        "/System/Info",
        axum::routing::get(|| async { StatusCode::TOO_MANY_REQUESTS }),
    ))
    .await;
    assert!(matches!(
        rate_limited_source.preview().await.unwrap_err(),
        AppError::ServiceUnavailable(_)
    ));

    let upstream_500_source = spawn_mock_source(axum::Router::new().route(
        "/System/Info",
        axum::routing::get(|| async { StatusCode::INTERNAL_SERVER_ERROR }),
    ))
    .await;
    let resp_502 = upstream_500_source
        .preview()
        .await
        .unwrap_err()
        .into_response();
    assert_eq!(resp_502.status(), StatusCode::BAD_GATEWAY);

    let html_source = spawn_mock_source(axum::Router::new().route(
        "/System/Info",
        axum::routing::get(|| async { (StatusCode::OK, "<html><body>Login</body></html>") }),
    ))
    .await;
    let resp_html = html_source.preview().await.unwrap_err().into_response();
    assert_eq!(resp_html.status(), StatusCode::BAD_GATEWAY);
}

#[tokio::test]
async fn source_transport_connection_refused_and_timeout_never_return_500() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let closed_addr = listener.local_addr().unwrap();
    drop(listener);

    let refused_source = SourceEmby::new(&format!("http://{closed_addr}"), "test-key").unwrap();
    let refused_err = refused_source.preview().await.unwrap_err();
    assert!(matches!(refused_err, AppError::BadGateway(_)));
    assert!(
        refused_err.to_string().contains("host.docker.internal"),
        "loopback connection refused should remind about Docker networking: {refused_err}"
    );

    let slow_source = spawn_mock_source(axum::Router::new().route(
        "/System/Info",
        axum::routing::get(|| async {
            tokio::time::sleep(Duration::from_millis(200)).await;
            Json(json!({"ServerName": "Slow"}))
        }),
    ))
    .await;
    let url = slow_source.endpoint(&["System", "Info"]).unwrap();
    let timeout_err: AppError = slow_source
        .get_json_bounded(url, "system info", Some(Duration::from_millis(30)))
        .await
        .unwrap_err()
        .into();
    assert!(matches!(timeout_err, AppError::GatewayTimeout(_)));
    assert_eq!(
        timeout_err.into_response().status(),
        StatusCode::GATEWAY_TIMEOUT
    );
}

#[tokio::test]
async fn source_page_stream_prefetches_multiple_pages_in_order_and_stops_on_drop() {
    use axum::{Json, extract::Query, routing::get};
    use std::sync::atomic::{AtomicUsize, Ordering};

    let requests = Arc::new(AtomicUsize::new(0));
    let requests_clone = Arc::clone(&requests);
    let router = axum::Router::new().route(
        "/Items",
        get(move |Query(params): Query<HashMap<String, String>>| {
            let requests = Arc::clone(&requests_clone);
            async move {
                requests.fetch_add(1, Ordering::SeqCst);
                let start: usize = params
                    .get("StartIndex")
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0);
                let items = match start {
                    0 => vec![json!({"Id": "1"}), json!({"Id": "2"})],
                    2 => vec![json!({"Id": "3"}), json!({"Id": "4"})],
                    4 => vec![json!({"Id": "5"})],
                    _ => vec![],
                };
                Json(json!({ "Items": items, "TotalRecordCount": 5 }))
            }
        }),
    );

    let source = spawn_mock_source(router).await;
    let (_cancel_tx, cancel_rx) = tokio::sync::watch::channel(None);
    let mut rx = spawn_source_page_stream(
        source.clone(),
        "lib-1".into(),
        "动画电影".into(),
        "Movie,Episode,Video",
        cancel_rx.clone(),
    );

    let mut collected_ids = Vec::new();
    let mut starts = Vec::new();
    while let Some(page) = rx.recv().await {
        let page = page.expect("prefetched page should succeed");
        starts.push(page.start);
        assert_eq!(page.expected_total, Some(5));
        for item in page.items {
            collected_ids.push(item["Id"].as_str().unwrap().to_owned());
        }
    }
    assert_eq!(starts, vec![0, 2, 4]);
    assert_eq!(collected_ids, vec!["1", "2", "3", "4", "5"]);
    assert_eq!(requests.load(Ordering::SeqCst), 3);

    // Dropping the receiver early cancels prefetch cleanly without fetching all remaining pages.
    requests.store(0, Ordering::SeqCst);
    let mut rx_short = spawn_source_page_stream(
        source,
        "lib-1".into(),
        "动画电影".into(),
        "Movie,Episode,Video",
        cancel_rx,
    );
    let first = rx_short.recv().await.unwrap().unwrap();
    assert_eq!(first.start, 0);
    drop(rx_short);
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(
        requests.load(Ordering::SeqCst) <= 2,
        "dropping page stream should bound prefetched pages to at most 1 ahead"
    );
}
