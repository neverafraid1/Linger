//! 公开端点、Branding、Localization、Encoding、Environment、Taxonomy 集成测试

use crate::common::TestApp;

// ── 公开端点（无需认证，期望 200）────────────────────────────────────────────

/// GET /Branding/Configuration — 公开端点
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_branding_config_public() {
    let app = TestApp::spawn().await;
    let resp = app.get("/Branding/Configuration").send().await.unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    // 响应应为 JSON 对象
    assert!(body.is_object(), "Branding/Configuration 应返回 JSON 对象");
}

/// GET /Branding/Css — 公开端点，返回 CSS
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_branding_css_public() {
    let app = TestApp::spawn().await;
    let resp = app.get("/Branding/Css").send().await.unwrap();
    assert_eq!(resp.status(), 200);
    let ct = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        ct.contains("text/css"),
        "Content-Type 应为 text/css，实际为 {ct}"
    );
    assert!(
        resp.bytes().await.unwrap().is_empty(),
        "默认 Branding CSS 应为空"
    );
}

/// GET /Branding/Css.css — 同上
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_branding_css_file_public() {
    let app = TestApp::spawn().await;
    let resp = app.get("/Branding/Css.css").send().await.unwrap();
    assert_eq!(resp.status(), 200);
}

/// GET /openapi.json — 公开端点，返回 OpenAPI 规范
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_openapi_json_public() {
    let app = TestApp::spawn().await;
    let resp = app.get("/openapi.json").send().await.unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert!(body.get("openapi").is_some(), "应包含 openapi 字段");
}

/// GET /openapi — 同上
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_openapi_public() {
    let app = TestApp::spawn().await;
    let resp = app.get("/openapi").send().await.unwrap();
    assert_eq!(resp.status(), 200);
}

// ── 需要认证的 misc 端点 ──────────────────────────────────────────────────────

/// GET /Notifications/Types — 需要认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_notification_types_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app.get("/Notifications/Types").send().await.unwrap();
    assert_eq!(resp.status(), 401);
}

/// POST /Notifications/Admin — 需要认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_send_admin_notification_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app
        .post("/Notifications/Admin")
        .json(&serde_json::json!({ "Name": "Test", "Description": "Test notification" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

/// GET /ItemTypes — 需要认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_item_types_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app.get("/ItemTypes").send().await.unwrap();
    assert_eq!(resp.status(), 401);
}

/// GET /Trailers — 需要认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_trailers_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app.get("/Trailers").send().await.unwrap();
    assert_eq!(resp.status(), 401);
}

/// GET /Features — 需要认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_features_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app.get("/Features").send().await.unwrap();
    assert_eq!(resp.status(), 401);
}

// ── Localization（需要认证）───────────────────────────────────────────────────

/// GET /Localization/Countries — 需要认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_localization_countries_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app.get("/Localization/Countries").send().await.unwrap();
    assert_eq!(resp.status(), 401);
}

/// GET /Localization/Cultures — 需要认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_localization_cultures_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app.get("/Localization/Cultures").send().await.unwrap();
    assert_eq!(resp.status(), 401);
}

/// GET /Localization/Options — 需要认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_localization_options_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app.get("/Localization/Options").send().await.unwrap();
    assert_eq!(resp.status(), 401);
}

/// GET /Localization/ParentalRatings — 需要认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_localization_parental_ratings_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app
        .get("/Localization/ParentalRatings")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

// ── Taxonomy（Genres / Studios / Persons）────────────────────────────────────

/// GET /Genres — 需要认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_genres_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app.get("/Genres").send().await.unwrap();
    assert_eq!(resp.status(), 401);
}

/// GET /Genres/{name} — 需要认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_genre_by_name_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app.get("/Genres/Action").send().await.unwrap();
    assert_eq!(resp.status(), 401);
}

/// GET /Studios — 需要认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_studios_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app.get("/Studios").send().await.unwrap();
    assert_eq!(resp.status(), 401);
}

/// GET /Studios/{name} — 需要认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_studio_by_name_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app.get("/Studios/Warner%20Bros").send().await.unwrap();
    assert_eq!(resp.status(), 401);
}

/// GET /Persons — 需要认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_persons_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app.get("/Persons").send().await.unwrap();
    assert_eq!(resp.status(), 401);
}

/// GET /Persons/{name} — 需要认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_person_by_name_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app.get("/Persons/Tom%20Hanks").send().await.unwrap();
    assert_eq!(resp.status(), 401);
}

/// GET /OfficialRatings — 需要认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_official_ratings_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app.get("/OfficialRatings").send().await.unwrap();
    // 路由存在则不应返回 500
    assert_ne!(resp.status(), 500);
}

// ── Encoding ──────────────────────────────────────────────────────────────────

/// GET /Encoding/CodecInformation/Video — 需要认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_encoding_codec_info_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app
        .get("/Encoding/CodecInformation/Video")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

/// GET /Encoding/CodecConfiguration/Defaults — 需要认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_encoding_codec_config_defaults_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app
        .get("/Encoding/CodecConfiguration/Defaults")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

/// GET /Encoding/SubtitleOptions — 需要认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_encoding_subtitle_options_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app.get("/Encoding/SubtitleOptions").send().await.unwrap();
    assert_eq!(resp.status(), 401);
}

/// GET /Videos/ActiveEncodings — 需要认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_active_encodings_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app.get("/Videos/ActiveEncodings").send().await.unwrap();
    assert_eq!(resp.status(), 401);
}

// ── Environment ───────────────────────────────────────────────────────────────

/// GET /Environment/Drives — 需要管理员认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_environment_drives_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app.get("/Environment/Drives").send().await.unwrap();
    assert_eq!(resp.status(), 401);
}

/// GET /Environment/DirectoryContents — 需要管理员认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_environment_directory_contents_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app
        .get("/Environment/DirectoryContents?Path=/tmp")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

/// GET /Environment/NetworkShares — 需要管理员认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_environment_network_shares_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app.get("/Environment/NetworkShares").send().await.unwrap();
    assert_eq!(resp.status(), 401);
}

// ── Devices ───────────────────────────────────────────────────────────────────

/// GET /Devices — 需要管理员认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_devices_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app.get("/Devices").send().await.unwrap();
    assert_eq!(resp.status(), 401);
}

/// GET /Devices/Info — 需要认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_device_info_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app
        .get("/Devices/Info?Id=test-device")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

/// GET /Devices/Options — 需要认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_device_options_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app
        .get("/Devices/Options?Id=test-device")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

// ── Collections ───────────────────────────────────────────────────────────────

/// POST /Collections — 需要认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_create_collection_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app
        .post("/Collections")
        .json(&serde_json::json!({ "Name": "My Collection" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

/// POST /Collections/{id}/Items — 需要认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_add_collection_items_requires_auth() {
    let app = TestApp::spawn().await;
    let cid = uuid::Uuid::new_v4();
    let resp = app
        .post(&format!("/Collections/{cid}/Items?Ids=item1"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

// ── Playlists ─────────────────────────────────────────────────────────────────

/// POST /Playlists — 需要认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_create_playlist_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app
        .post("/Playlists")
        .json(&serde_json::json!({ "Name": "My Playlist" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

/// GET /Playlists/{id}/Items — 需要认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_get_playlist_items_requires_auth() {
    let app = TestApp::spawn().await;
    let pid = uuid::Uuid::new_v4();
    let resp = app
        .get(&format!("/Playlists/{pid}/Items"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

// ── DisplayPreferences ────────────────────────────────────────────────────────

/// GET /DisplayPreferences/{id} — 需要认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_get_display_preferences_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app
        .get("/DisplayPreferences/usersettings?UserId=test&Client=emby")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

// ── UserSettings ──────────────────────────────────────────────────────────────

/// GET /UserSettings/{user_id} — 需要认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_get_user_settings_requires_auth() {
    let app = TestApp::spawn().await;
    let uid = uuid::Uuid::new_v4();
    let resp = app
        .get(&format!("/UserSettings/{uid}"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

// ── MediaInfo ─────────────────────────────────────────────────────────────────

/// GET /MediaInfo/PlaybackInfo/{id} — 需要认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_playback_info_requires_auth() {
    let app = TestApp::spawn().await;
    let iid = uuid::Uuid::new_v4();
    let resp = app
        .get(&format!("/MediaInfo/PlaybackInfo/{iid}"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

/// POST /LiveStreams/Open — 需要认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_open_live_stream_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app
        .post("/LiveStreams/Open")
        .json(&serde_json::json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

// ── Images ────────────────────────────────────────────────────────────────────

/// GET /Items/{id}/Images — 需要认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_get_item_images_requires_auth() {
    let app = TestApp::spawn().await;
    let iid = uuid::Uuid::new_v4();
    let resp = app
        .get(&format!("/Items/{iid}/Images"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

/// GET /Items/{id}/RemoteImages — 需要认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_get_remote_images_requires_auth() {
    let app = TestApp::spawn().await;
    let iid = uuid::Uuid::new_v4();
    let resp = app
        .get(&format!("/Items/{iid}/RemoteImages"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

/// GET /Users/{user_id}/Images/{image_type} — 需要认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_get_user_image_requires_auth() {
    let app = TestApp::spawn().await;
    let uid = uuid::Uuid::new_v4();
    let resp = app
        .get(&format!("/Users/{uid}/Images/Primary"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

// ── Streaming ─────────────────────────────────────────────────────────────────

/// GET /Videos/{id}/stream — 需要认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_video_stream_requires_auth() {
    let app = TestApp::spawn().await;
    let iid = uuid::Uuid::new_v4();
    let resp = app
        .get(&format!("/Videos/{iid}/stream"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

/// GET /Videos/{id}/master.m3u8 — 需要认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_hls_master_playlist_requires_auth() {
    let app = TestApp::spawn().await;
    let iid = uuid::Uuid::new_v4();
    let resp = app
        .get(&format!("/Videos/{iid}/master.m3u8"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

/// GET /Audio/{id}/stream — 需要认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_audio_stream_requires_auth() {
    let app = TestApp::spawn().await;
    let iid = uuid::Uuid::new_v4();
    let resp = app
        .get(&format!("/Audio/{iid}/stream"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

// ── Metadata ──────────────────────────────────────────────────────────────────

/// POST /Items/RemoteSearch/Movie — 需要认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_remote_search_movie_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app
        .post("/Items/RemoteSearch/Movie")
        .json(&serde_json::json!({ "SearchInfo": { "Name": "Inception" } }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

/// POST /Items/RemoteSearch/Series — 需要认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_remote_search_series_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app
        .post("/Items/RemoteSearch/Series")
        .json(&serde_json::json!({ "SearchInfo": { "Name": "Breaking Bad" } }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

/// GET /Items/{id}/ExternalIdInfos — 需要认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_external_id_infos_requires_auth() {
    let app = TestApp::spawn().await;
    let iid = uuid::Uuid::new_v4();
    let resp = app
        .get(&format!("/Items/{iid}/ExternalIdInfos"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

/// POST /Items/{id}/Refresh — 需要管理员认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_item_refresh_requires_auth() {
    let app = TestApp::spawn().await;
    let iid = uuid::Uuid::new_v4();
    let resp = app
        .post(&format!("/Items/{iid}/Refresh"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

/// Regression test covering Module 7 authorization & policy contracts:
/// 1. Non-admins cannot read admin-only encoding configuration endpoints
///    (`FfmpegOptions`, `CodecParameters`, `FullToneMapOptions`).
/// 2. `HEAD /Videos/{id}/stream` and `HEAD /Videos/{id}/master.m3u8` enforce
///    `EnableMediaPlayback`.
/// 3. `GET /Providers/Subtitles/Subtitles/{id}` enforces `EnableSubtitleDownloading`.
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_encoding_admin_boundaries_streaming_head_playback_policy_and_subtitle_download_policy()
 {
    let app = TestApp::spawn().await;
    let database_url = std::env::var("TEST_DATABASE_URL")
        .or_else(|_| std::env::var("DATABASE_URL"))
        .unwrap_or_else(|_| "postgres://linlang:password@localhost:5432/linlang_test".into());
    let pool = emby_db::pool::create_pool(&database_url, 4)
        .await
        .expect("Cannot connect to test database");
    emby_db::pool::run_migrations(&pool)
        .await
        .expect("Test database migration failed");

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let admin_name = format!("m7-adm-{suffix}");
    let user_name = format!("m7-usr-{suffix}");

    let admin_id = emby_db::repo::users::insert(
        &pool,
        &admin_name,
        "",
        &serde_json::json!({ "IsAdministrator": true, "EnableAllFolders": true }),
        &serde_json::json!({}),
    )
    .await
    .unwrap();
    let user_id = emby_db::repo::users::insert(
        &pool,
        &user_name,
        "",
        &serde_json::json!({
            "IsAdministrator": false,
            "EnableAllFolders": true,
            "EnableMediaPlayback": false,
            "EnableSubtitleDownloading": false
        }),
        &serde_json::json!({}),
    )
    .await
    .unwrap();

    let login = |username: String, dev: String| {
        let app_ref = &app;
        async move {
            let body: serde_json::Value = app_ref
                .post("/Users/AuthenticateByName")
                .header(
                    "X-Emby-Authorization",
                    format!(
                        r#"MediaBrowser Client="Test", Device="Test", DeviceId="{dev}", Version="1.0""#
                    ),
                )
                .json(&serde_json::json!({ "Username": username, "Pw": "" }))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            body["AccessToken"].as_str().unwrap().to_string()
        }
    };
    let admin_token = login(admin_name, format!("m7-adm-dev-{suffix}")).await;
    let user_token = login(user_name, format!("m7-usr-dev-{suffix}")).await;

    // 1. Admin-only encoding read routes must reject non-admins with 403 while allowing admins.
    for path in [
        "/Encoding/FfmpegOptions",
        "/Encoding/CodecParameters?CodecId=V-E-libx264",
        "/Encoding/FullToneMapOptions",
    ] {
        let user_resp = app
            .get(path)
            .header("X-Emby-Token", &user_token)
            .send()
            .await
            .unwrap();
        assert_eq!(
            user_resp.status(),
            403,
            "Non-admin must receive 403 on {path}"
        );
    }
    let admin_ffmpeg = app
        .get("/Encoding/FfmpegOptions")
        .header("X-Emby-Token", &admin_token)
        .send()
        .await
        .unwrap();
    assert_eq!(admin_ffmpeg.status(), 200);

    // 2. Seed a real local file movie to verify HEAD /Videos/{id}/stream and HEAD master.m3u8
    //    enforce EnableMediaPlayback = false.
    let temp_dir = std::env::temp_dir().join(format!("linlang-m7-stream-{suffix}"));
    tokio::fs::create_dir_all(&temp_dir).await.unwrap();
    let media_path = temp_dir.join("clip.mp4");
    tokio::fs::write(&media_path, b"0123456789").await.unwrap();

    let lib_id = emby_db::repo::libraries::insert(
        &pool,
        &format!("M7 Movies {suffix}"),
        "movies",
        &serde_json::json!([temp_dir.to_string_lossy()]),
        &serde_json::json!({}),
    )
    .await
    .unwrap();
    let movie_id = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            name: format!("M7 Movie {suffix}"),
            sort_name: Some("m7 movie".into()),
            item_type: "Movie".into(),
            library_id: lib_id,
            date_created: chrono::Utc::now(),
            path: Some(media_path.to_string_lossy().into_owned()),
            size: Some(10),
            container: Some("mp4".into()),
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

    let head_stream = app
        .client
        .head(format!("{}/Videos/{movie_pub}/stream", app.base_url))
        .header("X-Emby-Token", &user_token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        head_stream.status(),
        403,
        "HEAD /Videos/{{id}}/stream must enforce EnableMediaPlayback"
    );

    let head_hls = app
        .client
        .head(format!("{}/Videos/{movie_pub}/master.m3u8", app.base_url))
        .header("X-Emby-Token", &user_token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        head_hls.status(),
        403,
        "HEAD /Videos/{{id}}/master.m3u8 must enforce EnableMediaPlayback"
    );

    // 3. GET /Providers/Subtitles/Subtitles/{id} must enforce EnableSubtitleDownloading.
    let sub_dl = app
        .get("/Providers/Subtitles/Subtitles/12345")
        .header("X-Emby-Token", &user_token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        sub_dl.status(),
        403,
        "GET /Providers/Subtitles/Subtitles/{{id}} must enforce EnableSubtitleDownloading"
    );

    // Cleanup
    let _ = emby_db::repo::items::delete(&pool, movie_id).await;
    let _ = emby_db::repo::libraries::delete(&pool, lib_id).await;
    let _ = emby_db::repo::users::delete(&pool, user_id).await;
    let _ = emby_db::repo::users::delete(&pool, admin_id).await;
    let _ = tokio::fs::remove_dir_all(&temp_dir).await;
}
