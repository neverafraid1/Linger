//! End-to-end PostgreSQL + HTTP integration tests for Emby-compatible Webhooks
//! and `/Notifications/*` + `/Webhooks/*` + `/Linlang/Webhooks/*` endpoints.

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

use axum::{
    Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::post,
};
use emby_db::repo::items::{self, MediaItemInsert};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::common::{TestApp, emby_auth_header};

/// Serializes integration tests that mutate global `user_notifications` rows and
/// emit global events (`user.authenticationfailed`, `notifications.admin`) on the
/// shared test database so concurrent `TestApp` instances never cross-deliver.
static WEBHOOK_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Debug, Clone)]
struct CapturedWebhook {
    content_type: String,
    custom_secret: Option<String>,
    payload: Value,
    was_multipart: bool,
}

#[derive(Default)]
struct ReceiverState {
    received: Mutex<Vec<CapturedWebhook>>,
    fail_next_500: AtomicUsize,
}

/// Extract the JSON payload from either `multipart/form-data` (`name="data"`)
/// or raw `application/json`, mirroring MoviePilot v2 and Emby receivers.
fn parse_captured_body(content_type: &str, body: &[u8]) -> (Value, bool) {
    if let Some(boundary) = content_type
        .split(';')
        .find_map(|part| part.trim().strip_prefix("boundary="))
    {
        let boundary = boundary.trim_matches('"');
        let raw = String::from_utf8_lossy(body);
        let delimiter = format!("--{boundary}");
        for section in raw.split(&delimiter) {
            if section.contains("name=\"data\"")
                && let Some((_, part_body)) = section.split_once("\r\n\r\n")
            {
                let trimmed = part_body.trim_end_matches("\r\n").trim();
                let parsed: Value =
                    serde_json::from_str(trimmed).expect("multipart data part must be valid JSON");
                return (parsed, true);
            }
        }
        panic!("multipart/form-data webhook missing 'data' part: {raw}");
    }
    let parsed: Value = serde_json::from_slice(body).expect("raw JSON webhook body must parse");
    (parsed, false)
}

async fn spawn_mock_receiver() -> (String, Arc<ReceiverState>, tokio::task::JoinHandle<()>) {
    let state = Arc::new(ReceiverState::default());
    let router = Router::new()
        .route(
            "/hook",
            post(
                |State(st): State<Arc<ReceiverState>>, headers: HeaderMap, body: Bytes| async move {
                    if st
                        .fail_next_500
                        .try_update(Ordering::SeqCst, Ordering::SeqCst, |v| v.checked_sub(1))
                        .is_ok()
                    {
                        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
                    }
                    let content_type = headers
                        .get("content-type")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    let custom_secret = headers
                        .get("x-webhook-secret")
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_string);
                    let (payload, was_multipart) = parse_captured_body(&content_type, &body);
                    st.received.lock().unwrap().push(CapturedWebhook {
                        content_type,
                        custom_secret,
                        payload,
                        was_multipart,
                    });
                    StatusCode::OK.into_response()
                },
            ),
        )
        .with_state(Arc::clone(&state));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    (
        format!("http://{addr}/hook?token=supersecret"),
        state,
        handle,
    )
}

async fn wait_for_events(state: &Arc<ReceiverState>, min_count: usize) -> Vec<CapturedWebhook> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let snapshot = state.received.lock().unwrap().clone();
        if snapshot.len() >= min_count || tokio::time::Instant::now() >= deadline {
            return snapshot;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn db_pool() -> emby_db::PgPool {
    let url = std::env::var("TEST_DATABASE_URL")
        .or_else(|_| std::env::var("DATABASE_URL"))
        .unwrap_or_else(|_| "postgres://linlang:password@localhost:5432/linlang_test".into());
    emby_db::pool::create_pool(&url, 5).await.unwrap()
}

async fn create_user_and_login(
    app: &TestApp,
    pool: &emby_db::PgPool,
    is_admin: bool,
) -> (Uuid, String) {
    let prefix = if is_admin { "wh_admin" } else { "wh_user" };
    let username = format!("{prefix}_{}", Uuid::new_v4().simple());
    let policy = json!({
        "IsAdministrator": is_admin,
        "EnableAllFolders": true,
        "EnableAllDevices": true,
        "IsDisabled": false
    });
    let user_id = emby_db::repo::users::create_with_optional_playstate_copy(
        pool,
        &username,
        "",
        &policy,
        &json!({}),
        None,
    )
    .await
    .unwrap();

    let login = app
        .post("/Users/AuthenticateByName")
        .header("X-Emby-Authorization", emby_auth_header(""))
        .json(&json!({ "Username": username, "Pw": "" }))
        .send()
        .await
        .unwrap();
    assert_eq!(login.status(), 200);
    let body: Value = login.json().await.unwrap();
    let token = body["AccessToken"].as_str().unwrap().to_string();
    (user_id, token)
}

async fn create_admin_and_login(app: &TestApp, pool: &emby_db::PgPool) -> (Uuid, String) {
    create_user_and_login(app, pool, true).await
}

async fn create_normal_user_and_login(app: &TestApp, pool: &emby_db::PgPool) -> (Uuid, String) {
    create_user_and_login(app, pool, false).await
}

fn assert_no_null_values(val: &Value, path: &str) {
    match val {
        Value::Null => panic!("unexpected null at {path}"),
        Value::Object(map) => {
            for (k, v) in map {
                assert_no_null_values(v, &format!("{path}.{k}"));
            }
        }
        Value::Array(arr) => {
            for (idx, v) in arr.iter().enumerate() {
                assert_no_null_values(v, &format!("{path}[{idx}]"));
            }
        }
        _ => {}
    }
}

#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_webhooks_emby_rest_contract_and_permissions() {
    let app = TestApp::spawn_with_webhooks().await;
    let pool = db_pool().await;
    let (_admin_id, admin_token) = create_admin_and_login(&app, &pool).await;
    let (_user_id, user_token) = create_normal_user_and_login(&app, &pool).await;
    let (hook_url, receiver, receiver_handle) = spawn_mock_receiver().await;

    // 1. Read-only Emby metadata routes accessible to authenticated users.
    let types_resp = app
        .get_auth("/Notifications/Types", &user_token)
        .send()
        .await
        .unwrap();
    assert_eq!(types_resp.status(), 200);
    let categories: Vec<Value> = types_resp.json().await.unwrap();
    assert!(categories.iter().any(|c| c["Id"] == "library"));
    assert!(categories.iter().any(|c| c["Id"] == "playback"));

    let services_resp = app
        .get_auth("/Notifications/Services", &user_token)
        .send()
        .await
        .unwrap();
    assert_eq!(services_resp.status(), 200);
    let services: Vec<Value> = services_resp.json().await.unwrap();
    assert_eq!(services[0]["Id"], "webhooks");
    assert_eq!(
        services[0]["PluginId"],
        "85a7b1d4-fbda-4e85-a0a2-ac303c9946a4"
    );

    let defaults_resp = app
        .get_auth("/Notifications/Services/Defaults", &user_token)
        .send()
        .await
        .unwrap();
    assert_eq!(defaults_resp.status(), 200);
    let defaults: Value = defaults_resp.json().await.unwrap();
    assert_eq!(defaults["Options"]["EnableMultipartFormData"], "true");
    assert_eq!(defaults["GroupItems"], true);

    // 2. Normal user cannot list/create/test/deliveries.
    let forbidden = app
        .get_auth("/Notifications/Services/Configured", &user_token)
        .send()
        .await
        .unwrap();
    assert_eq!(forbidden.status(), 403);

    // 3. /Webhooks/Sample supports case-insensitive boolean query normalization.
    let sample_mp = app
        .get_auth(
            "/Webhooks/Sample?enablemultipartformdata=true",
            &admin_token,
        )
        .send()
        .await
        .unwrap();
    assert_eq!(sample_mp.status(), 200);
    let sample_mp_json: Value = sample_mp.json().await.unwrap();
    assert_eq!(sample_mp_json["ContentType"], "multipart/form-data");
    assert_eq!(sample_mp_json["Parts"][0]["Name"], "data");

    let sample_raw = app
        .get_auth(
            "/Webhooks/Sample?EnableMultipartFormData=false",
            &admin_token,
        )
        .send()
        .await
        .unwrap();
    assert_eq!(sample_raw.status(), 200);
    let sample_raw_json: Value = sample_raw.json().await.unwrap();
    assert_eq!(
        sample_raw_json["ContentType"],
        "application/json; charset=utf-8"
    );

    // 4. /Notifications/Services/Test accepts an unsaved config and returns 200 empty body.
    let test_resp = app
        .post("/Notifications/Services/Test")
        .header("X-Emby-Authorization", emby_auth_header(&admin_token))
        .json(&json!({
            "NotifierKey": "webhooks",
            "FriendlyName": "Unsaved Test",
            "Enabled": true,
            "Options": {
                "Url": hook_url,
                "EnableMultipartFormData": "true"
            },
            "CustomHeaders": {
                "X-Webhook-Secret": "top-secret-header"
            }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(test_resp.status(), 200);
    let captured = wait_for_events(&receiver, 1).await;
    assert_eq!(captured.len(), 1);
    assert!(captured[0].was_multipart);
    assert!(captured[0].content_type.starts_with("multipart/form-data"));
    assert_eq!(
        captured[0].custom_secret.as_deref(),
        Some("top-secret-header")
    );
    assert_eq!(captured[0].payload["Event"], "system.webhooktest");
    assert_no_null_values(&captured[0].payload, "payload");

    // 5. Create + verify write-only custom headers + numeric LibraryId roundtrip + delete.
    let lib_id = emby_db::repo::libraries::insert(
        &pool,
        &format!("wh-lib-{}", Uuid::new_v4().simple()),
        "movies",
        &json!(["/tmp/wh-lib"]),
        &json!({}),
    )
    .await
    .unwrap();
    let lib = emby_db::repo::libraries::get_by_id(&pool, lib_id)
        .await
        .unwrap()
        .unwrap();

    let save_resp = app
        .post("/Notifications/Services/Configured")
        .header("X-Emby-Authorization", emby_auth_header(&admin_token))
        .json(&json!({
            "NotifierKey": "webhooks",
            "FriendlyName": "MoviePilot",
            "Enabled": true,
            "GroupItems": false,
            "LibraryIds": [lib.public_id.to_string()],
            "EventIds": ["library.new", "playback.start"],
            "Options": {
                "Url": hook_url,
                "EnableMultipartFormData": "false"
            },
            "CustomHeaders": {
                "X-Webhook-Secret": "persisted-secret"
            }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(save_resp.status(), 200);
    let saved: Value = save_resp.json().await.unwrap();
    let saved_id = saved["Id"].as_str().unwrap().to_string();
    assert_eq!(saved["LibraryIds"], json!([lib.public_id.to_string()]));
    assert_eq!(saved["HasCustomHeaders"], true);
    assert_eq!(saved["CustomHeaderNames"], json!(["X-Webhook-Secret"]));
    assert!(
        saved.get("CustomHeaders").is_none(),
        "GET/POST responses must never echo raw custom header values"
    );
    assert!(
        saved["Options"].get("Headers").is_none(),
        "Options must remain a strict string map"
    );

    // 6. /Linlang/Webhooks/Test against saved Id reuses persisted secret header and sends raw JSON.
    let admin_test_resp = app
        .post("/Linlang/Webhooks/Test")
        .header("X-Emby-Authorization", emby_auth_header(&admin_token))
        .json(&json!({
            "Id": saved_id,
            "NotifierKey": "webhooks",
            "FriendlyName": "MoviePilot",
            "Enabled": true,
            "Options": {
                "Url": hook_url,
                "EnableMultipartFormData": "false"
            }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(admin_test_resp.status(), 200);
    let admin_test_json: Value = admin_test_resp.json().await.unwrap();
    assert_eq!(admin_test_json["Ok"], true);
    assert_eq!(admin_test_json["StatusCode"], 200);

    let captured = wait_for_events(&receiver, 2).await;
    assert_eq!(captured.len(), 2);
    assert!(!captured[1].was_multipart);
    assert!(captured[1].content_type.starts_with("application/json"));
    assert_eq!(
        captured[1].custom_secret.as_deref(),
        Some("persisted-secret")
    );

    // 7. Deliveries log redacts query tokens.
    let del_resp = app
        .get_auth("/Linlang/Webhooks/Deliveries", &admin_token)
        .send()
        .await
        .unwrap();
    assert_eq!(del_resp.status(), 200);
    let deliveries: Vec<Value> = del_resp.json().await.unwrap();
    assert!(deliveries.len() >= 2);
    let host_str = deliveries[0]["TargetHost"].as_str().unwrap();
    assert!(
        !host_str.contains("supersecret"),
        "delivery log must redact URL path & query secrets: {host_str}"
    );

    // 8. /Webhooks/Test requires auth and returns 204 when authenticated.
    assert_eq!(
        app.post("/Webhooks/Test").send().await.unwrap().status(),
        401
    );
    assert_eq!(
        app.post("/Webhooks/Test")
            .header("X-Emby-Authorization", emby_auth_header(&admin_token))
            .json(&json!({"Event": "system.webhooktest"}))
            .send()
            .await
            .unwrap()
            .status(),
        204
    );

    // Cleanup
    let del_cfg = app
        .delete(&format!("/Notifications/Services/Configured?Id={saved_id}"))
        .header("X-Emby-Authorization", emby_auth_header(&admin_token))
        .send()
        .await
        .unwrap();
    assert_eq!(del_cfg.status(), 204);
    let _ = emby_db::repo::libraries::delete(&pool, lib_id).await;
    receiver_handle.abort();
}

#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_webhooks_playback_ordering_strm_sanitization_and_events() {
    let _guard = WEBHOOK_TEST_LOCK.lock().await;
    let app = TestApp::spawn_with_webhooks().await;
    let pool = db_pool().await;
    let (admin_id, admin_token) = create_admin_and_login(&app, &pool).await;
    let (hook_url, receiver, receiver_handle) = spawn_mock_receiver().await;

    // Seed TV library -> Series -> Season -> STRM Episode with TMDB ID & remote signed target.
    let lib_id = emby_db::repo::libraries::insert(
        &pool,
        &format!("wh-tv-{}", Uuid::new_v4().simple()),
        "tvshows",
        &json!(["/media/tv"]),
        &json!({}),
    )
    .await
    .unwrap();
    let series_id = items::insert(
        &pool,
        &MediaItemInsert {
            name: "Breaking Bad".into(),
            item_type: "Series".into(),
            library_id: lib_id,
            is_folder: true,
            is_synthetic: true,
            provider_ids: json!({ "Tmdb": "1396" }),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let season_id = items::insert(
        &pool,
        &MediaItemInsert {
            name: "Season 1".into(),
            item_type: "Season".into(),
            library_id: lib_id,
            parent_id: Some(series_id),
            series_id: Some(series_id),
            index_number: Some(1),
            is_folder: true,
            is_synthetic: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let ep_id = items::insert(
        &pool,
        &MediaItemInsert {
            name: "Pilot".into(),
            item_type: "Episode".into(),
            library_id: lib_id,
            parent_id: Some(season_id),
            series_id: Some(series_id),
            season_id: Some(season_id),
            parent_index_number: Some(1),
            index_number: Some(1),
            run_time_ticks: Some(30_000_000_000),
            path: Some("/media/tv/Breaking Bad/S01E01.strm".into()),
            strm_target: Some("https://cloud.example.com/115/file?sign=LEAKED_TOKEN".into()),
            provider_ids: json!({ "Tmdb": "62085" }),
            extra_data: json!({ "SeriesName": "Breaking Bad" }),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let ep_row = items::get_by_id(&pool, ep_id).await.unwrap().unwrap();
    let series_row = items::get_by_id(&pool, series_id).await.unwrap().unwrap();

    // Register MoviePilot-style webhook subscribing to playback, userdata, user, and admin events.
    let save_resp = app
        .post("/Notifications/Services/Configured")
        .header("X-Emby-Authorization", emby_auth_header(&admin_token))
        .json(&json!({
            "NotifierKey": "webhooks",
            "FriendlyName": "MP + HA",
            "Enabled": true,
            "GroupItems": false,
            "EventIds": [
                "playback.start",
                "playback.pause",
                "playback.unpause",
                "playback.stop",
                "item.markplayed",
                "item.markunplayed",
                "item.rate",
                "user.authenticationfailed",
                "notifications.admin"
            ],
            "Options": {
                "Url": hook_url,
                "EnableMultipartFormData": "true"
            }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(save_resp.status(), 200);
    let saved_id = save_resp.json::<Value>().await.unwrap()["Id"]
        .as_str()
        .unwrap()
        .to_string();

    // 1. Playback sequence: start -> progress(false) -> pause(true) -> duplicate pause(true) -> unpause(EventName) -> stop(95%)
    let auth_hdr = emby_auth_header(&admin_token);
    let ep_pub = ep_row.public_id.to_string();

    assert_eq!(
        app.post("/Sessions/Playing")
            .header("X-Emby-Authorization", &auth_hdr)
            .json(&json!({
                "ItemId": ep_pub,
                "PositionTicks": 0,
                "PlaySessionId": "ps-1",
                "IsPaused": false
            }))
            .send()
            .await
            .unwrap()
            .status(),
        204
    );
    // Normal time update (not paused) -> must NOT fire pause/unpause
    assert_eq!(
        app.post("/Sessions/Playing/Progress")
            .header("X-Emby-Authorization", &auth_hdr)
            .json(&json!({
                "ItemId": ep_pub,
                "PositionTicks": 1_000_000_000_i64,
                "PlaySessionId": "ps-1",
                "IsPaused": false
            }))
            .send()
            .await
            .unwrap()
            .status(),
        204
    );
    // Pause -> fires playback.pause
    assert_eq!(
        app.post("/Sessions/Playing/Progress")
            .header("X-Emby-Authorization", &auth_hdr)
            .json(&json!({
                "ItemId": ep_pub,
                "PositionTicks": 2_000_000_000_i64,
                "PlaySessionId": "ps-1",
                "IsPaused": true
            }))
            .send()
            .await
            .unwrap()
            .status(),
        204
    );
    // Duplicate paused heartbeat -> must NOT fire a second pause
    assert_eq!(
        app.post("/Sessions/Playing/Progress")
            .header("X-Emby-Authorization", &auth_hdr)
            .json(&json!({
                "ItemId": ep_pub,
                "PositionTicks": 2_000_000_000_i64,
                "PlaySessionId": "ps-1",
                "IsPaused": true
            }))
            .send()
            .await
            .unwrap()
            .status(),
        204
    );
    // Resume via EventName="Unpause" (without IsPaused) -> fires playback.unpause
    assert_eq!(
        app.post("/Sessions/Playing/Progress")
            .header("X-Emby-Authorization", &auth_hdr)
            .json(&json!({
                "ItemId": ep_pub,
                "PositionTicks": 3_000_000_000_i64,
                "PlaySessionId": "ps-1",
                "EventName": "Unpause"
            }))
            .send()
            .await
            .unwrap()
            .status(),
        204
    );
    // Stop at 95% -> PlayedToCompletion must be true
    assert_eq!(
        app.post("/Sessions/Playing/Stopped")
            .header("X-Emby-Authorization", &auth_hdr)
            .json(&json!({
                "ItemId": ep_pub,
                "PositionTicks": 28_500_000_000_i64,
                "PlaySessionId": "ps-1"
            }))
            .send()
            .await
            .unwrap()
            .status(),
        204
    );

    let playback_events = wait_for_events(&receiver, 4).await;
    assert_eq!(playback_events.len(), 4);
    let names: Vec<&str> = playback_events
        .iter()
        .map(|e| e.payload["Event"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        vec![
            "playback.start",
            "playback.pause",
            "playback.unpause",
            "playback.stop"
        ]
    );

    // Verify MoviePilot fields, zero nulls, and STRM direct URL sanitization.
    let stop_payload = &playback_events[3].payload;
    assert_no_null_values(stop_payload, "stop");
    assert_eq!(stop_payload["Item"]["Id"], ep_row.public_id.to_string());
    assert_eq!(
        stop_payload["Item"]["SeriesId"],
        series_row.public_id.to_string()
    );
    assert_eq!(stop_payload["Item"]["SeriesName"], "Breaking Bad");
    assert_eq!(stop_payload["Item"]["ParentIndexNumber"], 1);
    assert_eq!(stop_payload["Item"]["IndexNumber"], 1);
    assert_eq!(stop_payload["Item"]["ProviderIds"]["Tmdb"], "62085");
    assert_eq!(
        stop_payload["Item"]["Path"],
        "/media/tv/Breaking Bad/S01E01.strm"
    );
    assert_eq!(stop_payload["PlaybackInfo"]["PlayedToCompletion"], true);
    let serialized = serde_json::to_string(stop_payload).unwrap();
    assert!(
        !serialized.contains("LEAKED_TOKEN") && !serialized.contains("cloud.example.com"),
        "STRM remote target URL must never leak into webhook payload: {serialized}"
    );

    // 2. Favorite (item.rate), markplayed, markunplayed, auth failed, and admin notification (with 500 retry!).
    let admin_id_str = admin_id.simple().to_string();
    assert_eq!(
        app.post(&format!("/Users/{admin_id_str}/FavoriteItems/{ep_pub}"))
            .header("X-Emby-Authorization", &auth_hdr)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(
        app.post(&format!("/Users/{admin_id_str}/PlayedItems/{ep_pub}"))
            .header("X-Emby-Authorization", &auth_hdr)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(
        app.delete(&format!("/Users/{admin_id_str}/PlayedItems/{ep_pub}"))
            .header("X-Emby-Authorization", &auth_hdr)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    // Auth failed (unknown user)
    let bad_login = app
        .post("/Users/AuthenticateByName")
        .header("X-Emby-Authorization", emby_auth_header(""))
        .json(&json!({ "Username": "nonexistent_wh_user", "Pw": "wrong" }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_login.status(), 401);

    // Force one transient 500 before admin notification (with OpenAPI boolean DisplayDateTime) to verify retry succeeds!
    receiver.fail_next_500.store(1, Ordering::SeqCst);
    let admin_notif = app
        .post("/Notifications/Admin?Name=BackupReady&Description=AllGood&Level=Warning")
        .header("X-Emby-Authorization", &auth_hdr)
        .json(&json!({ "DisplayDateTime": true }))
        .send()
        .await
        .unwrap();
    assert_eq!(admin_notif.status(), 200);

    let all_events = wait_for_events(&receiver, 9).await;
    let all_names: Vec<&str> = all_events
        .iter()
        .map(|e| e.payload["Event"].as_str().unwrap())
        .collect();
    assert!(all_names.contains(&"item.rate"));
    assert!(all_names.contains(&"item.markplayed"));
    assert!(all_names.contains(&"item.markunplayed"));
    assert!(all_names.contains(&"user.authenticationfailed"));
    assert!(all_names.contains(&"notifications.admin"));
    let admin_ev = all_events
        .iter()
        .find(|e| e.payload["Event"] == "notifications.admin")
        .unwrap();
    assert_eq!(admin_ev.payload["Title"], "BackupReady");
    assert_eq!(admin_ev.payload["Severity"], "Warning");

    // Cleanup
    let _ = app
        .delete(&format!("/Notifications/Services/Configured?Id={saved_id}"))
        .header("X-Emby-Authorization", &auth_hdr)
        .send()
        .await;
    let _ = emby_db::repo::libraries::delete(&pool, lib_id).await;
    receiver_handle.abort();
}

#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_webhooks_multiversion_playback_and_omitted_itemid_pause_stop() {
    let app = TestApp::spawn_with_webhooks().await;
    let pool = db_pool().await;
    let (_admin_id, admin_token) = create_admin_and_login(&app, &pool).await;
    let (hook_url, receiver, receiver_handle) = spawn_mock_receiver().await;

    let lib_id = emby_db::repo::libraries::insert(
        &pool,
        &format!("wh-mv-{}", Uuid::new_v4().simple()),
        "movies",
        &json!(["/media/movies"]),
        &json!({}),
    )
    .await
    .unwrap();
    let lib = emby_db::repo::libraries::get_by_id(&pool, lib_id)
        .await
        .unwrap()
        .unwrap();

    // Two sibling physical versions sharing one presentation/entity via source_group.
    let v1080_id = items::insert(
        &pool,
        &MediaItemInsert {
            name: "Dune".into(),
            item_type: "Movie".into(),
            library_id: lib_id,
            source_group: Some("dune-2021".into()),
            run_time_ticks: Some(90_000_000_000),
            path: Some("/media/movies/Dune/Dune.1080p.mkv".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let v4k_id = items::insert(
        &pool,
        &MediaItemInsert {
            name: "Dune".into(),
            item_type: "Movie".into(),
            library_id: lib_id,
            source_group: Some("dune-2021".into()),
            run_time_ticks: Some(100_000_000_000),
            path: Some("/media/movies/Dune/Dune.2160p.mkv".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let v1080 = items::get_by_id(&pool, v1080_id).await.unwrap().unwrap();
    let v4k = items::get_by_id(&pool, v4k_id).await.unwrap().unwrap();

    let auth_hdr = emby_auth_header(&admin_token);
    let save_resp = app
        .post("/Notifications/Services/Configured")
        .header("X-Emby-Authorization", &auth_hdr)
        .json(&json!({
            "NotifierKey": "webhooks",
            "FriendlyName": "MV Scoped",
            "Enabled": true,
            "LibraryIds": [lib.public_id.to_string()],
            "EventIds": ["playback.start", "playback.pause", "playback.stop"],
            "Options": {
                "Url": hook_url,
                "EnableMultipartFormData": "true"
            }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(save_resp.status(), 200);
    let saved_id = save_resp.json::<Value>().await.unwrap()["Id"]
        .as_str()
        .unwrap()
        .to_string();

    // Start via 1080p canonical item ID, explicitly selecting the 4K MediaSourceId.
    let ms_4k = format!("mediasource_{}", v4k.public_id);
    assert_eq!(
        app.post("/Sessions/Playing")
            .header("X-Emby-Authorization", &auth_hdr)
            .json(&json!({
                "ItemId": v1080.public_id.to_string(),
                "MediaSourceId": ms_4k,
                "PositionTicks": 0,
                "PlaySessionId": "ps-mv-1",
                "IsPaused": false
            }))
            .send()
            .await
            .unwrap()
            .status(),
        204
    );

    // Pause WITHOUT ItemId -> must resolve cached 4K version and still emit playback.pause.
    assert_eq!(
        app.post("/Sessions/Playing/Progress")
            .header("X-Emby-Authorization", &auth_hdr)
            .json(&json!({
                "PositionTicks": 5_000_000_000_i64,
                "PlaySessionId": "ps-mv-1",
                "IsPaused": true
            }))
            .send()
            .await
            .unwrap()
            .status(),
        204
    );

    // Stop WITHOUT ItemId at 95% of 4K runtime (95e9 / 100e9) -> must report 4K path & PlayedToCompletion=true.
    assert_eq!(
        app.post("/Sessions/Playing/Stopped")
            .header("X-Emby-Authorization", &auth_hdr)
            .json(&json!({
                "PositionTicks": 95_000_000_000_i64,
                "PlaySessionId": "ps-mv-1"
            }))
            .send()
            .await
            .unwrap()
            .status(),
        204
    );

    let events = wait_for_events(&receiver, 3).await;
    assert_eq!(events.len(), 3);
    assert_eq!(events[0].payload["Event"], "playback.start");
    assert_eq!(
        events[0].payload["Item"]["Path"],
        "/media/movies/Dune/Dune.2160p.mkv"
    );
    assert_eq!(events[1].payload["Event"], "playback.pause");
    assert_eq!(
        events[1].payload["Item"]["Path"],
        "/media/movies/Dune/Dune.2160p.mkv"
    );
    assert_eq!(events[2].payload["Event"], "playback.stop");
    assert_eq!(
        events[2].payload["Item"]["Path"],
        "/media/movies/Dune/Dune.2160p.mkv"
    );
    assert_eq!(
        events[2].payload["PlaybackInfo"]["PlayedToCompletion"],
        true
    );

    // Cleanup
    let _ = app
        .delete(&format!("/Notifications/Services/Configured?Id={saved_id}"))
        .header("X-Emby-Authorization", &auth_hdr)
        .send()
        .await;
    let _ = emby_db::repo::libraries::delete(&pool, lib_id).await;
    receiver_handle.abort();
}

#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_webhooks_library_validation_header_clearing_scoped_auth_and_4xx_no_retry() {
    let _guard = WEBHOOK_TEST_LOCK.lock().await;
    let app = TestApp::spawn_with_webhooks().await;
    let pool = db_pool().await;
    let (admin_id, admin_token) = create_admin_and_login(&app, &pool).await;
    let auth_hdr = emby_auth_header(&admin_token);
    let (hook_url, receiver, receiver_handle) = spawn_mock_receiver().await;

    // Seed one library and one movie to verify LibraryIds only accepts real libraries.
    let lib_id = emby_db::repo::libraries::insert(
        &pool,
        &format!("wh-val-{}", Uuid::new_v4().simple()),
        "movies",
        &json!(["/media/val"]),
        &json!({}),
    )
    .await
    .unwrap();
    let movie_id = items::insert(
        &pool,
        &MediaItemInsert {
            name: "NotALibrary".into(),
            item_type: "Movie".into(),
            library_id: lib_id,
            path: Some("/media/val/movie.mkv".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let movie = items::get_by_id(&pool, movie_id).await.unwrap().unwrap();

    // 1. Passing a Movie public_id or a random nonexistent UUID in LibraryIds MUST return 400.
    let bad_movie_lib = app
        .post("/Notifications/Services/Configured")
        .header("X-Emby-Authorization", &auth_hdr)
        .json(&json!({
            "NotifierKey": "webhooks",
            "FriendlyName": "BadLibMovie",
            "Enabled": true,
            "LibraryIds": [movie.public_id.to_string()],
            "EventIds": ["library.new"],
            "Options": { "Url": hook_url }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        bad_movie_lib.status(),
        StatusCode::BAD_REQUEST,
        "Movie public_id must be rejected in LibraryIds"
    );

    let bad_uuid_lib = app
        .post("/Notifications/Services/Configured")
        .header("X-Emby-Authorization", &auth_hdr)
        .json(&json!({
            "NotifierKey": "webhooks",
            "FriendlyName": "BadLibUuid",
            "Enabled": true,
            "LibraryIds": [Uuid::new_v4().to_string()],
            "EventIds": ["library.new"],
            "Options": { "Url": hook_url }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        bad_uuid_lib.status(),
        StatusCode::BAD_REQUEST,
        "nonexistent UUID must be rejected in LibraryIds"
    );

    // 2. Save custom header -> update with ClearCustomHeaders=true -> test no longer sends old header.
    let created: Value = app
        .post("/Notifications/Services/Configured")
        .header("X-Emby-Authorization", &auth_hdr)
        .json(&json!({
            "NotifierKey": "webhooks",
            "FriendlyName": "HeaderClearTest",
            "Enabled": true,
            "UserIds": [admin_id.simple().to_string()],
            "EventIds": ["user.authenticationfailed"],
            "Options": { "Url": hook_url, "EnableMultipartFormData": "false" },
            "CustomHeaders": { "X-Webhook-Secret": "to-be-cleared" }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let scoped_id = created["Id"].as_str().unwrap().to_string();
    assert_eq!(created["HasCustomHeaders"], true);

    let cleared: Value = app
        .post("/Notifications/Services/Configured")
        .header("X-Emby-Authorization", &auth_hdr)
        .json(&json!({
            "Id": scoped_id,
            "NotifierKey": "webhooks",
            "FriendlyName": "HeaderClearTest",
            "Enabled": true,
            "UserIds": [admin_id.simple().to_string()],
            "EventIds": ["user.authenticationfailed"],
            "Options": { "Url": hook_url, "EnableMultipartFormData": "false" },
            "ClearCustomHeaders": true
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(cleared.get("HasCustomHeaders").is_none());

    let test_res: Value = app
        .post("/Linlang/Webhooks/Test")
        .header("X-Emby-Authorization", &auth_hdr)
        .json(&json!({
            "Id": scoped_id,
            "NotifierKey": "webhooks",
            "FriendlyName": "HeaderClearTest",
            "Enabled": true,
            "Options": { "Url": hook_url, "EnableMultipartFormData": "false" }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(test_res["Ok"], true);
    let captured = wait_for_events(&receiver, 1).await;
    assert_eq!(
        captured[0].custom_secret, None,
        "cleared custom header must no longer be sent"
    );

    // 3. Unknown-user auth failure MUST NOT fire a webhook scoped to UserIds=[admin_id],
    //    while an unscoped webhook receives it once and rate-limits the immediate duplicate.
    let (global_url, global_receiver, global_handle) = spawn_mock_receiver().await;
    let global_cfg: Value = app
        .post("/Notifications/Services/Configured")
        .header("X-Emby-Authorization", &auth_hdr)
        .json(&json!({
            "NotifierKey": "webhooks",
            "FriendlyName": "GlobalAuthFailed",
            "Enabled": true,
            "EventIds": ["user.authenticationfailed"],
            "Options": { "Url": global_url, "EnableMultipartFormData": "false" }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let global_id = global_cfg["Id"].as_str().unwrap().to_string();

    let unknown_user = format!("ghost_{}", Uuid::new_v4().simple());
    for _ in 0..2 {
        let resp = app
            .post("/Users/AuthenticateByName")
            .header("X-Emby-Authorization", emby_auth_header(""))
            .json(&json!({ "Username": unknown_user, "Pw": "bad" }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }
    let global_events = wait_for_events(&global_receiver, 1).await;
    tokio::time::sleep(Duration::from_millis(250)).await;
    let global_after = global_receiver.received.lock().unwrap().clone();
    assert_eq!(
        global_after.len(),
        1,
        "repeated auth failures for same unknown user must be rate-limited to 1 webhook; got {}",
        global_after.len()
    );
    assert_eq!(
        global_events[0].payload["Event"],
        "user.authenticationfailed"
    );
    let scoped_after = receiver.received.lock().unwrap().clone();
    assert_eq!(
        scoped_after.len(),
        1,
        "user-scoped webhook MUST NOT receive unknown-user auth failure; got {:?}",
        scoped_after
            .iter()
            .map(|e| &e.payload["Event"])
            .collect::<Vec<_>>()
    );

    // 4. Non-retryable 400 response must attempt exactly once and appear in /Deliveries, then DELETE clears it.
    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_c = Arc::clone(&attempts);
    let err_router = Router::new().route(
        "/bad400",
        post(move || {
            let attempts = Arc::clone(&attempts_c);
            async move {
                attempts.fetch_add(1, Ordering::SeqCst);
                StatusCode::BAD_REQUEST
            }
        }),
    );
    let err_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let err_url = format!("http://{}/bad400", err_listener.local_addr().unwrap());
    let err_handle = tokio::spawn(async move {
        let _ = axum::serve(err_listener, err_router).await;
    });

    let err_cfg: Value = app
        .post("/Notifications/Services/Configured")
        .header("X-Emby-Authorization", &auth_hdr)
        .json(&json!({
            "NotifierKey": "webhooks",
            "FriendlyName": "Always400",
            "Enabled": true,
            "EventIds": ["notifications.admin"],
            "Options": { "Url": err_url, "EnableMultipartFormData": "false" }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let err_id = err_cfg["Id"].as_str().unwrap().to_string();

    assert_eq!(
        app.post("/Notifications/Admin?Name=Check400&Description=NoRetry")
            .header("X-Emby-Authorization", &auth_hdr)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    // Wait briefly to confirm no retry occurs after the initial 400 (retry delay would be 500ms).
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(
        attempts.load(Ordering::SeqCst),
        1,
        "400 Bad Request webhook response must not be retried"
    );

    let deliveries: Vec<Value> = app
        .get_auth("/Linlang/Webhooks/Deliveries", &admin_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        deliveries.iter().any(|d| d["EndpointName"] == "Always400"
            && d["Success"] == false
            && d["StatusCode"] == 400),
        "failed 400 delivery must be recorded in /Linlang/Webhooks/Deliveries"
    );

    assert_eq!(
        app.delete("/Linlang/Webhooks/Deliveries")
            .header("X-Emby-Authorization", &auth_hdr)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NO_CONTENT
    );
    let cleared_deliveries: Vec<Value> = app
        .get_auth("/Linlang/Webhooks/Deliveries", &admin_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(cleared_deliveries.is_empty());

    // Cleanup
    for id in [scoped_id, global_id, err_id] {
        let _ = app
            .delete(&format!("/Notifications/Services/Configured?Id={id}"))
            .header("X-Emby-Authorization", &auth_hdr)
            .send()
            .await;
    }
    let _ = emby_db::repo::libraries::delete(&pool, lib_id).await;
    receiver_handle.abort();
    global_handle.abort();
    err_handle.abort();
}
