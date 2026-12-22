//! Sessions、PlaystateService、Auth/Keys 端点集成测试

use crate::common::{TestApp, emby_auth_header};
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
    let database_url = std::env::var("TEST_DATABASE_URL")
        .or_else(|_| std::env::var("DATABASE_URL"))
        .unwrap_or_else(|_| "postgres://linlang:password@localhost:5432/linlang_test".into());
    let pool = emby_db::pool::create_pool(&database_url, 4)
        .await
        .expect("Cannot connect to test database");

    let user_id = Uuid::new_v4();
    let library_id = Uuid::new_v4();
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
    sqlx::query("INSERT INTO libraries (id, name, type) VALUES ($1, $2, 'movies')")
        .bind(library_id)
        .bind(format!("Hills resume {library_id}"))
        .execute(&pool)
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
    let public_id = items::get_by_id(&pool, item_id)
        .await
        .expect("Cannot query test movie")
        .expect("Test movie disappeared")
        .public_id;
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
