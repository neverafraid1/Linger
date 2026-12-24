//! Sessions、PlaystateService、Auth/Keys 端点集成测试

use crate::common::{TestApp, emby_auth_header, test_pool};
use emby_db::repo::items::{self, MediaItemInsert};
use serde_json::{Value, json};
use uuid::Uuid;

// ── Sessions ─────────────────────────────────────────────────────────────────

/// GET /Sessions — 需要认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_get_sessions_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app.get("/Sessions").send().await.unwrap();
    assert_eq!(resp.status(), 401);
}

/// GET /Sessions/PlayQueue — 需要认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_get_play_queue_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app.get("/Sessions/PlayQueue").send().await.unwrap();
    assert_eq!(resp.status(), 401);
}

/// POST /Sessions/Capabilities — 需要认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_update_capabilities_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app
        .post("/Sessions/Capabilities")
        .json(&serde_json::json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

/// POST /Sessions/Capabilities/Full — 需要认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_update_full_capabilities_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app
        .post("/Sessions/Capabilities/Full")
        .json(&serde_json::json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

/// POST /Sessions/Playing — 需要认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_report_playback_started_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app
        .post("/Sessions/Playing")
        .json(&serde_json::json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

/// POST /Sessions/Playing/Progress — 需要认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_report_playback_progress_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app
        .post("/Sessions/Playing/Progress")
        .json(&serde_json::json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

/// POST /Sessions/Playing/Ping — 需要认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_ping_playback_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app
        .post("/Sessions/Playing/Ping")
        .json(&serde_json::json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

/// POST /Sessions/Playing/Stopped — 需要认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_report_playback_stopped_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app
        .post("/Sessions/Playing/Stopped")
        .json(&serde_json::json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

/// Hills sends a decimal Emby ItemId in a JSON-shaped body without declaring
/// application/json, and may rely on Stopped as the only durable resume write.
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn hills_numeric_playback_stop_persists_resume_position() {
    let app = TestApp::spawn().await;
    let pool = test_pool().await;

    let user_id = Uuid::new_v4();
    let token = Uuid::new_v4().simple().to_string();
    sqlx::query(
        r#"INSERT INTO users (id, name, password_hash, policy)
           VALUES ($1, $2, 'unused', '{"IsAdministrator":true}'::jsonb)"#,
    )
    .bind(user_id)
    .bind(format!("Hills resume {user_id}"))
    .execute(&pool)
    .await
    .expect("Cannot create test user");
    let library_id: i64 =
        sqlx::query_scalar("INSERT INTO libraries (name, type) VALUES ($1, 'movies') RETURNING id")
            .bind(format!("Hills resume {user_id}"))
            .fetch_one(&pool)
            .await
            .expect("Cannot create test library");
    sqlx::query("INSERT INTO api_keys (key, name, user_id) VALUES ($1, 'Hills test', $2)")
        .bind(&token)
        .bind(user_id)
        .execute(&pool)
        .await
        .expect("Cannot create test API key");

    let item_id = items::insert(
        &pool,
        &MediaItemInsert {
            name: "Hills resume movie".into(),
            item_type: "Movie".into(),
            library_id,
            path: Some(format!("/media/{library_id}.mkv")),
            run_time_ticks: Some(36_000_000_000),
            provider_ids: json!({}),
            image_tags: json!({}),
            backdrop_image_tags: json!([]),
            people: json!([]),
            genres: json!([]),
            studios: json!([]),
            tags: json!([]),
            chapters: json!([]),
            external_urls: json!([]),
            remote_trailers: json!([]),
            locked_fields: json!([]),
            extra_data: json!({}),
            media_sources: json!([]),
            media_streams: json!([]),
            ..Default::default()
        },
    )
    .await
    .expect("Cannot create test movie");
    let public_id = item_id;
    let auth = emby_auth_header(&token);

    let start = app
        .client
        .post(format!(
            "{}/emby/Sessions/Playing?UserId={user_id}",
            app.base_url
        ))
        .header("X-Emby-Authorization", &auth)
        // Deliberately omit Content-Type to match Hills.
        .body(json!({ "ItemId": public_id, "PositionTicks": 0 }).to_string())
        .send()
        .await
        .expect("Playback start request failed");
    assert_eq!(start.status(), 204);

    let started_state = emby_db::repo::playstate::get(&pool, user_id, item_id)
        .await
        .expect("Cannot query playback start state")
        .expect("Playback start did not create user state");
    assert_eq!(started_state.play_count, 1);
    assert_eq!(started_state.playback_position_ticks, 0);
    assert!(!started_state.played);
    let started_at = started_state
        .last_played_date
        .expect("Playback start did not set LastPlayedDate");

    let session_id: String = sqlx::query_scalar(
        "SELECT id FROM sessions WHERE user_id = $1 ORDER BY last_activity_date DESC LIMIT 1",
    )
    .bind(user_id)
    .fetch_one(&pool)
    .await
    .expect("Cannot find active Hills test session");
    let progress_reported_at = sqlx::query_scalar("SELECT NOW()")
        .fetch_one(&pool)
        .await
        .expect("Cannot read database clock");
    let progress_ticks = 800_000_000_i64;
    let affected = emby_db::repo::playstate::record_playback_progress_batch(
        &pool,
        &[(
            session_id.clone(),
            user_id,
            item_id,
            progress_ticks,
            Some(36_000_000_000),
            None,
            progress_reported_at,
        )],
    )
    .await
    .expect("Cannot persist active playback batch");
    assert_eq!(affected, vec![user_id]);
    let progress_state = emby_db::repo::playstate::get(&pool, user_id, item_id)
        .await
        .expect("Cannot query batched resume state")
        .expect("Active progress did not create resume state");
    assert_eq!(progress_state.playback_position_ticks, progress_ticks);
    assert_eq!(progress_state.play_count, 1);
    assert_eq!(progress_state.last_played_date, Some(started_at));

    let position_ticks = 860_000_000_i64;
    let stopped = app
        .client
        .post(format!(
            "{}/emby/Sessions/Playing/Stopped?UserId={user_id}",
            app.base_url
        ))
        .header("X-Emby-Authorization", &auth)
        .body(json!({ "ItemId": public_id, "PositionTicks": position_ticks }).to_string())
        .send()
        .await
        .expect("Playback stop request failed");
    assert_eq!(stopped.status(), 204);

    let state = emby_db::repo::playstate::get(&pool, user_id, item_id)
        .await
        .expect("Cannot query resume state")
        .expect("Playback stop did not create resume state");
    assert_eq!(state.playback_position_ticks, position_ticks);
    assert!(!state.played);

    // A progress heartbeat queued before Stopped must not overwrite the final
    // position after the session's now-playing item has been cleared.
    let delayed_reported_at = sqlx::query_scalar("SELECT NOW()")
        .fetch_one(&pool)
        .await
        .expect("Cannot read database clock");
    let affected = emby_db::repo::playstate::record_playback_progress_batch(
        &pool,
        &[(
            session_id,
            user_id,
            item_id,
            120_000_000,
            Some(36_000_000_000),
            None,
            delayed_reported_at,
        )],
    )
    .await
    .expect("Cannot apply delayed progress batch");
    assert!(affected.is_empty());
    let after_delayed = emby_db::repo::playstate::get(&pool, user_id, item_id)
        .await
        .expect("Cannot re-read resume state")
        .expect("Resume state disappeared");
    assert_eq!(after_delayed.playback_position_ticks, position_ticks);

    let resume = app
        .get_auth(
            &format!("/emby/Users/{user_id}/Items/Resume?Limit=10"),
            &token,
        )
        .send()
        .await
        .expect("Resume request failed");
    assert_eq!(resume.status(), 200);
    let resume: Value = resume.json().await.expect("Resume response is not JSON");
    let expected_public_id = public_id.to_string();
    assert_eq!(
        resume["Items"][0]["Id"].as_str(),
        Some(expected_public_id.as_str())
    );
    assert_eq!(
        resume["Items"][0]["UserData"]["PlaybackPositionTicks"].as_i64(),
        Some(position_ticks)
    );

    sqlx::query("DELETE FROM users WHERE id = $1")
        .bind(user_id)
        .execute(&pool)
        .await
        .expect("Cannot remove test user");
    sqlx::query("DELETE FROM libraries WHERE id = $1")
        .bind(library_id)
        .execute(&pool)
        .await
        .expect("Cannot remove test library");
}

/// POST /Sessions/{id}/Command — 需要认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_send_session_command_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app
        .post("/Sessions/test-session-id/Command")
        .json(&serde_json::json!({ "Name": "Play" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

/// POST /Sessions/{id}/Message — 需要认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_send_session_message_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app
        .post("/Sessions/test-session-id/Message")
        .json(&serde_json::json!({ "Text": "Hello" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

/// POST /Sessions/{id}/Viewing — 需要认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_instruct_viewing_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app
        .post("/Sessions/test-session-id/Viewing")
        .json(&serde_json::json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

// ── Auth/Keys ─────────────────────────────────────────────────────────────────

/// GET /Auth/Keys — 需要管理员认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_list_api_keys_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app.get("/Auth/Keys").send().await.unwrap();
    assert_eq!(resp.status(), 401);
}

/// POST /Auth/Keys — 需要管理员认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_create_api_key_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app.post("/Auth/Keys").send().await.unwrap();
    assert_eq!(resp.status(), 401);
}

/// GET /Auth/Providers — 需要认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_list_auth_providers_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app.get("/Auth/Providers").send().await.unwrap();
    assert_eq!(resp.status(), 401);
}

// ── PlaystateService ──────────────────────────────────────────────────────────

/// POST /Users/{user_id}/PlayedItems/{id} — 需要认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_mark_played_requires_auth() {
    let app = TestApp::spawn().await;
    let uid = uuid::Uuid::new_v4();
    let iid = uuid::Uuid::new_v4();
    let resp = app
        .post(&format!("/Users/{uid}/PlayedItems/{iid}"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

/// DELETE /Users/{user_id}/PlayedItems/{id} — 需要认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_mark_unplayed_requires_auth() {
    let app = TestApp::spawn().await;
    let uid = uuid::Uuid::new_v4();
    let iid = uuid::Uuid::new_v4();
    let resp = app
        .delete(&format!("/Users/{uid}/PlayedItems/{iid}"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

/// POST /Users/{user_id}/FavoriteItems/{id} — 需要认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_mark_favorite_requires_auth() {
    let app = TestApp::spawn().await;
    let uid = uuid::Uuid::new_v4();
    let iid = uuid::Uuid::new_v4();
    let resp = app
        .post(&format!("/Users/{uid}/FavoriteItems/{iid}"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

/// DELETE /Users/{user_id}/FavoriteItems/{id} — 需要认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_unmark_favorite_requires_auth() {
    let app = TestApp::spawn().await;
    let uid = uuid::Uuid::new_v4();
    let iid = uuid::Uuid::new_v4();
    let resp = app
        .delete(&format!("/Users/{uid}/FavoriteItems/{iid}"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

/// POST /Users/{user_id}/Items/{item_id}/UserData — 需要认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_update_user_data_requires_auth() {
    let app = TestApp::spawn().await;
    let uid = uuid::Uuid::new_v4();
    let iid = uuid::Uuid::new_v4();
    let resp = app
        .post(&format!("/Users/{uid}/Items/{iid}/UserData"))
        .json(&serde_json::json!({ "IsFavorite": true }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

/// Real playback lifecycle when clients omit `ItemId` on `/Sessions/Playing/Progress`
/// and `/Sessions/Playing/Stopped` (relying on active session + `PlaySessionId`),
/// plus negative-value clamping on `/Users/{uid}/Items/{iid}/UserData` and
/// cross-user / playlist / collection authorization boundaries.
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_omitted_itemid_stop_persists_playstate_and_userdata_clamps_negatives_and_isolation() {
    let app = TestApp::spawn().await;
    let pool = test_pool().await;
    let suffix = &uuid::Uuid::new_v4().simple().to_string()[..8];

    let lib_a = emby_db::repo::libraries::insert(
        &pool,
        &format!("SessLibA_{suffix}"),
        "movies",
        &serde_json::json!([format!("/tmp/sess_a_{suffix}")]),
        &serde_json::json!({}),
    )
    .await
    .unwrap();
    let lib_b = emby_db::repo::libraries::insert(
        &pool,
        &format!("SessLibB_{suffix}"),
        "movies",
        &serde_json::json!([format!("/tmp/sess_b_{suffix}")]),
        &serde_json::json!({}),
    )
    .await
    .unwrap();

    let runtime_ticks = 100_000_000_000_i64;
    let movie_a = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            library_id: lib_a,
            item_type: "Movie".into(),
            name: "Omitted Stop Film".into(),
            sort_name: Some("omitted stop film".into()),
            path: Some(format!("/tmp/sess_a_{suffix}/film1.mkv")),
            run_time_ticks: Some(runtime_ticks),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let movie_a2 = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            library_id: lib_a,
            item_type: "Movie".into(),
            name: "Completion Film".into(),
            sort_name: Some("completion film".into()),
            path: Some(format!("/tmp/sess_a_{suffix}/film2.mkv")),
            run_time_ticks: Some(runtime_ticks),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let movie_secret_b = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            library_id: lib_b,
            item_type: "Movie".into(),
            name: "Secret LibB Film".into(),
            sort_name: Some("secret libb film".into()),
            path: Some(format!("/tmp/sess_b_{suffix}/secret.mkv")),
            run_time_ticks: Some(runtime_ticks),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let movie_a_pub = movie_a;
    let movie_a2_pub = movie_a2;
    let movie_secret_b_pub = movie_secret_b;

    // User A sees ONLY lib_a; User B sees all libraries (both non-admin).
    let policy_a = serde_json::json!({
        "IsAdministrator": false,
        "IsDisabled": false,
        "EnableAllFolders": false,
        "EnabledFolders": [lib_a.to_string()],
    });
    let policy_b = serde_json::json!({
        "IsAdministrator": false,
        "IsDisabled": false,
        "EnableAllFolders": true,
        "EnabledFolders": [],
    });
    let user_a_name = format!("sess_ua_{suffix}");
    let user_b_name = format!("sess_ub_{suffix}");
    let user_a =
        emby_db::repo::users::insert(&pool, &user_a_name, "", &policy_a, &serde_json::json!({}))
            .await
            .unwrap();
    let _user_b =
        emby_db::repo::users::insert(&pool, &user_b_name, "", &policy_b, &serde_json::json!({}))
            .await
            .unwrap();

    let login_a: serde_json::Value = app
        .post("/Users/AuthenticateByName")
        .header(
            "X-Emby-Authorization",
            format!(r#"MediaBrowser Client="Test", Device="DevA", DeviceId="dev-a-{suffix}", Version="1.0""#),
        )
        .json(&serde_json::json!({ "Username": user_a_name, "Pw": "" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let token_a = login_a["AccessToken"].as_str().unwrap().to_string();
    let auth_a = format!(
        r#"MediaBrowser Client="Test", Device="DevA", DeviceId="dev-a-{suffix}", Version="1.0", Token="{token_a}""#
    );

    let login_b: serde_json::Value = app
        .post("/Users/AuthenticateByName")
        .header(
            "X-Emby-Authorization",
            format!(r#"MediaBrowser Client="Test", Device="DevB", DeviceId="dev-b-{suffix}", Version="1.0""#),
        )
        .json(&serde_json::json!({ "Username": user_b_name, "Pw": "" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let token_b = login_b["AccessToken"].as_str().unwrap().to_string();
    let auth_b = format!(
        r#"MediaBrowser Client="Test", Device="DevB", DeviceId="dev-b-{suffix}", Version="1.0", Token="{token_b}""#
    );

    // 1. Start movie_a with ItemId, then Stop WITHOUT ItemId at 40% -> resume position MUST persist!
    assert_eq!(
        app.post("/Sessions/Playing")
            .header("X-Emby-Authorization", &auth_a)
            .json(&serde_json::json!({
                "ItemId": movie_a_pub.to_string(),
                "PositionTicks": 0,
                "PlaySessionId": "ps-omit-1"
            }))
            .send()
            .await
            .unwrap()
            .status(),
        204
    );
    assert_eq!(
        app.post("/Sessions/Playing/Stopped")
            .header("X-Emby-Authorization", &auth_a)
            .json(&serde_json::json!({
                "PositionTicks": 40_000_000_000_i64,
                "PlaySessionId": "ps-omit-1"
            }))
            .send()
            .await
            .unwrap()
            .status(),
        204
    );
    let state_a1 = emby_db::repo::playstate::get(&pool, user_a, movie_a)
        .await
        .unwrap()
        .expect("movie_a playstate must exist");
    assert_eq!(
        state_a1.playback_position_ticks, 40_000_000_000,
        "Stopped without ItemId MUST still persist resume PositionTicks to user_item_data"
    );
    assert!(!state_a1.played);

    // 2. Start movie_a2 with ItemId, then Stop WITHOUT ItemId at 95% -> MUST mark played=true & ticks=0!
    assert_eq!(
        app.post("/Sessions/Playing")
            .header("X-Emby-Authorization", &auth_a)
            .json(&serde_json::json!({
                "ItemId": movie_a2_pub.to_string(),
                "PositionTicks": 0,
                "PlaySessionId": "ps-omit-2"
            }))
            .send()
            .await
            .unwrap()
            .status(),
        204
    );
    assert_eq!(
        app.post("/Sessions/Playing/Stopped")
            .header("X-Emby-Authorization", &auth_a)
            .json(&serde_json::json!({
                "PositionTicks": 95_000_000_000_i64,
                "PlaySessionId": "ps-omit-2"
            }))
            .send()
            .await
            .unwrap()
            .status(),
        204
    );
    let state_a2 = emby_db::repo::playstate::get(&pool, user_a, movie_a2)
        .await
        .unwrap()
        .expect("movie_a2 playstate must exist");
    assert!(
        state_a2.played,
        "Stopped without ItemId at 95% MUST mark played=true in user_item_data"
    );
    assert_eq!(state_a2.playback_position_ticks, 0);

    // 3. POST /Users/{uid}/Items/{id}/UserData must clamp negative PlaybackPositionTicks and PlayCount to 0.
    assert_eq!(
        app.post(&format!(
            "/Users/{}/Items/{movie_a_pub}/UserData",
            user_a.simple()
        ))
        .header("X-Emby-Authorization", &auth_a)
        .json(&serde_json::json!({
            "PlaybackPositionTicks": -9999,
            "Played": false,
            "PlayCount": -5
        }))
        .send()
        .await
        .unwrap()
        .status(),
        204
    );
    let clamped = emby_db::repo::playstate::get(&pool, user_a, movie_a)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        clamped.playback_position_ticks, 0,
        "negative PlaybackPositionTicks must be clamped to 0"
    );
    assert_eq!(
        clamped.play_count, 0,
        "negative PlayCount must be clamped to 0"
    );

    // 4. Cross-user playstate isolation: User B cannot mutate User A's playstate (403).
    assert_eq!(
        app.post(&format!(
            "/Users/{}/PlayedItems/{movie_a_pub}",
            user_a.simple()
        ))
        .header("X-Emby-Authorization", &auth_b)
        .send()
        .await
        .unwrap()
        .status(),
        403
    );
    assert_eq!(
        app.post(&format!(
            "/Users/{}/Items/{movie_a_pub}/UserData",
            user_a.simple()
        ))
        .header("X-Emby-Authorization", &auth_b)
        .json(&serde_json::json!({ "Played": true }))
        .send()
        .await
        .unwrap()
        .status(),
        403
    );

    // 5. Playlist ownership, reordering, and duplicate removal.
    let pl: serde_json::Value = app
        .post(&format!(
            "/Playlists?Name=UserAList&Ids={movie_a_pub},{movie_a2_pub},{movie_a_pub}"
        ))
        .header("X-Emby-Authorization", &auth_a)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let pl_id = pl["Id"].as_str().unwrap();
    assert_eq!(pl["ItemAddedCount"], 3);

    // User B cannot view, add, remove, or reorder User A's playlist (403).
    assert_eq!(
        app.get_auth(&format!("/Playlists/{pl_id}/Items"), &token_b)
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    assert_eq!(
        app.post(&format!("/Playlists/{pl_id}/Items?Ids={movie_a_pub}"))
            .header("X-Emby-Authorization", &auth_b)
            .send()
            .await
            .unwrap()
            .status(),
        403
    );

    // User A fetches playlist entries, moves entry 0 to index 2, verifies exact new order.
    let pl_items: serde_json::Value = app
        .get_auth(
            &format!("/Playlists/{pl_id}/Items?UserId={}", user_a.simple()),
            &token_a,
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let entries = pl_items["Items"].as_array().unwrap();
    assert_eq!(entries.len(), 3);
    let e0 = entries[0]["PlaylistItemId"].as_str().unwrap().to_string();
    let e1 = entries[1]["PlaylistItemId"].as_str().unwrap().to_string();
    let e2 = entries[2]["PlaylistItemId"].as_str().unwrap().to_string();

    assert_eq!(
        app.post(&format!("/Playlists/{pl_id}/Items/{e0}/Move/2"))
            .header("X-Emby-Authorization", &auth_a)
            .send()
            .await
            .unwrap()
            .status(),
        204
    );
    let reordered: serde_json::Value = app
        .get_auth(&format!("/Playlists/{pl_id}/Items"), &token_a)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let reordered_ids: Vec<&str> = reordered["Items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["PlaylistItemId"].as_str().unwrap())
        .collect();
    assert_eq!(reordered_ids, vec![e1.as_str(), e2.as_str(), e0.as_str()]);

    // Removing ONLY e0 keeps duplicate occurrence e2 intact!
    assert_eq!(
        app.delete(&format!("/Playlists/{pl_id}/Items?EntryIds={e0}"))
            .header("X-Emby-Authorization", &auth_a)
            .send()
            .await
            .unwrap()
            .status(),
        204
    );
    let after_del: serde_json::Value = app
        .get_auth(&format!("/Playlists/{pl_id}/Items"), &token_a)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let after_del_ids: Vec<&str> = after_del["Items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["PlaylistItemId"].as_str().unwrap())
        .collect();
    assert_eq!(after_del_ids, vec![e1.as_str(), e2.as_str()]);

    // 6. Collection ownership & library visibility boundary:
    // User A creates a collection -> User B cannot mutate it (403);
    // User A cannot create a collection with inaccessible LibB movie (404).
    let col: serde_json::Value = app
        .post(&format!("/Collections?Name=UserACol&Ids={movie_a_pub}"))
        .header("X-Emby-Authorization", &auth_a)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let col_id = col["Id"].as_str().unwrap();
    assert_eq!(
        app.post(&format!("/Collections/{col_id}/Items?Ids={movie_a2_pub}"))
            .header("X-Emby-Authorization", &auth_b)
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    assert_eq!(
        app.post(&format!(
            "/Collections?Name=BlockedCol&Ids={movie_secret_b_pub}"
        ))
        .header("X-Emby-Authorization", &auth_a)
        .send()
        .await
        .unwrap()
        .status(),
        404
    );
}

struct PlaybackFixture {
    app: TestApp,
    pool: sqlx::PgPool,
    user_id: Uuid,
    token: String,
    session_id: String,
    a: i64,
    b: i64,
}

impl PlaybackFixture {
    async fn new() -> Self {
        use crate::common::{insert_test_library, insert_test_series_and_episodes, unique_tmdb_id};

        let app = TestApp::spawn().await;
        let pool = test_pool().await;
        let name = format!("episode-playback-{}", Uuid::new_v4().simple());
        let library = insert_test_library(&pool, &name, "tvshows").await;
        let (_, episodes) = insert_test_series_and_episodes(
            &pool,
            library,
            &name,
            unique_tmdb_id(),
            24_000_000_000,
            &[(1, 1, "First"), (1, 2, "Second")],
        )
        .await;
        let (user_id, token, session_id) = app.create_and_login_user(&pool, &name, true).await;
        Self {
            app,
            pool,
            user_id,
            token,
            session_id,
            a: episodes[0],
            b: episodes[1],
        }
    }

    async fn report(&self, path: &str, body: Value) {
        let response = self
            .app
            .post_auth(path, &self.token)
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 204, "{path} {body}");
    }

    async fn session(&self) -> emby_db::models::SessionRow {
        emby_db::repo::sessions::get_by_id(&self.pool, &self.session_id)
            .await
            .unwrap()
            .unwrap()
    }

    async fn position_observation(
        &self,
        user: Uuid,
        item: i64,
    ) -> (i64, chrono::DateTime<chrono::Utc>) {
        sqlx::query_as(
            r#"SELECT u.playback_position_ticks, u.playback_position_updated_at
               FROM media_versions v
               JOIN media_entities e ON e.id = v.entity_id
               JOIN user_item_data u ON u.data_key = e.user_data_key
               WHERE v.id = $1 AND u.user_id = $2"#,
        )
        .bind(item)
        .bind(user)
        .fetch_one(&self.pool)
        .await
        .unwrap()
    }
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn delayed_completion_and_stop_cannot_change_the_next_episode() {
    let f = PlaybackFixture::new().await;
    for (item_id, ps) in [(f.a, "ps-A"), (f.b, "ps-B")] {
        f.report(
            "/Sessions/Playing",
            json!({"ItemId": item_id, "PlaySessionId": ps}),
        )
        .await;
    }
    f.report(
        "/Sessions/Playing/Progress",
        json!({"PlaySessionId": "ps-B", "PositionTicks": 500_000_000}),
    )
    .await;
    for path in ["/Sessions/Playing/Progress", "/Sessions/Playing/Stopped"] {
        f.report(
            path,
            json!({"PlaySessionId": "ps-A", "PlayedToCompletion": true, "IsPaused": true}),
        )
        .await;
        f.report(
            path,
            json!({"ItemId": f.b, "PlaySessionId": "ps-A", "PlayedToCompletion": true}),
        )
        .await;
    }
    f.report(
        "/Sessions/Playing/Progress",
        json!({"ItemId": f.a, "PlaySessionId": "ps-A", "PositionTicks": 800_000_000}),
    )
    .await;
    let session = f.session().await;
    assert_eq!(session.now_playing_item_id, Some(f.b));
    let player = &session.capabilities["LinlangSessionState"]["PlayerState"];
    assert_ne!(player["IsPaused"], true);
    let second = emby_db::repo::playstate::get(&f.pool, f.user_id, f.b)
        .await
        .unwrap()
        .unwrap();
    assert!(!second.played);

    f.report(
        "/Sessions/Playing/Progress",
        json!({"PlaySessionId": "ps-B", "PlayedToCompletion": true}),
    )
    .await;
    f.report("/Sessions/Playing/Stopped", json!({})).await;
    let second = emby_db::repo::playstate::get(&f.pool, f.user_id, f.b)
        .await
        .unwrap()
        .unwrap();
    assert!(second.played);
    assert_eq!(f.session().await.now_playing_item_id, None);
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn empty_stop_after_mark_unplayed_preserves_the_reset() {
    let f = PlaybackFixture::new().await;
    f.report("/Sessions/Playing", json!({"ItemId": f.a})).await;
    f.report(
        "/Sessions/Playing/Progress",
        json!({"PositionTicks": 9_600_000_000_i64}),
    )
    .await;
    let reset = f
        .app
        .delete_auth(
            &format!("/Users/{}/PlayedItems/{}", f.user_id, f.a),
            &f.token,
        )
        .send()
        .await
        .unwrap();
    assert_eq!(reset.status(), 200);
    f.report("/Sessions/Playing/Stopped", json!({})).await;
    let saved = emby_db::repo::playstate::get(&f.pool, f.user_id, f.a)
        .await
        .unwrap()
        .unwrap();
    assert!(!saved.played);
    assert_eq!(saved.playback_position_ticks, 0);
    assert!(saved.last_played_date.is_none());
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn late_progress_cannot_reopen_explicit_or_threshold_completion() {
    let f = PlaybackFixture::new().await;
    for (item, completion) in [
        (f.a, json!({"PlayedToCompletion": true})),
        (f.b, json!({"PositionTicks": 22_800_000_000_i64})),
    ] {
        f.report("/Sessions/Playing", json!({"ItemId": item})).await;
        f.report("/Sessions/Playing/Progress", completion).await;
        f.report(
            "/Sessions/Playing/Progress",
            json!({"PositionTicks": 9_600_000_000_i64}),
        )
        .await;
        f.report("/Sessions/Playing/Stopped", json!({})).await;
        let saved = emby_db::repo::playstate::get(&f.pool, f.user_id, item)
            .await
            .unwrap()
            .unwrap();
        assert!(saved.played);
        assert_eq!(saved.playback_position_ticks, 0);
    }
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn delegated_playback_keeps_its_user_on_omitted_progress_and_stop() {
    let f = PlaybackFixture::new().await;
    let name = format!("delegated-{}", Uuid::new_v4().simple());
    let (user, _, _) = f.app.create_and_login_user(&f.pool, &name, false).await;
    let start = format!("/Sessions/Playing?UserId={user}");
    // Start counts a play but does not itself persist the supplied resume point.
    f.report(&start, json!({"ItemId": f.a, "PositionTicks": 600_000_000}))
        .await;
    f.report("/Sessions/Playing/Stopped", json!({})).await;
    assert_eq!(f.position_observation(user, f.a).await.0, 600_000_000);
    assert!(
        emby_db::repo::playstate::get(&f.pool, f.user_id, f.a)
            .await
            .unwrap()
            .is_none()
    );

    for (item, progress_path) in [
        (f.a, format!("/Sessions/Playing/Progress?UserId={user}")),
        (f.b, "/Sessions/Playing/Progress".to_owned()),
    ] {
        f.report(&start, json!({"ItemId": item})).await;
        f.report(&progress_path, json!({"PositionTicks": 9_600_000_000_i64}))
            .await;
        let progress = f.position_observation(user, item).await;
        assert_eq!(progress.0, 9_600_000_000);
        f.report("/Sessions/Playing/Stopped", json!({})).await;
        assert_eq!(f.position_observation(user, item).await, progress);
        assert!(
            emby_db::repo::playstate::get(&f.pool, f.user_id, item)
                .await
                .unwrap()
                .is_none()
        );
    }
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn omitted_stop_position_survives_failed_resolution_and_late_progress() {
    let f = PlaybackFixture::new().await;
    f.report("/Sessions/Playing", json!({"ItemId": f.a})).await;
    // TestApp has no progress writer. Stop must persist the final seek itself.
    for pos in [1_200_000_000, 860_000_000] {
        f.report("/Sessions/Playing/Progress", json!({"PositionTicks": pos}))
            .await;
    }
    // Force a fallible item lookup on the administrator's explicit stop.
    // A subsequent query-only retry still needs the original runtime.
    let failed = f
        .app
        .post_auth(
            &format!("/Sessions/Playing/Stopped?UserId={}", Uuid::new_v4()),
            &f.token,
        )
        .json(&json!({"ItemId": f.a, "PlaySessionId": "ps-A"}))
        .send()
        .await
        .unwrap();
    assert_eq!(failed.status(), 404);
    assert_eq!(f.session().await.now_playing_item_id, Some(f.a));
    let stopped = f
        .app
        .post_auth("/Sessions/Playing/Stopped?PlaySessionId=ps-A", &f.token)
        .header("Content-Type", "application/json")
        .body("")
        .send()
        .await
        .unwrap();
    assert_eq!(stopped.status(), 204);
    assert_eq!(f.session().await.now_playing_item_id, None);
    let saved = emby_db::repo::playstate::get(&f.pool, f.user_id, f.a)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(saved.playback_position_ticks, 860_000_000);
    assert!(!saved.played);

    for body in [
        json!({"ItemId": f.a, "PlaySessionId": "ps-A", "IsPaused": true}),
        json!({"ItemId": f.a, "PositionTicks": 900_000_000}),
    ] {
        f.report("/Sessions/Playing/Progress", body).await;
        assert_eq!(f.session().await.now_playing_item_id, None);
    }
    let legacy = format!("/Users/{}/PlayingItems/{}/Progress", f.user_id, f.a);
    f.report(
        &legacy,
        json!({"PlaySessionId": "ps-A", "MediaSourceId": "v"}),
    )
    .await;
    assert_eq!(f.session().await.now_playing_item_id, None);
    f.report(
        "/Sessions/Playing/Progress",
        json!({"ItemId": f.a, "PlaySessionId": "new"}),
    )
    .await;
    assert_eq!(f.session().await.now_playing_item_id, Some(f.a));
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn partial_queue_and_malformed_stop_preserve_items_and_entry_ids() {
    let f = PlaybackFixture::new().await;
    f.report(
        "/Sessions/Playing",
        json!({
            "ItemId": f.a,
            "PlaySessionId": "queue",
            "NowPlayingQueue": [{"Id": f.a}, {"Id": f.b, "PlaylistItemId": 42}],
            "PlaylistIndex": 0,
            "PlaylistLength": 2
        }),
    )
    .await;
    for update in [json!({"PlaylistIndex": 1}), json!({"PlaylistLength": 5})] {
        f.report("/Sessions/Playing/Progress", update).await;
    }
    let malformed = f
        .app
        .post_auth("/Sessions/Playing/Stopped?PlaySessionId=queue", &f.token)
        .header("Content-Type", "application/json")
        .body("{broken")
        .send()
        .await
        .unwrap();
    assert_eq!(malformed.status(), 204);
    let session = f.session().await;
    assert_eq!(session.now_playing_item_id, Some(f.a));
    let stored = &session.capabilities["LinlangSessionState"]["PlayQueue"];
    assert_eq!(stored["PlaylistIndex"], 1);
    assert_eq!(stored["PlaylistLength"], 5);

    let response = f
        .app
        .get_auth("/Sessions/PlayQueue", &f.token)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let queue: Value = response.json().await.unwrap();
    assert_eq!(queue["TotalRecordCount"], 2);
    assert_eq!(queue["Items"][0]["Id"], f.a.to_string());
    assert!(queue["Items"][0]["PlaylistItemId"].is_null());
    assert_eq!(queue["Items"][1]["Id"], f.b.to_string());
    assert_eq!(queue["Items"][1]["PlaylistItemId"], "42");

    // Still active after malformed JSON, so a genuine empty stop can clear it.
    let stop = f
        .app
        .post_auth("/Sessions/Playing/Stopped", &f.token)
        .send()
        .await
        .unwrap();
    assert_eq!(stop.status(), 204);
    let session = f.session().await;
    assert_eq!(session.now_playing_item_id, None);
    assert!(session.capabilities["LinlangSessionState"]["PlayQueue"].is_null());
}
