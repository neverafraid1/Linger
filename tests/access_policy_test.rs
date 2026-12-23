//! Module 1 contract tests: authorization defaults, session/WebSocket eviction,
//! case-normalized tag policies, and parental-rating/tag policy enforcement
//! across Counts, Favorite Persons, Playlists, and BoxSets.

use chrono::Utc;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use uuid::Uuid;

use crate::common::TestApp;

fn test_database_url() -> String {
    std::env::var("TEST_DATABASE_URL")
        .or_else(|_| std::env::var("DATABASE_URL"))
        .unwrap_or_else(|_| "postgres://linlang:password@localhost:5432/linlang_test".into())
}

async fn test_pool() -> sqlx::PgPool {
    let pool = emby_db::pool::create_pool(&test_database_url(), 4)
        .await
        .expect("Cannot connect to test database");
    emby_db::pool::run_migrations(&pool)
        .await
        .expect("Test database migration failed");
    pool
}

async fn authenticate(app: &TestApp, username: &str, device_id: &str) -> String {
    let auth_header = format!(
        r#"MediaBrowser Client="PolicyContractTest", Device="Test", DeviceId="{device_id}", Version="1.0""#
    );
    let resp = app
        .post("/Users/AuthenticateByName")
        .header("X-Emby-Authorization", auth_header)
        .json(&json!({ "Username": username, "Pw": "" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "auth failed for {username}");
    let body: Value = resp.json().await.unwrap();
    body["AccessToken"].as_str().unwrap().to_string()
}

/// Open a real RFC 6455 WebSocket connection over TCP to `app` and assert HTTP 101.
async fn open_raw_websocket(app: &TestApp, path_and_query: &str) -> TcpStream {
    let addr = app
        .base_url
        .strip_prefix("http://")
        .expect("TestApp base_url must start with http://");
    let mut stream = TcpStream::connect(addr)
        .await
        .expect("Cannot open TCP connection to TestApp");
    let handshake = format!(
        "GET {path_and_query} HTTP/1.1\r\n\
         Host: {addr}\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
         Sec-WebSocket-Version: 13\r\n\r\n"
    );
    stream.write_all(handshake.as_bytes()).await.unwrap();

    let mut header_buf = Vec::new();
    let mut byte = [0u8; 1];
    while !header_buf.ends_with(b"\r\n\r\n") {
        let n = tokio::time::timeout(std::time::Duration::from_secs(2), stream.read(&mut byte))
            .await
            .expect("Timed out waiting for WebSocket HTTP upgrade headers")
            .unwrap();
        assert!(n > 0, "TCP closed before WebSocket handshake completed");
        header_buf.push(byte[0]);
    }
    let response = String::from_utf8_lossy(&header_buf);
    assert!(
        response.starts_with("HTTP/1.1 101"),
        "Expected 101 Switching Protocols, got: {response}"
    );
    stream
}

/// Contract 1: A non-admin whose stored `users.policy` is a partial JSON omitting
/// `EnableContentDeletion` (e.g. after a partial `POST /Users/{id}/Policy`) must
/// be denied `DELETE /Items/{id}` with Emby's 400 `"Item cannot be deleted"`
/// response and must not delete the item or file; explicitly enabling
/// `EnableContentDeletion: true` must then allow deletion.
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn non_admin_with_partial_policy_cannot_delete_items() {
    let app = TestApp::spawn().await;
    let pool = test_pool().await;
    let suffix = Uuid::new_v4().simple().to_string();

    let admin_name = format!("pol-admin-{suffix}");
    let user_name = format!("pol-user-{suffix}");
    let admin_id = emby_db::repo::users::insert(
        &pool,
        &admin_name,
        "",
        &json!({ "IsAdministrator": true, "EnableAllFolders": true }),
        &json!({}),
    )
    .await
    .unwrap();
    let user_id = emby_db::repo::users::insert(
        &pool,
        &user_name,
        "",
        &json!({ "IsAdministrator": false, "EnableAllFolders": true }),
        &json!({}),
    )
    .await
    .unwrap();

    let admin_token = authenticate(&app, &admin_name, &format!("adm-{suffix}")).await;

    // Simulate a partial policy update omitting EnableContentDeletion (e.g. setting BlockedTags)
    let update_resp = app
        .post(&format!("/Users/{user_id}/Policy"))
        .header("X-Emby-Token", &admin_token)
        .json(&json!({
            "IsAdministrator": false,
            "EnableAllFolders": true,
            "BlockedTags": ["Restricted"]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(update_resp.status(), 204);

    let user_token = authenticate(&app, &user_name, &format!("usr-{suffix}")).await;

    // Confirm GET /Users/{id} advertises EnableContentDeletion = false
    let user_dto: Value = app
        .get(&format!("/Users/{user_id}"))
        .header("X-Emby-Token", &user_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(user_dto["Policy"]["EnableContentDeletion"], false);

    let temp_dir = std::env::temp_dir().join(format!("linlang-mod1-del-{suffix}"));
    tokio::fs::create_dir_all(&temp_dir).await.unwrap();
    let media_path = temp_dir.join("protected.mkv");
    tokio::fs::write(&media_path, b"do-not-delete")
        .await
        .unwrap();

    let lib_id = emby_db::repo::libraries::insert(
        &pool,
        &format!("Mod1 Movies {suffix}"),
        "movies",
        &json!([temp_dir.to_string_lossy()]),
        &json!({}),
    )
    .await
    .unwrap();

    let movie_id = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            name: format!("Protected Movie {suffix}"),
            sort_name: Some("protected movie".into()),
            item_type: "Movie".into(),
            library_id: lib_id,
            date_created: Utc::now(),
            path: Some(media_path.to_string_lossy().into_owned()),
            media_sources: json!([]),
            media_streams: json!([]),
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
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let movie_pub = emby_db::repo::items::get_by_id(&pool, movie_id)
        .await
        .unwrap()
        .unwrap()
        .public_id;

    // Non-admin attempts to delete the item -> MUST be denied with Emby's 400
    // "Item cannot be deleted" response, and item + file MUST survive.
    let del_resp = app
        .delete(&format!("/Items/{movie_pub}"))
        .header("X-Emby-Token", &user_token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        del_resp.status(),
        400,
        "Non-admin with partial policy omitting EnableContentDeletion must be denied item deletion"
    );
    assert_eq!(del_resp.text().await.unwrap(), "Item cannot be deleted");
    assert!(
        emby_db::repo::items::get_by_id(&pool, movie_id)
            .await
            .unwrap()
            .is_some(),
        "Movie row must still exist after denied delete"
    );
    assert!(
        tokio::fs::metadata(&media_path).await.is_ok(),
        "Media file on disk must still exist after denied delete"
    );

    // Explicitly granting EnableContentDeletion: true must allow deletion (204)
    let allow_resp = app
        .post(&format!("/Users/{user_id}/Policy"))
        .header("X-Emby-Token", &admin_token)
        .json(&json!({
            "IsAdministrator": false,
            "EnableAllFolders": true,
            "EnableContentDeletion": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(allow_resp.status(), 204);

    let allowed_del_resp = app
        .delete(&format!("/Items/{movie_pub}"))
        .header("X-Emby-Token", &user_token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        allowed_del_resp.status(),
        204,
        "User explicitly granted EnableContentDeletion must be able to delete item"
    );
    assert!(
        emby_db::repo::items::get_by_id(&pool, movie_id)
            .await
            .unwrap()
            .is_none(),
        "Movie row should be deleted once EnableContentDeletion is granted"
    );

    // Cleanup
    let _ = emby_db::repo::items::delete(&pool, movie_id).await;
    let _ = emby_db::repo::libraries::delete(&pool, lib_id).await;
    let _ = emby_db::repo::users::delete(&pool, user_id).await;
    let _ = emby_db::repo::users::delete(&pool, admin_id).await;
    let _ = tokio::fs::remove_dir_all(&temp_dir).await;
}

/// Contract 2: Logging out a session or disabling a user must immediately terminate
/// any active WebSocket connection for that session (not keep it alive indefinitely).
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn revoked_or_disabled_session_closes_active_websocket() {
    let app = TestApp::spawn().await;
    let pool = test_pool().await;
    let suffix = Uuid::new_v4().simple().to_string();

    let admin_name = format!("ws-admin-{suffix}");
    let user_name = format!("ws-user-{suffix}");
    let admin_id = emby_db::repo::users::insert(
        &pool,
        &admin_name,
        "",
        &json!({ "IsAdministrator": true, "EnableAllFolders": true }),
        &json!({}),
    )
    .await
    .unwrap();
    let user_id = emby_db::repo::users::insert(
        &pool,
        &user_name,
        "",
        &json!({ "IsAdministrator": false, "EnableAllFolders": true }),
        &json!({}),
    )
    .await
    .unwrap();

    // Case A: Logout closes active WebSocket immediately
    let dev_a = format!("ws-logout-{suffix}");
    let token_a = authenticate(&app, &user_name, &dev_a).await;
    let mut ws_a =
        open_raw_websocket(&app, &format!("/socket?api_key={token_a}&deviceId={dev_a}")).await;

    let logout_resp = app
        .post("/Sessions/Logout")
        .header("X-Emby-Token", &token_a)
        .send()
        .await
        .unwrap();
    assert_eq!(logout_resp.status(), 204);

    let mut buf = [0u8; 64];
    let closed_a = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            match ws_a.read(&mut buf).await {
                Ok(0) => return true,
                // RFC 6455 Close frame opcode 0x8 (FIN+Close = 0x88)
                Ok(n) if n >= 2 && (buf[0] & 0x0f) == 0x8 => return true,
                Ok(_) => continue,
                Err(_) => return true,
            }
        }
    })
    .await
    .unwrap_or(false);
    assert!(
        closed_a,
        "Active WebSocket must close immediately after POST /Sessions/Logout"
    );

    // Case B: Admin disabling user closes active WebSocket immediately
    let admin_token = authenticate(&app, &admin_name, &format!("ws-adm-{suffix}")).await;
    let dev_b = format!("ws-disable-{suffix}");
    let token_b = authenticate(&app, &user_name, &dev_b).await;
    let mut ws_b =
        open_raw_websocket(&app, &format!("/socket?api_key={token_b}&deviceId={dev_b}")).await;

    let disable_resp = app
        .post(&format!("/Users/{user_id}/Policy"))
        .header("X-Emby-Token", &admin_token)
        .json(&json!({
            "IsAdministrator": false,
            "IsDisabled": true,
            "EnableAllFolders": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(disable_resp.status(), 204);

    let closed_b = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            match ws_b.read(&mut buf).await {
                Ok(0) => return true,
                Ok(n) if n >= 2 && (buf[0] & 0x0f) == 0x8 => return true,
                Ok(_) => continue,
                Err(_) => return true,
            }
        }
    })
    .await
    .unwrap_or(false);
    assert!(
        closed_b,
        "Active WebSocket must close immediately when admin disables the user"
    );

    // Cleanup
    let _ = emby_db::repo::users::delete(&pool, user_id).await;
    let _ = emby_db::repo::users::delete(&pool, admin_id).await;
}

/// Contract 3: Uppercase / mixed-case `BlockedTags` in `UserPolicy` must work
/// identically in both series-scoped and global `/Shows/NextUp` for exclusive
/// (`IsTagBlockingModeInclusive: false`) and inclusive (`true`) modes.
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn uppercase_blocked_tags_enforced_in_next_up_exclusive_and_inclusive() {
    let app = TestApp::spawn().await;
    let pool = test_pool().await;
    let suffix = Uuid::new_v4().simple().to_string();

    let excl_name = format!("nu-excl-{suffix}");
    let incl_name = format!("nu-incl-{suffix}");
    let excl_user_id = emby_db::repo::users::insert(
        &pool,
        &excl_name,
        "",
        &json!({
            "IsAdministrator": false,
            "EnableAllFolders": true,
            "BlockedTags": ["ADULT_ONLY"],
            "IsTagBlockingModeInclusive": false
        }),
        &json!({}),
    )
    .await
    .unwrap();
    let incl_user_id = emby_db::repo::users::insert(
        &pool,
        &incl_name,
        "",
        &json!({
            "IsAdministrator": false,
            "EnableAllFolders": true,
            "BlockedTags": ["FAMILY_OK"],
            "IsTagBlockingModeInclusive": true
        }),
        &json!({}),
    )
    .await
    .unwrap();

    let excl_token = authenticate(&app, &excl_name, &format!("nu-e-{suffix}")).await;
    let incl_token = authenticate(&app, &incl_name, &format!("nu-i-{suffix}")).await;

    let tv_lib_id = emby_db::repo::libraries::insert(
        &pool,
        &format!("NextUp Policy TV {suffix}"),
        "tvshows",
        &json!(["/tmp/nu-policy-tv"]),
        &json!({}),
    )
    .await
    .unwrap();

    let now = Utc::now();
    let series_id = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            name: format!("Policy Show {suffix}"),
            sort_name: Some(format!("policy show {suffix}")),
            item_type: "Series".into(),
            library_id: tv_lib_id,
            date_created: now,
            is_folder: true,
            is_synthetic: true,
            media_sources: json!([]),
            media_streams: json!([]),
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
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let series_pub = emby_db::repo::items::get_by_id(&pool, series_id)
        .await
        .unwrap()
        .unwrap()
        .public_id;

    let season_id = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            name: "Season 1".into(),
            sort_name: Some("season 1".into()),
            item_type: "Season".into(),
            library_id: tv_lib_id,
            parent_id: Some(series_id),
            series_id: Some(series_id),
            index_number: Some(1),
            date_created: now,
            is_folder: true,
            is_synthetic: true,
            media_sources: json!([]),
            media_streams: json!([]),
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
            extra_data: json!({ "SeriesName": format!("Policy Show {suffix}") }),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let insert_ep = |idx: i32, tags: Value| {
        let suffix = suffix.clone();
        emby_db::repo::items::MediaItemInsert {
            name: format!("Episode {idx}"),
            sort_name: Some(format!("episode {idx:02}")),
            item_type: "Episode".into(),
            library_id: tv_lib_id,
            parent_id: Some(season_id),
            series_id: Some(series_id),
            season_id: Some(season_id),
            index_number: Some(idx),
            parent_index_number: Some(1),
            date_created: now,
            path: Some(format!("/tmp/nu-policy-tv/S01E{idx:02}-{suffix}.mkv")),
            media_sources: json!([]),
            media_streams: json!([]),
            provider_ids: json!({}),
            image_tags: json!({}),
            backdrop_image_tags: json!([]),
            people: json!([]),
            genres: json!([]),
            studios: json!([]),
            tags,
            chapters: json!([]),
            external_urls: json!([]),
            remote_trailers: json!([]),
            locked_fields: json!([]),
            extra_data: json!({}),
            ..Default::default()
        }
    };

    let ep1_id = emby_db::repo::items::insert(&pool, &insert_ep(1, json!(["Family_Ok"])))
        .await
        .unwrap();
    let ep2_id = emby_db::repo::items::insert(&pool, &insert_ep(2, json!(["Adult_Only"])))
        .await
        .unwrap();
    let ep3_id = emby_db::repo::items::insert(&pool, &insert_ep(3, json!(["Family_Ok"])))
        .await
        .unwrap();

    let ep1_pub = emby_db::repo::items::get_by_id(&pool, ep1_id)
        .await
        .unwrap()
        .unwrap()
        .public_id;
    let ep3_pub = emby_db::repo::items::get_by_id(&pool, ep3_id)
        .await
        .unwrap()
        .unwrap()
        .public_id;

    // Both users finished Ep 1
    assert_eq!(
        app.post(&format!("/Users/{excl_user_id}/PlayedItems/{ep1_pub}"))
            .header("X-Emby-Token", &excl_token)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(
        app.post(&format!("/Users/{incl_user_id}/PlayedItems/{ep1_pub}"))
            .header("X-Emby-Token", &incl_token)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );

    // Exclusive user (blocks ADULT_ONLY) must skip Ep 2 and get Ep 3 in BOTH series and global NextUp
    let excl_series: Value = app
        .get(&format!(
            "/Shows/NextUp?UserId={excl_user_id}&SeriesId={series_pub}"
        ))
        .header("X-Emby-Token", &excl_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        excl_series["Items"][0]["Id"].as_str(),
        Some(ep3_pub.to_string().as_str()),
        "Series NextUp must exclude uppercase-configured BlockedTags (Ep 2) and pick Ep 3"
    );

    let excl_global: Value = app
        .get(&format!("/Shows/NextUp?UserId={excl_user_id}"))
        .header("X-Emby-Token", &excl_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let excl_global_ids: Vec<&str> = excl_global["Items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v["Id"].as_str())
        .collect();
    assert!(
        excl_global_ids.contains(&ep3_pub.to_string().as_str()),
        "Global NextUp must exclude uppercase BlockedTags and pick Ep 3, got {excl_global_ids:?}"
    );

    // Inclusive user (allows only FAMILY_OK) must match Ep 3 in BOTH series and global NextUp
    let incl_series: Value = app
        .get(&format!(
            "/Shows/NextUp?UserId={incl_user_id}&SeriesId={series_pub}"
        ))
        .header("X-Emby-Token", &incl_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        incl_series["Items"][0]["Id"].as_str(),
        Some(ep3_pub.to_string().as_str()),
        "Series NextUp inclusive mode with uppercase BlockedTags must return Ep 3"
    );

    let incl_global: Value = app
        .get(&format!("/Shows/NextUp?UserId={incl_user_id}"))
        .header("X-Emby-Token", &incl_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let incl_global_ids: Vec<&str> = incl_global["Items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v["Id"].as_str())
        .collect();
    assert!(
        incl_global_ids.contains(&ep3_pub.to_string().as_str()),
        "Global NextUp inclusive mode with uppercase BlockedTags must return Ep 3, got {incl_global_ids:?}"
    );

    // Cleanup
    for id in [ep1_id, ep2_id, ep3_id, season_id, series_id] {
        let _ = emby_db::repo::items::delete(&pool, id).await;
    }
    let _ = emby_db::repo::libraries::delete(&pool, tv_lib_id).await;
    let _ = emby_db::repo::users::delete(&pool, excl_user_id).await;
    let _ = emby_db::repo::users::delete(&pool, incl_user_id).await;
}

/// Contract 4: Parental-rating and tag-visibility policies must be enforced consistently
/// across `/Items/Counts`, `/Persons?IsFavorite=true`, `/Playlists/{id}/Items`,
/// and BoxSet visibility in `/Users/{id}/Items?IncludeItemTypes=BoxSet`.
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn parental_rating_and_tag_policies_enforced_across_counts_persons_playlists_and_boxsets() {
    let app = TestApp::spawn().await;
    let pool = test_pool().await;
    let suffix = Uuid::new_v4().simple().to_string();

    let restricted_name = format!("pol-rest-{suffix}");
    let lib_id = emby_db::repo::libraries::insert(
        &pool,
        &format!("Policy Scope Lib {suffix}"),
        "movies",
        &json!(["/tmp/policy-scope"]),
        &json!({}),
    )
    .await
    .unwrap();
    let lib_guid = lib_id.simple().to_string();

    let restricted_id = emby_db::repo::users::insert(
        &pool,
        &restricted_name,
        "",
        &json!({
            "IsAdministrator": false,
            "EnableAllFolders": false,
            "EnabledFolders": [lib_guid],
            "MaxParentalRating": 5,
            "BlockedTags": ["BlockedTag"]
        }),
        &json!({}),
    )
    .await
    .unwrap();
    let restricted_token = authenticate(&app, &restricted_name, &format!("rest-{suffix}")).await;

    let actor_safe = format!("Safe Actor {suffix}");
    let actor_blocked = format!("Blocked Actor {suffix}");
    let safe_key = format!("name:{}", actor_safe.to_lowercase());
    let blocked_key = format!("name:{}", actor_blocked.to_lowercase());

    let now = Utc::now();
    // Safe movie: official_rating PG (rating value <= 5), untagged
    let safe_movie_id = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            name: format!("Safe Film {suffix}"),
            sort_name: Some("safe film".into()),
            item_type: "Movie".into(),
            library_id: lib_id,
            date_created: now,
            official_rating: Some("PG".into()),
            path: Some(format!("/tmp/policy-scope/safe-{suffix}.mkv")),
            media_sources: json!([]),
            media_streams: json!([]),
            provider_ids: json!({}),
            image_tags: json!({}),
            backdrop_image_tags: json!([]),
            people: json!([{ "Name": actor_safe, "Id": safe_key, "Type": "Actor" }]),
            genres: json!([]),
            studios: json!([]),
            tags: json!(["SafeTag"]),
            chapters: json!([]),
            external_urls: json!([]),
            remote_trailers: json!([]),
            locked_fields: json!([]),
            extra_data: json!({}),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let safe_movie_pub = emby_db::repo::items::get_by_id(&pool, safe_movie_id)
        .await
        .unwrap()
        .unwrap()
        .public_id;

    // Blocked movie #1: blocked by tag
    let tag_blocked_id = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            name: format!("Tag Blocked Film {suffix}"),
            sort_name: Some("tag blocked film".into()),
            item_type: "Movie".into(),
            library_id: lib_id,
            date_created: now,
            official_rating: Some("PG".into()),
            path: Some(format!("/tmp/policy-scope/tag-blocked-{suffix}.mkv")),
            media_sources: json!([]),
            media_streams: json!([]),
            provider_ids: json!({}),
            image_tags: json!({}),
            backdrop_image_tags: json!([]),
            people: json!([{ "Name": actor_blocked, "Id": blocked_key, "Type": "Actor" }]),
            genres: json!([]),
            studios: json!([]),
            tags: json!(["BlockedTag"]),
            chapters: json!([]),
            external_urls: json!([]),
            remote_trailers: json!([]),
            locked_fields: json!([]),
            extra_data: json!({}),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    // Blocked movie #2: blocked by parental rating (R > 5)
    let rating_blocked_id = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            name: format!("Rating Blocked Film {suffix}"),
            sort_name: Some("rating blocked film".into()),
            item_type: "Movie".into(),
            library_id: lib_id,
            date_created: now,
            official_rating: Some("R".into()),
            path: Some(format!("/tmp/policy-scope/rating-blocked-{suffix}.mkv")),
            media_sources: json!([]),
            media_streams: json!([]),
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
            ..Default::default()
        },
    )
    .await
    .unwrap();

    emby_db::repo::items::refresh_library_item_counts(&pool, lib_id)
        .await
        .unwrap();

    // Ensure canonical people rows exist and mark BOTH actors favorite for restricted user
    emby_db::repo::people::upsert_stubs(
        &pool,
        &[
            emby_db::repo::people::PersonStub {
                identity_key: safe_key.clone(),
                name: actor_safe.clone(),
                provider_ids: json!({}),
                image_url: None,
            },
            emby_db::repo::people::PersonStub {
                identity_key: blocked_key.clone(),
                name: actor_blocked.clone(),
                provider_ids: json!({}),
                image_url: None,
            },
        ],
    )
    .await
    .unwrap();
    let safe_person = emby_db::repo::people::get_by_identity(&pool, &safe_key)
        .await
        .unwrap()
        .unwrap();
    let blocked_person = emby_db::repo::people::get_by_identity(&pool, &blocked_key)
        .await
        .unwrap()
        .unwrap();
    for pid in [safe_person.id, blocked_person.id] {
        sqlx::query(
            r#"INSERT INTO user_person_data (user_id, person_id, is_favorite)
               VALUES ($1, $2, TRUE)
               ON CONFLICT (user_id, person_id) DO UPDATE SET is_favorite = TRUE"#,
        )
        .bind(restricted_id)
        .bind(pid)
        .execute(&pool)
        .await
        .unwrap();
    }

    // Create a shared BoxSet containing ONLY blocked movies
    let blocked_col_name = format!("Blocked BoxSet {suffix}");
    let blocked_col_id = emby_db::repo::collections::insert_with_items(
        &pool,
        &blocked_col_name,
        None,
        &[tag_blocked_id, rating_blocked_id],
        false,
    )
    .await
    .unwrap();

    // Create a playlist owned by restricted user containing safe + both blocked movies
    let playlist_id = emby_db::repo::playlists::insert(
        &pool,
        &format!("Mixed Playlist {suffix}"),
        restricted_id,
        Some("Video"),
    )
    .await
    .unwrap();
    emby_db::repo::playlists::add_items(
        &pool,
        playlist_id,
        &[safe_movie_id, tag_blocked_id, rating_blocked_id],
    )
    .await
    .unwrap();
    let playlist_pub = emby_db::repo::playlists::get_by_id(&pool, playlist_id)
        .await
        .unwrap()
        .unwrap()
        .public_id;

    // 1. /Items/Counts must count only the 1 visible movie (not 3)
    let counts: Value = app
        .get(&format!("/Items/Counts?UserId={restricted_id}"))
        .header("X-Emby-Token", &restricted_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        counts["MovieCount"], 1,
        "/Items/Counts must enforce parental rating & tag policies (got {counts})"
    );

    // 2. /Persons?IsFavorite=true must include Safe Actor and exclude Blocked Actor
    let fav_persons: Value = app
        .get(&format!("/Persons?UserId={restricted_id}&IsFavorite=true"))
        .header("X-Emby-Token", &restricted_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let fav_names: Vec<&str> = fav_persons["Items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v["Name"].as_str())
        .collect();
    assert!(
        fav_names.contains(&actor_safe.as_str()),
        "Favorite persons must keep safe actor, got {fav_names:?}"
    );
    assert!(
        !fav_names.contains(&actor_blocked.as_str()),
        "Favorite persons must hide actors appearing solely in blocked titles, got {fav_names:?}"
    );

    // 3. /Playlists/{id}/Items must exclude blocked movies
    let playlist_items: Value = app
        .get(&format!(
            "/Playlists/{playlist_pub}/Items?UserId={restricted_id}"
        ))
        .header("X-Emby-Token", &restricted_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        playlist_items["TotalRecordCount"], 1,
        "Playlist items must exclude tag-blocked and rating-blocked entries (got {playlist_items})"
    );
    assert_eq!(
        playlist_items["Items"][0]["Id"].as_str(),
        Some(safe_movie_pub.to_string().as_str())
    );

    // 4. Browse hides fully blocked collections. Among visible collections,
    // only the viewer's own collection allows membership changes.
    let mut visible_collections = Vec::new();
    for (label, owner) in [("Shared", None), ("Owned", Some(restricted_id))] {
        let name = format!("{label} BoxSet {suffix}");
        let id = emby_db::repo::collections::insert_with_items(
            &pool,
            &name,
            owner,
            &[safe_movie_id],
            false,
        )
        .await
        .unwrap();
        visible_collections.push((id, name, owner.is_some()));
    }
    let boxsets: Value = app
        .get(&format!(
            "/Users/{restricted_id}/Items?IncludeItemTypes=BoxSet&Recursive=true&Fields=CanDelete"
        ))
        .header("X-Emby-Token", &restricted_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let boxset_names: Vec<&str> = boxsets["Items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v["Name"].as_str())
        .collect();
    assert!(
        !boxset_names.contains(&blocked_col_name.as_str()),
        "BoxSets whose members are all blocked must be hidden from restricted users, got {boxset_names:?}"
    );
    for (id, name, can_manage) in visible_collections {
        let entry = boxsets["Items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["Name"] == name)
            .expect("visible collection missing");
        assert_eq!(entry["CanDelete"], can_manage);
        let _ = emby_db::repo::collections::delete(&pool, id).await;
    }

    // Cleanup
    let _ = emby_db::repo::playlists::delete(&pool, playlist_id).await;
    let _ = emby_db::repo::collections::delete(&pool, blocked_col_id).await;
    for id in [safe_movie_id, tag_blocked_id, rating_blocked_id] {
        let _ = emby_db::repo::items::delete(&pool, id).await;
    }
    let _ = emby_db::repo::libraries::delete(&pool, lib_id).await;
    let _ = emby_db::repo::users::delete(&pool, restricted_id).await;
}

/// Contract 5: A non-admin who owns a private collection (`CanDelete: true`)
/// must be able to delete their own collection via `DELETE /Items/{id}`, while
/// remaining forbidden from deleting shared server collections or another
/// user's private collection.
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn private_collection_owner_can_delete_own_collection_but_not_shared_or_others() {
    let app = TestApp::spawn().await;
    let pool = test_pool().await;
    let suffix = Uuid::new_v4().simple().to_string();

    let owner_name = format!("col-owner-{suffix}");
    let other_name = format!("col-other-{suffix}");
    let owner_id = emby_db::repo::users::insert(
        &pool,
        &owner_name,
        "",
        &json!({ "IsAdministrator": false, "EnableAllFolders": true }),
        &json!({}),
    )
    .await
    .unwrap();
    let other_id = emby_db::repo::users::insert(
        &pool,
        &other_name,
        "",
        &json!({ "IsAdministrator": false, "EnableAllFolders": true }),
        &json!({}),
    )
    .await
    .unwrap();
    let owner_token = authenticate(&app, &owner_name, &format!("col-own-{suffix}")).await;

    let lib_id = emby_db::repo::libraries::insert(
        &pool,
        &format!("Col Delete Lib {suffix}"),
        "movies",
        &json!(["/tmp/col-del-lib"]),
        &json!({}),
    )
    .await
    .unwrap();
    let movie_id = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            name: format!("Col Film {suffix}"),
            sort_name: Some("col film".into()),
            item_type: "Movie".into(),
            library_id: lib_id,
            date_created: Utc::now(),
            path: Some(format!("/tmp/col-del-lib/movie-{suffix}.mkv")),
            media_sources: json!([]),
            media_streams: json!([]),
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
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let owned_col_id = emby_db::repo::collections::insert_with_items(
        &pool,
        &format!("Owned Col {suffix}"),
        Some(owner_id),
        &[movie_id],
        false,
    )
    .await
    .unwrap();
    let shared_col_id = emby_db::repo::collections::insert_with_items(
        &pool,
        &format!("Shared Col {suffix}"),
        None,
        &[movie_id],
        false,
    )
    .await
    .unwrap();
    let other_col_id = emby_db::repo::collections::insert_with_items(
        &pool,
        &format!("Other Col {suffix}"),
        Some(other_id),
        &[movie_id],
        false,
    )
    .await
    .unwrap();

    let owned_pub = emby_db::repo::collections::get_by_id(&pool, owned_col_id)
        .await
        .unwrap()
        .unwrap()
        .public_id;
    let shared_pub = emby_db::repo::collections::get_by_id(&pool, shared_col_id)
        .await
        .unwrap()
        .unwrap()
        .public_id;
    let other_pub = emby_db::repo::collections::get_by_id(&pool, other_col_id)
        .await
        .unwrap()
        .unwrap()
        .public_id;

    // 1. Owner cannot delete shared server collection -> 403
    let shared_del = app
        .delete(&format!("/Items/{shared_pub}"))
        .header("X-Emby-Token", &owner_token)
        .send()
        .await
        .unwrap();
    assert_eq!(shared_del.status(), 403);

    // 2. Owner cannot delete another user's private collection -> 403
    let other_del = app
        .delete(&format!("/Items/{other_pub}"))
        .header("X-Emby-Token", &owner_token)
        .send()
        .await
        .unwrap();
    assert_eq!(other_del.status(), 403);

    // 3. Owner CAN delete their own private collection -> 204
    let own_del = app
        .delete(&format!("/Items/{owned_pub}"))
        .header("X-Emby-Token", &owner_token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        own_del.status(),
        204,
        "Private collection owner (advertised CanDelete=true) must be able to delete their own collection"
    );
    assert!(
        emby_db::repo::collections::get_by_id(&pool, owned_col_id)
            .await
            .unwrap()
            .is_none(),
        "Owned private collection must be removed from DB after 204"
    );

    // Cleanup
    let _ = emby_db::repo::collections::delete(&pool, shared_col_id).await;
    let _ = emby_db::repo::collections::delete(&pool, other_col_id).await;
    let _ = emby_db::repo::items::delete(&pool, movie_id).await;
    let _ = emby_db::repo::libraries::delete(&pool, lib_id).await;
    let _ = emby_db::repo::users::delete(&pool, owner_id).await;
    let _ = emby_db::repo::users::delete(&pool, other_id).await;
}

/// Module 10 contract: MaxParentalRating and BlockedTags must be enforced
/// consistently across Person endpoints, TV folder counts/derived Played state,
/// and root library ChildCount (no cross-user cache leak).
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_module10_policy_scope_for_people_tv_counts_and_library_root_child_count() {
    let app = TestApp::spawn().await;
    let pool = test_pool().await;
    let suffix = Uuid::new_v4().simple().to_string();
    let now = Utc::now();

    let admin_name = format!("m10-admin-{suffix}");
    let restricted_name = format!("m10-restricted-{suffix}");
    let lib_id = emby_db::repo::libraries::insert(
        &pool,
        &format!("M10 Policy Lib {suffix}"),
        "movies",
        &json!([format!("/tmp/m10-policy-{suffix}")]),
        &json!({}),
    )
    .await
    .unwrap();
    let tv_lib_id = emby_db::repo::libraries::insert(
        &pool,
        &format!("M10 Policy TV {suffix}"),
        "tvshows",
        &json!([format!("/tmp/m10-policy-tv-{suffix}")]),
        &json!({}),
    )
    .await
    .unwrap();

    let admin_id = emby_db::repo::users::insert(
        &pool,
        &admin_name,
        "",
        &json!({
            "IsAdministrator": true,
            "EnableAllFolders": true
        }),
        &json!({}),
    )
    .await
    .unwrap();
    let restricted_id = emby_db::repo::users::insert(
        &pool,
        &restricted_name,
        "",
        &json!({
            "IsAdministrator": false,
            "EnableAllFolders": false,
            "EnabledFolders": [lib_id.simple().to_string(), tv_lib_id.simple().to_string()],
            "MaxParentalRating": 5,
            "BlockedTags": ["restricted-tag"]
        }),
        &json!({}),
    )
    .await
    .unwrap();

    let admin_token = authenticate(&app, &admin_name, &format!("dev-m10-adm-{suffix}")).await;
    let restricted_token =
        authenticate(&app, &restricted_name, &format!("dev-m10-rst-{suffix}")).await;

    let safe_actor_key = format!("tmdb-m10-safe-{suffix}");
    let blocked_actor_key = format!("tmdb-m10-blocked-{suffix}");
    let safe_actor_name = format!("M10SafeActor {suffix}");
    let blocked_actor_name = format!("M10BlockedActor {suffix}");

    // Safe movie (G) + Blocked movie (R + blocked tag)
    let safe_movie_id = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            name: format!("M10 Safe Movie {suffix}"),
            sort_name: Some("m10 safe movie".into()),
            item_type: "Movie".into(),
            library_id: lib_id,
            date_created: now,
            official_rating: Some("G".into()),
            path: Some(format!("/tmp/m10-policy-{suffix}/safe.mkv")),
            people: json!([{"Id": safe_actor_key, "Name": safe_actor_name, "Type": "Actor"}]),
            media_sources: json!([]),
            media_streams: json!([]),
            provider_ids: json!({}),
            image_tags: json!({}),
            backdrop_image_tags: json!([]),
            genres: json!([]),
            studios: json!([]),
            tags: json!([]),
            chapters: json!([]),
            external_urls: json!([]),
            remote_trailers: json!([]),
            locked_fields: json!([]),
            extra_data: json!({}),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let blocked_movie_id = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            name: format!("M10 Blocked Movie {suffix}"),
            sort_name: Some("m10 blocked movie".into()),
            item_type: "Movie".into(),
            library_id: lib_id,
            date_created: now,
            official_rating: Some("R".into()),
            path: Some(format!("/tmp/m10-policy-{suffix}/blocked.mkv")),
            people: json!([{"Id": blocked_actor_key, "Name": blocked_actor_name, "Type": "Actor"}]),
            tags: json!(["restricted-tag"]),
            media_sources: json!([]),
            media_streams: json!([]),
            provider_ids: json!({}),
            image_tags: json!({}),
            backdrop_image_tags: json!([]),
            genres: json!([]),
            studios: json!([]),
            chapters: json!([]),
            external_urls: json!([]),
            remote_trailers: json!([]),
            locked_fields: json!([]),
            extra_data: json!({}),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    emby_db::repo::people::upsert_stubs(
        &pool,
        &[
            emby_db::repo::people::PersonStub {
                identity_key: safe_actor_key.clone(),
                name: safe_actor_name.clone(),
                provider_ids: json!({}),
                image_url: None,
            },
            emby_db::repo::people::PersonStub {
                identity_key: blocked_actor_key.clone(),
                name: blocked_actor_name.clone(),
                provider_ids: json!({}),
                image_url: None,
            },
        ],
    )
    .await
    .unwrap();
    let blocked_person = emby_db::repo::people::get_by_identity(&pool, &blocked_actor_key)
        .await
        .unwrap()
        .unwrap();

    // Series with 1 safe watched episode (G) + 1 blocked unwatched episode (R)
    let series_id = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            name: format!("M10 Policy Series {suffix}"),
            sort_name: Some("m10 policy series".into()),
            item_type: "Series".into(),
            library_id: tv_lib_id,
            is_folder: true,
            date_created: now,
            official_rating: Some("G".into()),
            path: Some(format!("/tmp/m10-policy-tv-{suffix}/show")),
            media_sources: json!([]),
            media_streams: json!([]),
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
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let season_id = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            name: "Season 1".into(),
            sort_name: Some("season 01".into()),
            item_type: "Season".into(),
            library_id: tv_lib_id,
            parent_id: Some(series_id),
            series_id: Some(series_id),
            index_number: Some(1),
            is_folder: true,
            is_synthetic: true,
            date_created: now,
            media_sources: json!([]),
            media_streams: json!([]),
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
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let ep_safe = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            name: "Ep 1 Safe".into(),
            sort_name: Some("ep 01".into()),
            item_type: "Episode".into(),
            library_id: tv_lib_id,
            parent_id: Some(season_id),
            series_id: Some(series_id),
            season_id: Some(season_id),
            index_number: Some(1),
            parent_index_number: Some(1),
            official_rating: Some("G".into()),
            date_created: now,
            path: Some(format!("/tmp/m10-policy-tv-{suffix}/show/S01E01.mkv")),
            media_sources: json!([]),
            media_streams: json!([]),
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
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let ep_blocked = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            name: "Ep 2 Blocked".into(),
            sort_name: Some("ep 02".into()),
            item_type: "Episode".into(),
            library_id: tv_lib_id,
            parent_id: Some(season_id),
            series_id: Some(series_id),
            season_id: Some(season_id),
            index_number: Some(2),
            parent_index_number: Some(1),
            official_rating: Some("R".into()),
            tags: json!(["restricted-tag"]),
            date_created: now,
            path: Some(format!("/tmp/m10-policy-tv-{suffix}/show/S01E02.mkv")),
            media_sources: json!([]),
            media_streams: json!([]),
            provider_ids: json!({}),
            image_tags: json!({}),
            backdrop_image_tags: json!([]),
            people: json!([]),
            genres: json!([]),
            studios: json!([]),
            chapters: json!([]),
            external_urls: json!([]),
            remote_trailers: json!([]),
            locked_fields: json!([]),
            extra_data: json!({}),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    emby_db::repo::playstate::mark_played(&pool, restricted_id, ep_safe, now)
        .await
        .unwrap();

    // 1. Blocked-only actor must NOT leak via /Users/{uid}/Items?IncludeItemTypes=Person,
    //    /Items?Ids={blocked_public_id}, /Persons/{name}, or /Users/{uid}/Items/{blocked_public_id}
    let user_people: Value = app
        .get(&format!(
            "/Users/{restricted_id}/Items?Recursive=true&IncludeItemTypes=Person"
        ))
        .header("X-Emby-Token", &restricted_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let user_people_names: Vec<&str> = user_people["Items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v["Name"].as_str())
        .collect();
    assert!(user_people_names.contains(&safe_actor_name.as_str()));
    assert!(
        !user_people_names.contains(&blocked_actor_name.as_str()),
        "Blocked-only actor leaked into /Users/{{uid}}/Items?IncludeItemTypes=Person: {user_people_names:?}"
    );

    let by_id: Value = app
        .get(&format!("/Items?Ids={}", blocked_person.public_id))
        .header("X-Emby-Token", &restricted_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        by_id["Items"].as_array().unwrap().len(),
        0,
        "Blocked-only actor leaked via /Items?Ids={{public_id}}"
    );

    let by_name_resp = app
        .get(&format!(
            "/Persons/{}?UserId={restricted_id}",
            blocked_actor_name.replace(' ', "%20")
        ))
        .header("X-Emby-Token", &restricted_token)
        .send()
        .await
        .unwrap();
    assert_ne!(
        by_name_resp.status(),
        200,
        "Blocked-only actor must be rejected on /Persons/{{name}} (Emby returns 500 not-found)"
    );

    let item_detail_resp = app
        .get(&format!(
            "/Users/{restricted_id}/Items/{}",
            blocked_person.public_id
        ))
        .header("X-Emby-Token", &restricted_token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        item_detail_resp.status(),
        404,
        "Blocked-only actor must return 404 on /Users/{{uid}}/Items/{{person_id}}"
    );

    // 2. Series TV folder counts & derived Played filter must exclude blocked episodes
    let series_list: Value = app
        .get(&format!(
            "/Users/{restricted_id}/Items?Recursive=true&IncludeItemTypes=Series&IsPlayed=true&Fields=RecursiveItemCount"
        ))
        .header("X-Emby-Token", &restricted_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let series_items = series_list["Items"].as_array().unwrap();
    assert_eq!(
        series_items.len(),
        1,
        "Series with all VISIBLE episodes played must match IsPlayed=true (got {series_list})"
    );
    assert_eq!(
        series_items[0]["RecursiveItemCount"], 1,
        "Series RecursiveItemCount must exclude blocked episodes"
    );
    assert_eq!(
        series_items[0]["UserData"]["UnplayedItemCount"], 0,
        "Series UnplayedItemCount must exclude blocked episodes"
    );
    assert_eq!(
        series_items[0]["UserData"]["Played"], true,
        "Series Played must derive from visible episodes only"
    );

    // 3. Library root ChildCount: warm cache as admin (2 movies), then verify restricted user sees 1
    let admin_lib: Value = app
        .get(&format!("/Users/{admin_id}/Items/{lib_id}"))
        .header("X-Emby-Token", &admin_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(admin_lib["ChildCount"], 2);

    let restricted_lib: Value = app
        .get(&format!("/Users/{restricted_id}/Items/{lib_id}"))
        .header("X-Emby-Token", &restricted_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        restricted_lib["ChildCount"], 1,
        "Restricted user's library ChildCount must exclude blocked movies and never reuse admin's cached count"
    );

    // Cleanup
    for id in [
        ep_safe,
        ep_blocked,
        season_id,
        series_id,
        safe_movie_id,
        blocked_movie_id,
    ] {
        let _ = emby_db::repo::items::delete(&pool, id).await;
    }
    let _ = emby_db::repo::libraries::delete(&pool, lib_id).await;
    let _ = emby_db::repo::libraries::delete(&pool, tv_lib_id).await;
    let _ = emby_db::repo::users::delete(&pool, admin_id).await;
    let _ = emby_db::repo::users::delete(&pool, restricted_id).await;
}
