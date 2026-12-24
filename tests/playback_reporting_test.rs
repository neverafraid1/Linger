//! End-to-end PostgreSQL integration tests for:
//! 1. Playback Reporting session capture (new + legacy APIs, Ping, Flush, Shutdown)
//! 2. All 12 standard Emby `/user_usage_stats/*` REST endpoints
//! 3. Linlang Admin `/Linlang/PlaybackStats/*` analytics, library assets, settings & cleanup
//! 4. Standard Embyboss API compatibility (`BlockedMediaFolders`, empty JSON Stop body,
//!    and `users.last_activity_at` advancement via `sessions::touch_batch`)

use axum::http::StatusCode;
use chrono::{Duration as ChronoDuration, Utc};
use emby_db::repo::playback_reporting::{NewPlaybackActivity, uuid_to_raw};
use serde_json::{Value, json};
use sqlx::PgPool;
use std::time::Duration;
use uuid::Uuid;

use crate::common::{
    TestApp, emby_auth_header, insert_test_library, insert_test_series_and_episodes, test_pool,
    unique_tmdb_id,
};

static GLOBAL_PLAYBACK_STATS_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn insert_movie_with_versions(
    pool: &PgPool,
    library_id: i64,
    name: &str,
    tmdb: u64,
    versions: &[(i32, i32, &str, i64, Option<&str>)],
) -> (i64, Vec<i64>) {
    let data_key = format!("movie:tmdb:{tmdb}");
    let entity_id: i64 = sqlx::query_scalar(
        r#"INSERT INTO media_entities
             (library_id, name, type, production_year, provider_ids, user_data_key)
           VALUES ($1, $2, 'Movie', 2024, $3, $4)
           RETURNING id"#,
    )
    .bind(library_id)
    .bind(name)
    .bind(json!({ "Tmdb": tmdb.to_string() }))
    .bind(&data_key)
    .fetch_one(pool)
    .await
    .unwrap();

    let source_group = (versions.len() > 1).then(|| format!("grp-{entity_id}"));
    let presentation_id: i64 = sqlx::query_scalar(
        r#"INSERT INTO media_presentations (entity_id, library_id, source_group)
           VALUES ($1, $2, $3)
           RETURNING id"#,
    )
    .bind(entity_id)
    .bind(library_id)
    .bind(&source_group)
    .fetch_one(pool)
    .await
    .unwrap();

    let mut out = Vec::new();
    for (idx, &(width, height, codec, size, strm_target)) in versions.iter().enumerate() {
        let ver_id: i64 = sqlx::query_scalar(
            r#"INSERT INTO media_versions
                 (entity_id, presentation_id, library_id, path, run_time_ticks,
                  width, height, video_codec, size, entity_type, strm_target, source_group)
               VALUES ($1, $2, $3, $4, 72000000000, $5, $6, $7, $8, 'Movie', $9, $10)
               RETURNING id"#,
        )
        .bind(entity_id)
        .bind(presentation_id)
        .bind(library_id)
        .bind(format!("/media/{name}-v{idx}-ent-{entity_id}.mkv"))
        .bind(width)
        .bind(height)
        .bind(codec)
        .bind(size)
        .bind(strm_target)
        .bind(&source_group)
        .fetch_one(pool)
        .await
        .unwrap();
        if idx == 0 {
            sqlx::query("UPDATE media_entities SET primary_version_id = $2 WHERE id = $1")
                .bind(entity_id)
                .bind(ver_id)
                .execute(pool)
                .await
                .unwrap();
        }
        out.push(ver_id);
    }
    (entity_id, out)
}

#[tokio::test]
#[ignore]
async fn test_playback_reporting_lifecycle_legacy_and_emby_endpoints() {
    let _serial_guard = GLOBAL_PLAYBACK_STATS_TEST_LOCK.lock().await;
    let mut app = TestApp::spawn_with_playback_reporting().await;
    let pool = test_pool().await;
    let suffix = Uuid::new_v4().simple().to_string();

    // Disable short-play filter for live quick-elapsed HTTP playback assertions,
    // and ensure clean baseline for our isolated test users.
    let (admin_id, admin_token, _admin_sess) = app
        .create_and_login_user(&pool, &format!("pr_admin_{suffix}"), true)
        .await;
    let (user_id, user_token, _user_sess) = app
        .create_and_login_user(&pool, &format!("pr_user_{suffix}"), false)
        .await;
    let api_key = format!("pr-apikey-{suffix}");
    emby_db::repo::api_keys::insert(&pool, &api_key, "EmbyStatKey", "1.0", "", 0, "", "")
        .await
        .unwrap();

    // Non-admin must get 403 on both `/user_usage_stats/*` and `/Linlang/PlaybackStats/*`.
    let forbidden_emby = app
        .get_auth("/emby/user_usage_stats/PlayActivity", &user_token)
        .send()
        .await
        .unwrap();
    assert_eq!(forbidden_emby.status(), StatusCode::FORBIDDEN);
    let forbidden_admin = app
        .get_auth("/Linlang/PlaybackStats/Summary", &user_token)
        .send()
        .await
        .unwrap();
    assert_eq!(forbidden_admin.status(), StatusCode::FORBIDDEN);

    // Turn off short-play filtering temporarily so 1s live HTTP playback survives stop.
    let set_resp = app
        .post("/Linlang/PlaybackStats/Settings")
        .header("X-Emby-Authorization", emby_auth_header(&admin_token))
        .json(&json!({
            "Enabled": true,
            "RetentionDays": 90,
            "IgnoreShortPlays": false,
            "MinDurationSecs": 15,
            "IgnoredUserIds": []
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(set_resp.status(), StatusCode::OK);

    let lib_id = insert_test_library(&pool, &format!("StatsLib-{suffix}"), "movies").await;
    let (movie_entity_id, movie_versions) = insert_movie_with_versions(
        &pool,
        lib_id,
        &format!("Interstellar-{suffix}"),
        unique_tmdb_id(),
        &[
            (3840, 2160, "hevc", 20_000_000_000, None),
            (
                1920,
                1080,
                "h264",
                4_000_000_000,
                Some("https://cdn.example/interstellar.mkv"),
            ),
        ],
    )
    .await;
    let show_title = format!("Star Wars - The Clone Wars {suffix}");
    let (series_ver_id, eps) = insert_test_series_and_episodes(
        &pool,
        lib_id,
        &show_title,
        unique_tmdb_id(),
        24_000_000_000,
        &[(1, 1, "Ambush"), (1, 2, "Rising Malevolence")],
    )
    .await;

    // 1. New `/Sessions/Playing*` lifecycle: duplicate Start (idempotent), Progress, Ping,
    //    switch to Episode 2, delayed Stop for Movie (must NOT stop Episode 2!), then Flush.
    for _ in 0..2 {
        let r = app
            .post_auth("/Sessions/Playing", &user_token)
            .header("X-Forwarded-For", "203.0.113.10")
            .json(&json!({
                "ItemId": movie_versions[0].to_string(),
                "PlaySessionId": "ps-live-1",
                "PlayMethod": "DirectPlay",
                "PositionTicks": 0
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::NO_CONTENT);
    }
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let r = app
        .post("/Sessions/Playing/Progress")
        .header("X-Emby-Authorization", emby_auth_header(&user_token))
        .json(&json!({
            "ItemId": movie_versions[0].to_string(),
            "PlaySessionId": "ps-live-1",
            "PositionTicks": 10_000_000
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::NO_CONTENT);

    let r = app
        .post("/Sessions/Playing/Ping?PlaySessionId=ps-live-1")
        .header("X-Emby-Authorization", emby_auth_header(&user_token))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::NO_CONTENT);

    // Switch straight to Episode 1 without stopping Movie -> settles Movie, starts Episode 1.
    let r = app
        .post("/Sessions/Playing")
        .header("X-Emby-Authorization", emby_auth_header(&user_token))
        .json(&json!({
            "ItemId": eps[0].to_string(),
            "PlaySessionId": "ps-live-ep1",
            "PlayMethod": "Transcode",
            "PositionTicks": 0
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::NO_CONTENT);

    // Delayed Stop for Movie (both with ItemId AND omitted ItemId with old PlaySessionId)
    // must NOT stop active Episode 1 or clear its session state.
    let r = app
        .post("/Sessions/Playing/Stopped")
        .header("X-Emby-Authorization", emby_auth_header(&user_token))
        .json(&json!({
            "ItemId": movie_versions[0].to_string(),
            "PlaySessionId": "ps-live-1",
            "PositionTicks": 20_000_000
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
    let r = app
        .post("/Sessions/Playing/Stopped")
        .header("X-Emby-Authorization", emby_auth_header(&user_token))
        .json(&json!({
            "PlaySessionId": "ps-live-1",
            "PositionTicks": 21_000_000
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::NO_CONTENT);

    // Pause Episode 1 and verify `/user_usage_stats/session_list` reports real `PlayState.IsPaused == true`
    // and that Episode 1 is still active on the session!
    let r = app
        .post("/Sessions/Playing/Progress")
        .header("X-Emby-Authorization", emby_auth_header(&user_token))
        .json(&json!({
            "ItemId": eps[0].to_string(),
            "PlaySessionId": "ps-live-ep1",
            "IsPaused": true,
            "PositionTicks": 25_000_000
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
    let live_sess_list: Vec<Value> = app
        .get(&format!(
            "/emby/user_usage_stats/session_list?api_key={api_key}"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let user_raw_live = uuid_to_raw(user_id);
    let active_ep1_sess = live_sess_list
        .iter()
        .find(|s| s["user_id"] == user_raw_live)
        .expect("active user session must remain visible in session_list after delayed Stop");
    assert_eq!(active_ep1_sess["PlayState"]["IsPaused"], true);
    assert_eq!(active_ep1_sess["NowPlayingItem"]["Id"], eps[0].to_string());
    tokio::time::sleep(Duration::from_millis(1100)).await;

    // Stop Episode 1 cleanly, then send a delayed Progress for Episode 1 (tombstone blocks recreate).
    let r = app
        .post("/Sessions/Playing/Stopped")
        .header("X-Emby-Authorization", emby_auth_header(&user_token))
        .json(&json!({
            "ItemId": eps[0].to_string(),
            "PlaySessionId": "ps-live-ep1",
            "PositionTicks": 30_000_000
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
    let r = app
        .post("/Sessions/Playing/Progress")
        .header("X-Emby-Authorization", emby_auth_header(&user_token))
        .json(&json!({
            "ItemId": eps[0].to_string(),
            "PlaySessionId": "ps-live-ep1",
            "PositionTicks": 35_000_000
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::NO_CONTENT);

    // 2. Legacy `/Users/{uid}/PlayingItems/{id}` lifecycle for Episode 2.
    let r = app
        .post(&format!(
            "/Users/{user_id}/PlayingItems/{}?PlaySessionId=ps-legacy-ep2",
            eps[1]
        ))
        .header("X-Emby-Authorization", emby_auth_header(&user_token))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let r = app
        .post(&format!(
            "/Users/{user_id}/PlayingItems/{}/Progress?PlaySessionId=ps-legacy-ep2&PositionTicks=15000000",
            eps[1]
        ))
        .header("X-Emby-Authorization", emby_auth_header(&user_token))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
    app.flush_playback_reporting().await;
    let r = app
        .delete(&format!(
            "/Users/{user_id}/PlayingItems/{}?PlaySessionId=ps-legacy-ep2",
            eps[1]
        ))
        .header("X-Emby-Authorization", emby_auth_header(&user_token))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
    app.flush_playback_reporting().await;

    let user_raw = uuid_to_raw(user_id);
    let live_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM playback_activity WHERE user_id_raw = $1")
            .bind(&user_raw)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        live_count, 3,
        "duplicate Start & late Progress must produce exactly 3 rows (Movie + Ep1 + Ep2)"
    );

    // Seed second version of the SAME movie entity + an orphaned unknown-user row
    // so we can deterministically verify multi-version merging and `remove_unknown`.
    let now = Utc::now();
    emby_db::repo::playback_reporting::insert_activity(
        &pool,
        &NewPlaybackActivity {
            started_at: now - ChronoDuration::seconds(5),
            updated_at: now,
            user_id: Some(user_id),
            user_id_raw: user_raw.clone(),
            user_name_snapshot: format!("pr_user_{suffix}"),
            item_id: Some(movie_versions[1]),
            entity_id: Some(movie_entity_id),
            series_id: None,
            series_name: None,
            item_type: "Movie".into(),
            item_name: format!("Interstellar-{suffix}"),
            playback_method: "DirectStream".into(),
            transcode_reasons: String::new(),
            client_name: "Infuse".into(),
            device_id: "appletv".into(),
            device_name: "Apple TV".into(),
            remote_address: "203.0.113.20".into(),
            play_duration_secs: 600,
            pause_duration_secs: 120,
        },
    )
    .await
    .unwrap();
    let unknown_raw = uuid_to_raw(Uuid::new_v4());
    emby_db::repo::playback_reporting::insert_activity(
        &pool,
        &NewPlaybackActivity {
            started_at: now - ChronoDuration::hours(2),
            updated_at: now - ChronoDuration::hours(1),
            user_id: None,
            user_id_raw: unknown_raw.clone(),
            user_name_snapshot: "DeletedGhost".into(),
            item_id: None,
            entity_id: None,
            series_id: Some(series_ver_id),
            series_name: Some(show_title.clone()),
            item_type: "Episode".into(),
            item_name: format!("{show_title} - s01e01 - Ambush"),
            playback_method: "DirectPlay".into(),
            transcode_reasons: String::new(),
            client_name: "Web".into(),
            device_id: "ghost-dev".into(),
            device_name: "Ghost Browser".into(),
            remote_address: "203.0.113.99".into(),
            play_duration_secs: 300,
            pause_duration_secs: 0,
        },
    )
    .await
    .unwrap();

    // 3. Verify ALL 12 standard Emby `/emby/user_usage_stats/*` endpoints using Admin API Key!
    let today_str = chrono::Local::now().format("%Y-%m-%d").to_string();

    // (a) PlayActivity (time & count, labels_user present)
    let pa: Vec<Value> = app
        .get(&format!(
            "/emby/user_usage_stats/PlayActivity?days=7&end_date={today_str}&data_type=count&api_key={api_key}"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(pa.iter().any(|u| u["user_id"] == "labels_user"));
    let u_pa = pa
        .iter()
        .find(|u| u["user_id"] == user_raw)
        .expect("user in PlayActivity");
    assert_eq!(u_pa["user_usage"][&today_str], 4);

    // (b) HourlyReport (168 keys)
    let hourly: Value = app
        .get(&format!(
            "/emby/user_usage_stats/HourlyReport?days=7&user_id={user_raw}&api_key={api_key}"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(hourly.as_object().unwrap().len(), 168);
    assert!(
        hourly
            .as_object()
            .unwrap()
            .values()
            .filter_map(Value::as_i64)
            .sum::<i64>()
            >= 480
    );

    // (c) BreakdownReport: valid dimensions + UserId username mapping + invalid -> 400
    let bd_user: Vec<Value> = app
        .get(&format!(
            "/emby/user_usage_stats/UserId/BreakdownReport?days=7&api_key={api_key}"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        bd_user
            .iter()
            .any(|r| r["label"] == format!("pr_user_{suffix}"))
    );

    let bd_bad = app
        .get(&format!(
            "/emby/user_usage_stats/DROP_TABLE/BreakdownReport?api_key={api_key}"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(bd_bad.status(), StatusCode::BAD_REQUEST);

    // (d) MoviesReport merges both versions of Interstellar into ONE entry
    let movies_rep: Vec<Value> = app
        .get(&format!(
            "/emby/user_usage_stats/MoviesReport?days=7&user_id={user_raw}&api_key={api_key}"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let interstellar_entries: Vec<&Value> = movies_rep
        .iter()
        .filter(|m| m["label"] == format!("Interstellar-{suffix}"))
        .collect();
    assert_eq!(
        interstellar_entries.len(),
        1,
        "multi-version movie must aggregate into one MoviesReport row"
    );
    assert_eq!(interstellar_entries[0]["count"], 2);

    // (e) TvShowsReport keeps full title containing ` - ` intact!
    let shows_rep: Vec<Value> = app
        .get(&format!(
            "/emby/user_usage_stats/TvShowsReport?days=7&user_id={user_raw}&api_key={api_key}"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let sw = shows_rep
        .iter()
        .find(|s| s["label"] == show_title)
        .expect("series with hyphen in title must remain intact");
    assert_eq!(sw["count"], 2);

    // (f) user_activity
    let ua: Vec<Value> = app
        .get(&format!(
            "/emby/user_usage_stats/user_activity?days=7&api_key={api_key}"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let ua_user = ua
        .iter()
        .find(|r| r["user_id"] == user_raw)
        .expect("user in user_activity");
    assert!(ua_user["item_id"].is_i64());
    assert!(ua_user["total_play_time"].is_string());
    assert!(ua_user["last_seen"].is_string());

    // (g) UserPlaylist: duration MUST be string, item_id MUST be number, wildcard filter works
    let up: Vec<Value> = app
        .get(&format!(
            "/emby/user_usage_stats/UserPlaylist?days=7&user_id={user_raw}&aggregate_data=false&filter_name=*Interstellar*&api_key={api_key}"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(up.len(), 2);
    assert!(up[0]["duration"].is_string());
    assert!(up[0]["item_id"].is_i64());

    // (h) {UserID}/{Date}/GetItems: PascalCase string fields inside `activity`
    let day_items: Value = app
        .get(&format!(
            "/emby/user_usage_stats/{user_raw}/{today_str}/GetItems?Filter=Movie&api_key={api_key}"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(day_items["user_name"], format!("pr_user_{suffix}"));
    let act = day_items["activity"].as_array().unwrap();
    assert_eq!(act.len(), 2);
    assert!(act[0]["Id"].is_string());
    assert!(act[0]["Duration"].is_string());
    assert!(act[0]["RowId"].is_string());

    // (i) user_list + user_manage add/remove/remove_unknown
    let add_res: i64 = app
        .get(&format!(
            "/emby/user_usage_stats/user_manage/add/{user_raw}?api_key={api_key}"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(add_res, 1);

    let ul: Vec<Value> = app
        .get(&format!(
            "/emby/user_usage_stats/user_list?api_key={api_key}"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        ul.iter()
            .any(|u| u["id"] == user_raw && u["in_list"] == true)
    );

    // Excluded user must vanish from PlayActivity
    let pa_excl: Vec<Value> = app
        .get(&format!(
            "/emby/user_usage_stats/PlayActivity?days=7&api_key={api_key}"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!pa_excl.iter().any(|u| u["user_id"] == user_raw));

    let rem_res: i64 = app
        .get(&format!(
            "/emby/user_usage_stats/user_manage/remove/{user_raw}?api_key={api_key}"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(rem_res, 1);

    let removed_unknown: i64 = app
        .get(&format!(
            "/emby/user_usage_stats/user_manage/remove_unknown/0?api_key={api_key}"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(removed_unknown >= 1);

    // (j) type_filter_list & session_list
    let types: Vec<String> = app
        .get(&format!(
            "/emby/user_usage_stats/type_filter_list?api_key={api_key}"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(types.contains(&"Movie".to_string()));
    assert!(types.contains(&"Episode".to_string()));

    let sess_list: Vec<Value> = app
        .get(&format!(
            "/emby/user_usage_stats/session_list?api_key={api_key}"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!sess_list.is_empty());

    // Verify graceful shutdown settles an active in-flight playback cleanly.
    let r = app
        .post("/Sessions/Playing")
        .header("X-Emby-Authorization", emby_auth_header(&admin_token))
        .json(&json!({
            "ItemId": movie_versions[0].to_string(),
            "PlaySessionId": "ps-shutdown",
            "PlayMethod": "DirectPlay",
            "PositionTicks": 0
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
    app.shutdown_playback_reporting().await;

    let admin_raw = uuid_to_raw(admin_id);
    let admin_rows: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM playback_activity WHERE user_id_raw = $1")
            .bind(&admin_raw)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(admin_rows, 1);

    // Restore default settings before releasing global test lock.
    let _ = app
        .post("/Linlang/PlaybackStats/Settings")
        .header("X-Emby-Authorization", emby_auth_header(&admin_token))
        .json(&json!({
            "Enabled": true,
            "RetentionDays": 90,
            "IgnoreShortPlays": true,
            "MinDurationSecs": 15,
            "IgnoredUserIds": []
        }))
        .send()
        .await;
}

#[tokio::test]
#[ignore]
async fn test_playback_stats_admin_api_settings_assets_and_cleanup() {
    let _serial_guard = GLOBAL_PLAYBACK_STATS_TEST_LOCK.lock().await;
    let app = TestApp::spawn_with_playback_reporting().await;
    let pool = test_pool().await;
    let suffix = Uuid::new_v4().simple().to_string();

    let (admin_id, admin_token, _) = app
        .create_and_login_user(&pool, &format!("ps_admin_{suffix}"), true)
        .await;
    let admin_raw = uuid_to_raw(admin_id);
    let lib_id = insert_test_library(&pool, &format!("AssetLib-{suffix}"), "movies").await;
    let (movie_ent, movie_vers) = insert_movie_with_versions(
        &pool,
        lib_id,
        &format!("Dune4K-{suffix}"),
        unique_tmdb_id(),
        &[
            (3840, 2160, "hevc", 30_000_000_000, None),
            (
                1920,
                1080,
                "h264",
                8_000_000_000,
                Some("https://remote.example/dune.strm"),
            ),
        ],
    )
    .await;

    // Seed 1 normal play (120s), 1 short play (5s), and 1 expired play (120 days ago).
    let now = Utc::now();
    let short_id = emby_db::repo::playback_reporting::insert_activity(
        &pool,
        &NewPlaybackActivity {
            started_at: now - ChronoDuration::minutes(5),
            updated_at: now - ChronoDuration::minutes(5),
            user_id: Some(admin_id),
            user_id_raw: admin_raw.clone(),
            user_name_snapshot: format!("ps_admin_{suffix}"),
            item_id: Some(movie_vers[0]),
            entity_id: Some(movie_ent),
            series_id: None,
            series_name: None,
            item_type: "Movie".into(),
            item_name: format!("Dune4K-{suffix}"),
            playback_method: "DirectPlay".into(),
            transcode_reasons: String::new(),
            client_name: "Infuse".into(),
            device_id: "atv".into(),
            device_name: "LivingRoomTV".into(),
            remote_address: "198.51.100.7".into(),
            play_duration_secs: 5,
            pause_duration_secs: 0,
        },
    )
    .await
    .unwrap();
    let normal_id = emby_db::repo::playback_reporting::insert_activity(
        &pool,
        &NewPlaybackActivity {
            started_at: now - ChronoDuration::minutes(10),
            updated_at: now - ChronoDuration::minutes(8),
            user_id: Some(admin_id),
            user_id_raw: admin_raw.clone(),
            user_name_snapshot: format!("ps_admin_{suffix}"),
            item_id: Some(movie_vers[0]),
            entity_id: Some(movie_ent),
            series_id: None,
            series_name: None,
            item_type: "Movie".into(),
            item_name: format!("Dune4K-{suffix}"),
            playback_method: "DirectPlay".into(),
            transcode_reasons: String::new(),
            client_name: "Infuse".into(),
            device_id: "atv".into(),
            device_name: "LivingRoomTV".into(),
            remote_address: "198.51.100.7".into(),
            play_duration_secs: 150,
            pause_duration_secs: 30,
        },
    )
    .await
    .unwrap();
    emby_db::repo::playback_reporting::insert_activity(
        &pool,
        &NewPlaybackActivity {
            started_at: now - ChronoDuration::days(120),
            updated_at: now - ChronoDuration::days(120),
            user_id: Some(admin_id),
            user_id_raw: admin_raw.clone(),
            user_name_snapshot: format!("ps_admin_{suffix}"),
            item_id: Some(movie_vers[0]),
            entity_id: Some(movie_ent),
            series_id: None,
            series_name: None,
            item_type: "Movie".into(),
            item_name: format!("Dune4K-{suffix}"),
            playback_method: "Transcode".into(),
            transcode_reasons: String::new(),
            client_name: "Web".into(),
            device_id: "old".into(),
            device_name: "OldLaptop".into(),
            remote_address: "198.51.100.8".into(),
            play_duration_secs: 300,
            pause_duration_secs: 0,
        },
    )
    .await
    .unwrap();

    // Ensure IgnoreShortPlays=true hides the 5s play from Summary & History.
    app.post("/Linlang/PlaybackStats/Settings")
        .header("X-Emby-Authorization", emby_auth_header(&admin_token))
        .json(&json!({
            "Enabled": true,
            "RetentionDays": 90,
            "IgnoreShortPlays": true,
            "MinDurationSecs": 15,
            "IgnoredUserIds": []
        }))
        .send()
        .await
        .unwrap();

    let sum_filtered: Value = app
        .get_auth(
            &format!(
                "/Linlang/PlaybackStats/Summary?Days=30&UserId={admin_raw}&TzOffsetMinutes=480"
            ),
            &admin_token,
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(sum_filtered["Totals"]["TotalPlays"], 1);
    assert_eq!(sum_filtered["Totals"]["TotalDurationSecs"], 120);
    assert!(
        sum_filtered["LibraryAssets"]["MovieCount"]
            .as_i64()
            .unwrap()
            >= 1
    );
    assert!(
        sum_filtered["LibraryAssets"]["ByResolution"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b["Label"] == "4K")
    );

    // Disable IgnoreShortPlays -> the 5s play becomes visible immediately!
    app.post("/Linlang/PlaybackStats/Settings")
        .header("X-Emby-Authorization", emby_auth_header(&admin_token))
        .json(&json!({
            "Enabled": true,
            "RetentionDays": 90,
            "IgnoreShortPlays": false,
            "MinDurationSecs": 15,
            "IgnoredUserIds": []
        }))
        .send()
        .await
        .unwrap();

    let hist: Value = app
        .get_auth(
            &format!(
                "/Linlang/PlaybackStats/History?Days=30&UserId={admin_raw}&Search=Dune4K-{suffix}&Client=Infuse&RemoteAddress=198.51.100.7"
            ),
            &admin_token,
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(hist["TotalRecordCount"], 2);

    // Delete single history row
    let del = app
        .delete(&format!("/Linlang/PlaybackStats/History/{short_id}"))
        .header("X-Emby-Authorization", emby_auth_header(&admin_token))
        .send()
        .await
        .unwrap();
    assert_eq!(del.status(), StatusCode::NO_CONTENT);

    // Cleanup expired (> 90d) removes the 120-day-old row while preserving normal_id
    let clean: Value = app
        .post("/Linlang/PlaybackStats/Cleanup")
        .header("X-Emby-Authorization", emby_auth_header(&admin_token))
        .json(&json!({ "Mode": "expired" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(clean["DeletedCount"].as_u64().unwrap() >= 1);
    let still_exists: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM playback_activity WHERE id = $1)")
            .bind(normal_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(still_exists);

    // Verify CleanPlaybackReportingHistory built-in task is registered and exposed by /ScheduledTasks.
    let tasks_resp = app
        .get("/ScheduledTasks")
        .header("X-Emby-Authorization", emby_auth_header(&admin_token))
        .send()
        .await
        .unwrap();
    assert_eq!(tasks_resp.status(), 200);
    let tasks_json: Vec<Value> = tasks_resp.json().await.unwrap();
    assert!(
        tasks_json
            .iter()
            .any(|t| t["Key"] == "CleanPlaybackReportingHistory"),
        "expected CleanPlaybackReportingHistory in /ScheduledTasks: {tasks_json:?}"
    );
    let task_exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM scheduled_tasks WHERE key = 'CleanPlaybackReportingHistory')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(task_exists);

    // Restore default settings before releasing global test lock.
    let _ = app
        .post("/Linlang/PlaybackStats/Settings")
        .header("X-Emby-Authorization", emby_auth_header(&admin_token))
        .json(&json!({
            "Enabled": true,
            "RetentionDays": 90,
            "IgnoreShortPlays": true,
            "MinDurationSecs": 15,
            "IgnoredUserIds": []
        }))
        .send()
        .await;
}

#[tokio::test]
#[ignore]
async fn test_embyboss_standard_api_compat_and_user_activity_sync() {
    let app = TestApp::spawn().await;
    let pool = test_pool().await;
    let suffix = Uuid::new_v4().simple().to_string();

    let api_key = format!("embyboss-key-{suffix}");
    emby_db::repo::api_keys::insert(&pool, &api_key, "SakuraBot", "1.0", "", 0, "", "")
        .await
        .unwrap();

    let lib1_id = insert_test_library(&pool, &format!("Movies-{suffix}"), "movies").await;
    let lib2_id = insert_test_library(&pool, &format!("Hidden-{suffix}"), "movies").await;
    let (_, m1) = insert_movie_with_versions(
        &pool,
        lib1_id,
        &format!("VisibleMovie-{suffix}"),
        unique_tmdb_id(),
        &[(1920, 1080, "h264", 1_000_000, None)],
    )
    .await;
    let (_, m2) = insert_movie_with_versions(
        &pool,
        lib2_id,
        &format!("HiddenMovie-{suffix}"),
        unique_tmdb_id(),
        &[(1920, 1080, "h264", 1_000_000, None)],
    )
    .await;

    // 1. Create user with Sakura BOT style headers (X-Emby-Token, no X-Emby-Authorization)
    let username = format!("boss_user_{suffix}");
    let created: Value = app
        .post("/emby/Users/New")
        .header("X-Emby-Token", &api_key)
        .header("X-Emby-Client", "Sakura BOT")
        .header("X-Emby-Device-Name", "Sakura BOT")
        .json(&json!({ "Name": username }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let uid_hex = created["Id"].as_str().unwrap().to_string();
    assert_eq!(uid_hex.len(), 32);

    // 2. Set password
    let pw_resp = app
        .post(&format!("/emby/Users/{uid_hex}/Password"))
        .header("X-Emby-Token", &api_key)
        .json(&json!({ "Id": uid_hex, "NewPw": "Secret1234" }))
        .send()
        .await
        .unwrap();
    assert_eq!(pw_resp.status(), StatusCode::NO_CONTENT);

    // 3. List VirtualFolders, extract Guid for Lib1, hide Lib2 via EnabledFolders + BlockedMediaFolders
    let folders: Vec<Value> = app
        .get(&format!("/emby/Library/VirtualFolders?api_key={api_key}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let lib1_guid = folders
        .iter()
        .find(|f| f["Name"] == format!("Movies-{suffix}"))
        .unwrap()["Guid"]
        .as_str()
        .unwrap()
        .to_string();

    let pol_resp = app
        .post(&format!("/emby/Users/{uid_hex}/Policy"))
        .header("X-Emby-Token", &api_key)
        .json(&json!({
            "IsAdministrator": false,
            "IsDisabled": false,
            "EnableAllFolders": false,
            "EnabledFolders": [lib1_guid],
            "BlockedMediaFolders": [format!("Hidden-{suffix}")],
            "SimultaneousStreamLimit": 2,
            "EnableAllDevices": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(pol_resp.status(), StatusCode::NO_CONTENT);

    // Verify `BlockedMediaFolders` round-trips cleanly in GET /emby/Users/{id}
    let user_detail: Value = app
        .get(&format!("/emby/Users/{uid_hex}"))
        .header("X-Emby-Token", &api_key)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        user_detail["Policy"]["BlockedMediaFolders"],
        json!([format!("Hidden-{suffix}")])
    );

    // 4. AuthenticateByName WITHOUT X-Emby-Device-Id / X-Emby-Authorization (exact Embyboss style)
    let login: Value = app
        .post("/emby/Users/AuthenticateByName")
        .header("X-Emby-Token", &api_key)
        .header("X-Emby-Client", "Sakura BOT")
        .header("X-Emby-Device-Name", "Sakura BOT")
        .header("X-Emby-Client-Version", "1.0.0")
        .json(&json!({ "Username": username, "Pw": "Secret1234" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let user_token = login["AccessToken"].as_str().unwrap().to_string();
    let user_session_id = login["SessionInfo"]["Id"].as_str().unwrap().to_string();

    // Target user sees VisibleMovie and CANNOT see HiddenMovie
    let user_items: Value = app
        .get_auth(
            &format!("/emby/Users/{uid_hex}/Items?Recursive=true&IncludeItemTypes=Movie"),
            &user_token,
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let names: Vec<&str> = user_items["Items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|i| i["Name"].as_str())
        .collect();
    assert!(names.contains(&format!("VisibleMovie-{suffix}").as_str()));
    assert!(!names.contains(&format!("HiddenMovie-{suffix}").as_str()));

    // 5. Verify `sessions::touch_batch()` advances `users.last_activity_at` so long-lived
    //    active tokens advance `GET /emby/Users[].LastActivityDate`.
    let uid_uuid = Uuid::parse_str(&uid_hex).unwrap();
    let old_ts = Utc::now() - ChronoDuration::days(15);
    sqlx::query("UPDATE users SET last_activity_at = $2 WHERE id = $1")
        .bind(uid_uuid)
        .bind(old_ts)
        .execute(&pool)
        .await
        .unwrap();
    emby_db::repo::sessions::touch_batch(&pool, std::slice::from_ref(&user_session_id))
        .await
        .unwrap();
    let users_list: Vec<Value> = app
        .get("/emby/Users")
        .header("X-Emby-Token", &api_key)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let listed = users_list
        .iter()
        .find(|u| u["Id"] == uid_hex)
        .expect("created user in /emby/Users");
    let updated_activity =
        chrono::DateTime::parse_from_rfc3339(listed["LastActivityDate"].as_str().unwrap()).unwrap();
    assert!(
        updated_activity > old_ts + ChronoDuration::days(10),
        "sessions::touch_batch must advance users.last_activity_at"
    );

    // 6. Embyboss empty JSON body POST /emby/Sessions/{id}/Playing/Stop MUST return 204 (not 400!)
    let stop_cmd = app
        .post(&format!("/emby/Sessions/{user_session_id}/Playing/Stop"))
        .header("X-Emby-Token", &api_key)
        .header("Content-Type", "application/json")
        .body("")
        .send()
        .await
        .unwrap();
    assert_eq!(stop_cmd.status(), StatusCode::NO_CONTENT);

    let msg_cmd = app
        .post(&format!("/emby/Sessions/{user_session_id}/Message"))
        .header("X-Emby-Token", &api_key)
        .json(&json!({ "Header": "Notice", "Text": "Hello", "TimeoutMs": 5000 }))
        .send()
        .await
        .unwrap();
    assert_eq!(msg_cmd.status(), StatusCode::NO_CONTENT);

    // 7. Users/Query, Items/Counts, Search, Favorite, ResetPassword, Delete
    let q_users: Value = app
        .get(&format!(
            "/emby/Users/Query?NameStartsWithOrGreater={username}&api_key={api_key}"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        q_users["Items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|u| u["Name"] == username)
    );

    let fav = app
        .post(&format!("/emby/Users/{uid_hex}/FavoriteItems/{}", m1[0]))
        .header("X-Emby-Token", &api_key)
        .send()
        .await
        .unwrap();
    assert_eq!(fav.status(), StatusCode::OK);
    let _ = m2;

    let reset = app
        .post(&format!("/emby/Users/{uid_hex}/Password"))
        .header("X-Emby-Token", &api_key)
        .json(&json!({ "Id": uid_hex, "ResetPassword": true }))
        .send()
        .await
        .unwrap();
    assert_eq!(reset.status(), StatusCode::NO_CONTENT);

    let del = app
        .delete(&format!("/emby/Users/{uid_hex}"))
        .header("X-Emby-Token", &api_key)
        .send()
        .await
        .unwrap();
    assert_eq!(del.status(), StatusCode::NO_CONTENT);
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn test_playback_reporting_percent_filter_hyphenated_tv_fallback_and_invalid_day_user_id() {
    let _serial_guard = GLOBAL_PLAYBACK_STATS_TEST_LOCK.lock().await;
    let app = TestApp::spawn().await;
    let pool = test_pool().await;
    let suffix = &Uuid::new_v4().simple().to_string()[..8];
    let (_admin_id, _admin_token, _) = app
        .create_and_login_user(&pool, &format!("pr_edge_admin_{suffix}"), true)
        .await;
    let (user_a_id, user_a_token, _) = app
        .create_and_login_user(&pool, &format!("pr_edge_a_{suffix}"), false)
        .await;
    let (user_b_id, _user_b_token, _) = app
        .create_and_login_user(&pool, &format!("pr_edge_b_{suffix}"), false)
        .await;
    let api_key = format!("pr-edge-{suffix}");
    emby_db::repo::api_keys::insert(&pool, &api_key, "PrEdgeKey", "1.0", "", 0, "", "")
        .await
        .unwrap();

    let now = Utc::now();
    let user_a_raw = user_a_id.simple().to_string();
    let user_b_raw = user_b_id.simple().to_string();

    // Seed 1) Movie with literal `%` in title ("100% Wolf")
    //      2) Imported/historical hyphenated TV episodes WITHOUT series_id / series_name
    //      3) Another user's movie activity on the same day
    for (uid, uid_raw, uname, item_type, item_name) in [
        (
            user_a_id,
            user_a_raw.as_str(),
            "user_a",
            "Movie",
            "100% Wolf",
        ),
        (
            user_a_id,
            user_a_raw.as_str(),
            "user_a",
            "Episode",
            "Star Wars - The Clone Wars - s01e01 - Ambush",
        ),
        (
            user_a_id,
            user_a_raw.as_str(),
            "user_a",
            "Episode",
            "Star Wars - The Clone Wars - s01e02 - Rising Malevolence",
        ),
        (
            user_b_id,
            user_b_raw.as_str(),
            "user_b",
            "Movie",
            "Other User Film",
        ),
    ] {
        emby_db::repo::playback_reporting::insert_activity(
            &pool,
            &emby_db::repo::playback_reporting::NewPlaybackActivity {
                started_at: now,
                updated_at: now,
                user_id: Some(uid),
                user_id_raw: uid_raw.to_string(),
                user_name_snapshot: uname.to_string(),
                item_id: None,
                entity_id: None,
                series_id: None,
                series_name: None,
                item_type: item_type.into(),
                item_name: item_name.into(),
                playback_method: "DirectPlay".into(),
                transcode_reasons: String::new(),
                client_name: "TestClient".into(),
                device_id: "dev-edge".into(),
                device_name: "EdgeDev".into(),
                remote_address: "127.0.0.1".into(),
                play_duration_secs: 600,
                pause_duration_secs: 0,
            },
        )
        .await
        .unwrap();
    }

    // 1. Substring search with literal `%` (`FilterName=100%`) MUST find "100% Wolf".
    let playlist: Vec<Value> = app
        .get(&format!(
            "/emby/user_usage_stats/UserPlaylist?days=7&user_id={user_a_raw}&filter_name=100%25&api_key={api_key}"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        playlist.len(),
        1,
        "FilterName='100%' without '*' wildcard must match '100% Wolf' as substring; got {playlist:?}"
    );
    assert_eq!(playlist[0]["item_name"], "100% Wolf");

    // 2. TvShowsReport for historical/imported episodes without series_name MUST preserve
    //    hyphenated series titles ("Star Wars - The Clone Wars", NOT truncated "Star Wars").
    let tv_report: Vec<Value> = app
        .get(&format!(
            "/emby/user_usage_stats/TvShowsReport?days=7&user_id={user_a_raw}&api_key={api_key}"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        tv_report
            .iter()
            .any(|row| row["label"] == "Star Wars - The Clone Wars" && row["count"] == 2),
        "TvShowsReport must preserve full hyphenated series title when series_name is NULL; got {tv_report:?}"
    );

    // 3. GetItems with a user_id that normalizes to empty ("---") MUST return 400 Bad Request,
    //    NEVER silently drop the user filter and leak every user's day items!
    let today_str = chrono::Local::now().format("%Y-%m-%d").to_string();
    let bad_day_resp = app
        .get(&format!(
            "/emby/user_usage_stats/---/{today_str}/GetItems?api_key={api_key}"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(
        bad_day_resp.status(),
        StatusCode::BAD_REQUEST,
        "GetItems with empty-after-normalization user_id must return 400 instead of dumping all users"
    );

    // 4. Non-admin users MUST get 403 Forbidden across all Playback Reporting endpoints.
    for path in [
        "/Linlang/PlaybackStats/History",
        "/Linlang/PlaybackStats/Settings",
        "/emby/user_usage_stats/UserPlaylist",
        &format!("/emby/user_usage_stats/{user_a_raw}/{today_str}/GetItems"),
        "/emby/user_usage_stats/session_list",
        "/emby/user_usage_stats/user_list",
    ] {
        let resp = app.get_auth(path, &user_a_token).send().await.unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::FORBIDDEN,
            "non-admin must receive 403 on {path}"
        );
    }
    let cleanup_forbidden = app
        .post("/Linlang/PlaybackStats/Cleanup")
        .header("X-Emby-Authorization", emby_auth_header(&user_a_token))
        .json(&json!({ "Mode": "expired" }))
        .send()
        .await
        .unwrap();
    assert_eq!(cleanup_forbidden.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn queued_progress_intervals_survive_short_play_filter_and_preserve_pause_state() {
    use emby_api::playback_reporting::{PlaybackReportingState, start_playback_reporting_worker};
    use emby_core::playback_reporting::{PlaybackReportingEvent, PlaybackReportingQueue};
    use std::sync::Arc;

    let _serial_guard = GLOBAL_PLAYBACK_STATS_TEST_LOCK.lock().await;
    let app = TestApp::spawn().await;
    let pool = test_pool().await;
    let name = format!("backlog-{}", Uuid::new_v4().simple());
    let (user_id, _, session) = app.create_and_login_user(&pool, &name, false).await;
    let library_id = insert_test_library(&pool, &name, "movies").await;
    let (_, versions) = insert_movie_with_versions(
        &pool,
        library_id,
        &name,
        unique_tmdb_id(),
        &[(1920, 1080, "h264", 1_000_000, None)],
    )
    .await;
    let item = versions[0];
    let start = Utc::now() - ChronoDuration::minutes(10);
    let at = |secs| start + ChronoDuration::seconds(secs);
    let progress = |ps: Option<&str>, secs, is_paused| PlaybackReportingEvent::Progress {
        session_id: session.clone(),
        user_id,
        logical_item_id: Some(item),
        item_id: Some(item),
        play_session_id: ps.map(str::to_owned),
        play_method: None,
        is_paused,
        client_name: None,
        device_id: name.clone(),
        device_name: None,
        remote_address: None,
        first_occurred_at: at(secs),
        occurred_at: at(secs),
    };
    let stop = |ps: &str, secs| PlaybackReportingEvent::Stop {
        session_id: session.clone(),
        user_id,
        logical_item_id: Some(item),
        item_id: Some(item),
        play_session_id: Some(ps.to_owned()),
        occurred_at: at(secs),
    };

    // Fill the queue before starting its only reader. The first play is
    // exactly the default 15s minimum, even though Stop follows immediately.
    let queue = PlaybackReportingQueue::default();
    for secs in [0, 5, 10, 15] {
        assert!(queue.enqueue(progress(Some("short"), secs, None)));
    }
    assert!(queue.enqueue(stop("short", 15)));

    // The next interval starts within 120s of the previous one and ends
    // farther away. Its entire duration must stay on the same activity row.
    for secs in [50, 110, 170, 230, 300] {
        assert!(queue.enqueue(progress(Some("long"), secs, None)));
    }
    assert!(queue.enqueue(stop("long", 300)));

    for (secs, is_paused) in [(320, Some(true)), (330, None)] {
        assert!(queue.enqueue(PlaybackReportingEvent::Start {
            session_id: session.clone(),
            user_id,
            logical_item_id: item,
            item_id: item,
            play_session_id: Some("paused".into()),
            play_method: None,
            is_paused,
            client_name: None,
            device_id: name.clone(),
            device_name: None,
            remote_address: None,
            occurred_at: at(secs),
        }));
    }
    assert!(queue.enqueue(progress(Some("paused"), 340, Some(false))));
    assert!(queue.enqueue(stop("paused", 360)));

    // This instance first acquires its ID on Stop. Neither form of delayed
    // progress should create a fifth activity, even with another late Stop.
    for secs in [400, 420] {
        assert!(queue.enqueue(progress(None, secs, None)));
    }
    assert!(queue.enqueue(stop("from-stop", 420)));
    assert!(queue.enqueue(progress(Some("from-stop"), 421, None)));
    assert!(queue.enqueue(progress(None, 422, None)));
    assert!(queue.enqueue(stop("from-stop", 445)));
    queue.close();

    let (_shutdown, rx) = tokio::sync::watch::channel(false);
    start_playback_reporting_worker(
        pool.clone(),
        Arc::new(PlaybackReportingState::default()),
        queue,
        rx,
    )
    .await
    .unwrap();
    let durations: Vec<(i32, i32)> = sqlx::query_as(
        "SELECT play_duration_secs, pause_duration_secs FROM playback_activity
         WHERE user_id_raw = $1 ORDER BY started_at",
    )
    .bind(uuid_to_raw(user_id))
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(durations, [(15, 0), (250, 0), (40, 20), (20, 0)]);
}
