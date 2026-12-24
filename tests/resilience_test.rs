//! Resilience and end-to-end compatibility integration tests:
//! - Targeted gzip compression for large JSON API responses
//! - `.strm` `-mediainfo.json` sidecar loading during `PlaybackInfo` without remote probing

use reqwest::header::{ACCEPT_ENCODING, CONTENT_ENCODING};
use serde_json::json;

use crate::common::{TestApp, test_pool};

#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn segmented_subtitle_playlist_serves_its_urls_and_rejects_missing_segments() {
    use crate::common::{empty_media_insert, insert_test_library};

    let app = TestApp::spawn().await;
    let pool = test_pool().await;
    let name = format!("hls-subs-{}", uuid::Uuid::new_v4().simple());
    let (_, token, _) = app.create_and_login_user(&pool, &name, false).await;
    let library = insert_test_library(&pool, &name, "movies").await;
    let dir = std::env::temp_dir().join(&name);
    tokio::fs::create_dir_all(&dir).await.unwrap();
    let file = dir.join("movie.srt");
    tokio::fs::write(
        &file,
        "1\n00:00:01,000 --> 00:00:02,000\nFirst\n\n2\n00:00:06,000 --> 00:00:07,000\nSecond\n",
    )
    .await
    .unwrap();
    let mut movie = empty_media_insert(name, "Movie", library);
    movie.path = Some(dir.join("movie.mkv").to_string_lossy().into_owned());
    movie.run_time_ticks = Some(125_000_000);
    movie.media_streams = json!([
        {"Index":0, "Type":"Video", "Codec":"h264"},
        {"Index":3, "Type":"Subtitle", "Codec":"subrip", "IsExternal":true, "Path":file}
    ]);
    let id = emby_db::repo::items::insert(&pool, &movie).await.unwrap();
    let base = format!("/Videos/{id}");
    let playlist_url = format!(
        "{base}/subtitles.m3u8?MediaSourceId=mediasource_{id}&CurrentSubtitleStreamIndex=3&SubtitleSegmentLength=6&ManifestSubtitles=vtt"
    );
    let manifest = app
        .get(&playlist_url)
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap();
    assert_eq!(manifest.status(), 200);
    let manifest = manifest.text().await.unwrap();
    let urls: Vec<_> = manifest
        .lines()
        .filter(|line| !line.starts_with('#'))
        .map(|line| format!("{base}/{line}"))
        .collect();
    assert_eq!(urls.len(), 3);
    let head = app
        .client
        .head(format!("{}{}", app.base_url, urls[0]))
        .send()
        .await
        .unwrap();
    assert_eq!(head.status(), 200);
    assert_eq!(head.headers()["content-type"], "text/vtt; charset=utf-8");
    assert!(head.bytes().await.unwrap().is_empty());
    for (index, url) in urls.iter().enumerate() {
        assert!(url.contains("VttTimestampMap=0&"));
        let segment = app.get(url).send().await.unwrap();
        assert_eq!(segment.status(), 200);
        assert_eq!(segment.headers()["content-type"], "text/vtt; charset=utf-8");
        let text = segment.text().await.unwrap();
        assert!(text.starts_with("WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:0,LOCAL:00:00:00.000\n\n"));
        assert_eq!(text.contains("First"), index == 0);
        assert_eq!(text.contains("Second"), index == 1);
    }
    for (extra, pts) in [("", 540_000), ("&VttTimestampMap=112500", 112_500)] {
        let response = app
            .get(&format!("{playlist_url}&StartTimeTicks=60000000{extra}"))
            .header("X-Emby-Token", &token)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let manifest = response.text().await.unwrap();
        assert_eq!(manifest.matches("#EXTINF:").count(), 2);
        let first = manifest
            .lines()
            .find(|url| url.starts_with("hls1/"))
            .unwrap();
        assert!(first.contains(&format!("VttTimestampMap={pts}&StartTimeTicks=60000000")));
        let segment = app.get(&format!("{base}/{first}")).send().await.unwrap();
        assert_eq!(segment.status(), 200);
        let text = segment.text().await.unwrap();
        assert!(text.starts_with(&format!(
            "WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:{pts},LOCAL:00:00:06.000\n\n"
        )));
        assert!(!text.contains("First"));
        assert!(text.contains("00:00:06.000 --> 00:00:07.000\nSecond"));
    }
    let beyond_end = urls[0].replace("/0.vtt?", "/3.vtt?");
    assert_eq!(app.get(&beyond_end).send().await.unwrap().status(), 404);
    let missing = urls[0].replace(
        "CurrentSubtitleStreamIndex=3",
        "CurrentSubtitleStreamIndex=7",
    );
    assert_eq!(app.get(&missing).send().await.unwrap().status(), 404);
    let unsupported = app
        .get(&format!("{base}/mediasource_{id}/Subtitles/3/Stream.ttml"))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap();
    assert_eq!(unsupported.status(), 400);
    tokio::fs::remove_dir_all(dir).await.unwrap();
    assert_eq!(app.get(&urls[0]).send().await.unwrap().status(), 404);
}

#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn http_gzip_compresses_large_json_and_skips_small_responses() {
    let app = TestApp::spawn().await;

    // 1. Large JSON response (/openapi.json) must be gzip-compressed when requested.
    let plain_resp = app.get("/openapi.json").send().await.unwrap();
    assert_eq!(plain_resp.status(), 200);
    assert!(plain_resp.headers().get(CONTENT_ENCODING).is_none());
    let plain_bytes = plain_resp.bytes().await.unwrap();
    assert!(plain_bytes.len() > 10_000);

    let gzip_resp = app
        .get("/openapi.json")
        .header(ACCEPT_ENCODING, "gzip")
        .send()
        .await
        .unwrap();
    assert_eq!(gzip_resp.status(), 200);
    assert_eq!(
        gzip_resp
            .headers()
            .get(CONTENT_ENCODING)
            .and_then(|v| v.to_str().ok()),
        Some("gzip")
    );
    let gzip_bytes = gzip_resp.bytes().await.unwrap();
    assert!(gzip_bytes.len() >= 2 && gzip_bytes[0] == 0x1f && gzip_bytes[1] == 0x8b);
    assert!(
        gzip_bytes.len() * 3 < plain_bytes.len(),
        "expected >3x gzip compression on OpenAPI JSON ({} vs {})",
        gzip_bytes.len(),
        plain_bytes.len()
    );

    // 2. Tiny JSON response (< 512 bytes) must not waste CPU on gzip compression.
    let small_resp = app
        .get("/System/Info/Public")
        .header(ACCEPT_ENCODING, "gzip")
        .send()
        .await
        .unwrap();
    assert_eq!(small_resp.status(), 200);
    let small_encoding = small_resp.headers().get(CONTENT_ENCODING).cloned();
    let small_bytes = small_resp.bytes().await.unwrap();
    if small_bytes.len() < 512 {
        assert!(
            small_encoding.is_none(),
            "tiny JSON payload ({} bytes) should not be gzip-compressed",
            small_bytes.len()
        );
    }
}

#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn strm_playback_info_uses_mediainfo_sidecar_without_remote_probe() {
    let app = TestApp::spawn().await;
    let pool = test_pool().await;

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let temp_dir = std::env::temp_dir().join(format!("linlang-strm-playback-{suffix}"));
    std::fs::create_dir_all(&temp_dir).unwrap();

    // Point the STRM file at an unreachable local port so any attempted remote
    // ffprobe would fail immediately.
    let unreachable_url = "https://127.0.0.1:1/unreachable-movie.mkv";
    let strm_path = temp_dir.join("Sidecar Movie (2025).strm");
    let sidecar_path = temp_dir.join("Sidecar Movie (2025)-mediainfo.json");
    std::fs::write(&strm_path, unreachable_url).unwrap();
    std::fs::write(
        &sidecar_path,
        r#"{
            "MediaSources": [{
                "Container": "mkv",
                "Size": 4294967296,
                "Bitrate": 16000000,
                "RunTimeTicks": 54000000000,
                "MediaStreams": [
                    { "Index": 0, "Type": "Video", "Codec": "hevc", "Width": 3840, "Height": 2160 },
                    { "Index": 1, "Type": "Audio", "Codec": "eac3", "Channels": 6, "Language": "chi" }
                ]
            }]
        }"#,
    )
    .unwrap();

    let user_id = emby_db::repo::users::insert(
        &pool,
        &format!("strm-user-{suffix}"),
        "",
        &json!({ "IsAdministrator": true, "EnableAllFolders": true }),
        &json!({}),
    )
    .await
    .unwrap();
    let session_id = format!("strm-sess-{suffix}");
    let token = format!("strm-tok-{suffix}");
    emby_db::repo::sessions::upsert_with_access_token(
        &pool,
        &session_id,
        Some(user_id),
        &format!("dev-{suffix}"),
        Some("LinlangTest"),
        Some("TestDevice"),
        Some("1.0"),
        Some("127.0.0.1"),
        None,
        &json!({}),
        &token,
    )
    .await
    .unwrap();

    let library_id = emby_db::repo::libraries::insert(
        &pool,
        &format!("strm-lib-{suffix}"),
        "movies",
        &json!([temp_dir.to_string_lossy()]),
        &json!({}),
    )
    .await
    .unwrap();

    let item_id = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            name: "Sidecar Movie".into(),
            original_title: None,
            sort_name: Some("sidecar movie".into()),
            item_type: "Movie".into(),
            parent_id: None,
            series_id: None,
            season_id: None,
            index_number: None,
            parent_index_number: None,
            production_year: Some(2025),
            community_rating: None,
            official_rating: None,
            date_created: chrono::Utc::now(),
            date_modified: None,
            premiere_date: None,
            end_date: None,
            run_time_ticks: None,
            is_folder: false,
            is_synthetic: false,
            path: Some(strm_path.to_string_lossy().into_owned()),
            source_group: None,
            library_id,
            overview: None,
            tagline: None,
            video_codec: None,
            audio_codec: None,
            width: None,
            height: None,
            average_frame_rate: None,
            container: Some("strm".into()),
            size: Some(0),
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
            extra_data: json!({ "StrmTarget": unreachable_url }),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let resp = app
        .post(&format!("/Items/{item_id}/PlaybackInfo?UserId={user_id}"))
        .header("X-Emby-Token", &token)
        .json(&json!({
            "UserId": user_id.to_string(),
            "EnableDirectPlay": true,
            "EnableDirectStream": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    let source = &body["MediaSources"][0];
    assert_eq!(source["RunTimeTicks"], json!(54_000_000_000_i64));
    assert_eq!(source["Size"], json!(4_294_967_296_i64));
    assert_eq!(source["MediaStreams"][0]["Codec"], json!("hevc"));
    assert_eq!(source["MediaStreams"][0]["Width"], json!(3840));
    assert_eq!(source["MediaStreams"][1]["Codec"], json!("eac3"));

    // Verify the sidecar metadata was also persisted into PostgreSQL.
    let persisted = emby_db::repo::items::get_by_id(&pool, item_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(persisted.video_codec.as_deref(), Some("hevc"));
    assert_eq!(persisted.audio_codec.as_deref(), Some("eac3"));
    assert_eq!(persisted.width, Some(3840));
    assert_eq!(persisted.run_time_ticks, Some(54_000_000_000));

    emby_db::repo::libraries::delete(&pool, library_id)
        .await
        .unwrap();
    emby_db::repo::users::delete(&pool, user_id).await.unwrap();
    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn emby_compat_case_insensitive_routes_trailing_slash_websocket_and_unprojected_people() {
    let app = TestApp::spawn().await;
    let pool = test_pool().await;

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let username = format!("compat-user-{suffix}");

    let user_id = emby_db::repo::users::insert(
        &pool,
        &username,
        "",
        &json!({ "IsAdministrator": true, "EnableAllFolders": true }),
        &json!({}),
    )
    .await
    .unwrap();

    // 1. Case-insensitive POST /Users/authenticatebyname (real clients send lowercase)
    let auth_resp = app
        .post("/Users/authenticatebyname")
        .header(
            "X-Emby-Authorization",
            r#"MediaBrowser Client="CompatTest", Device="Test", DeviceId="compat-dev", Version="1.0""#,
        )
        .json(&json!({
            "Username": username,
            "Pw": "",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        auth_resp.status(),
        200,
        "POST /Users/authenticatebyname must match AuthenticateByName"
    );
    let auth_body: serde_json::Value = auth_resp.json().await.unwrap();
    let token = auth_body["AccessToken"]
        .as_str()
        .expect("AccessToken should be returned")
        .to_string();

    // Also verify /emby/users/authenticatebyname/ with trailing slash returns 401 on unknown user (not 404/500)
    let bad_auth = app
        .post("/emby/users/authenticatebyname/")
        .json(&json!({ "Username": format!("missing-{suffix}"), "Pw": "wrong" }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_auth.status(), 401);

    // 2. /embywebsocket and /EmbyWebSocket/ route aliases (plain HTTP GET hits WS extractor -> 400/426, never 404)
    for ws_path in [
        format!("/embywebsocket?api_key={token}&deviceId=compat-dev"),
        format!("/emby/EmbyWebSocket/?api_key={token}&deviceId=compat-dev"),
    ] {
        let ws_resp = app.get(&ws_path).send().await.unwrap();
        assert_ne!(
            ws_resp.status(),
            404,
            "{ws_path} must route to WebSocket handler instead of 404"
        );
        assert_ne!(
            ws_resp.status(),
            401,
            "{ws_path} with valid api_key must authenticate"
        );
    }

    // 3. Create an item with unprojected People JSONB (no `PublicId`) and verify:
    //    - Case-insensitive + trailing-slash GET `/EMBY/users/{uid}/items/{id}/` works
    //    - `People[0].Id` is always a non-null, non-empty, non-numeric String
    //    - Posterizarr-style lowercase + trailing-slash image route `/emby/items/{id}/images/Primary/`
    //      reaches the image handler (returns image 404 from image handler, NOT route-miss 404, and POST works)
    let library_id = emby_db::repo::libraries::insert(
        &pool,
        &format!("compat-lib-{suffix}"),
        "tvshows",
        &json!(["/tmp/compat-lib"]),
        &json!({}),
    )
    .await
    .unwrap();

    let item_id = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            name: "0.5的男人".into(),
            original_title: None,
            sort_name: Some("0.5的男人".into()),
            item_type: "Series".into(),
            parent_id: None,
            series_id: None,
            season_id: None,
            index_number: None,
            parent_index_number: None,
            production_year: Some(2023),
            community_rating: None,
            official_rating: None,
            date_created: chrono::Utc::now(),
            date_modified: None,
            premiere_date: None,
            end_date: None,
            run_time_ticks: None,
            is_folder: true,
            is_synthetic: false,
            path: Some("/tmp/compat-lib/0.5的男人 (2023)".into()),
            source_group: None,
            library_id,
            overview: None,
            tagline: None,
            video_codec: None,
            audio_codec: None,
            width: None,
            height: None,
            average_frame_rate: None,
            container: None,
            size: None,
            media_sources: json!([]),
            media_streams: json!([]),
            provider_ids: json!({}),
            image_tags: json!({}),
            backdrop_image_tags: json!([]),
            people: json!([
                {
                    "Id": "tmdb-person-999999",
                    "Name": "松田龙平",
                    "Role": "立花雅治",
                    "Type": "Actor"
                }
            ]),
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

    let item_resp = app
        .get(&format!("/EMBY/users/{user_id}/items/{item_id}/"))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        item_resp.status(),
        200,
        "case-insensitive /EMBY/users/{{uid}}/items/{{id}}/ must return 200"
    );
    let item_body: serde_json::Value = item_resp.json().await.unwrap();
    let people = item_body["People"]
        .as_array()
        .expect("People array must be present");
    assert_eq!(people.len(), 1);
    let person_id = people[0]["Id"]
        .as_str()
        .expect("BaseItemPerson.Id must always be a non-null string");
    assert!(
        person_id.starts_with("person-"),
        "expected safe non-numeric fallback person Id, got {person_id:?}"
    );
    assert!(person_id.parse::<i64>().is_err());

    // 4. Posterizarr-style lowercase + trailing-slash image upload & fetch:
    //    POST /emby/items/{id}/images/Primary/ followed by GET /emby/items/{id}/images/Primary/
    let png_1x1 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAACklEQVR4nGMAAQAABQABDQottAAAAABJRU5ErkJggg==";
    let upload_resp = app
        .post(&format!("/emby/items/{item_id}/images/Primary/"))
        .header("X-Emby-Token", &token)
        .header("Content-Type", "image/png")
        .body(png_1x1)
        .send()
        .await
        .unwrap();
    assert_eq!(
        upload_resp.status(),
        204,
        "POST /emby/items/{{id}}/images/Primary/ must succeed"
    );

    let fetch_img_resp = app
        .get(&format!("/emby/items/{item_id}/images/Primary/"))
        .send()
        .await
        .unwrap();
    assert_eq!(
        fetch_img_resp.status(),
        200,
        "GET /emby/items/{{id}}/images/Primary/ (anonymous, lowercase, trailing slash) must return 200"
    );

    emby_db::repo::libraries::delete(&pool, library_id)
        .await
        .unwrap();
    emby_db::repo::users::delete(&pool, user_id).await.unwrap();
}

#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn emby_410_contract_home_sections_logs_direct_stream_parent_artwork_and_similar_userdata() {
    let app = TestApp::spawn().await;
    let pool = test_pool().await;

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let user_id = emby_db::repo::users::insert(
        &pool,
        &format!("emby410-user-{suffix}"),
        "",
        &json!({ "IsAdministrator": true, "EnableAllFolders": true }),
        &json!({}),
    )
    .await
    .unwrap();
    let token = format!("emby410-tok-{suffix}");
    emby_db::repo::sessions::upsert_with_access_token(
        &pool,
        &format!("emby410-sess-{suffix}"),
        Some(user_id),
        &format!("emby410-dev-{suffix}"),
        Some("Emby410Test"),
        Some("TestDevice"),
        Some("1.0"),
        Some("127.0.0.1"),
        None,
        &json!({}),
        &token,
    )
    .await
    .unwrap();

    let lib_id = emby_db::repo::libraries::insert(
        &pool,
        &format!("emby410-tv-{suffix}"),
        "tvshows",
        &json!(["/tmp/emby410-tv"]),
        &json!({}),
    )
    .await
    .unwrap();

    // Insert Series (with Primary + Logo + Backdrop), Season, Episode, plus a second Series for Similar
    let series_id = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            name: format!("Show A {suffix}"),
            original_title: None,
            sort_name: Some(format!("show a {suffix}")),
            item_type: "Series".into(),
            parent_id: None,
            series_id: None,
            season_id: None,
            index_number: None,
            parent_index_number: None,
            production_year: Some(2024),
            community_rating: None,
            official_rating: None,
            date_created: chrono::Utc::now(),
            date_modified: None,
            premiere_date: None,
            end_date: None,
            run_time_ticks: None,
            is_folder: true,
            is_synthetic: false,
            path: Some("/tmp/emby410-tv/Show A".into()),
            source_group: None,
            library_id: lib_id,
            overview: None,
            tagline: None,
            video_codec: None,
            audio_codec: None,
            width: None,
            height: None,
            average_frame_rate: None,
            container: None,
            size: None,
            media_sources: json!([]),
            media_streams: json!([]),
            provider_ids: json!({}),
            image_tags: json!({ "Primary": "series-primary-tag", "Logo": "series-logo-tag" }),
            backdrop_image_tags: json!(["series-backdrop-tag"]),
            people: json!([]),
            genres: json!(["Action", "Sci-Fi"]),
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

    let similar_series_id = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            name: format!("Show B {suffix}"),
            original_title: None,
            sort_name: Some(format!("show b {suffix}")),
            item_type: "Series".into(),
            parent_id: None,
            series_id: None,
            season_id: None,
            index_number: None,
            parent_index_number: None,
            production_year: Some(2024),
            community_rating: None,
            official_rating: None,
            date_created: chrono::Utc::now(),
            date_modified: None,
            premiere_date: None,
            end_date: None,
            run_time_ticks: None,
            is_folder: true,
            is_synthetic: false,
            path: Some("/tmp/emby410-tv/Show B".into()),
            source_group: None,
            library_id: lib_id,
            overview: None,
            tagline: None,
            video_codec: None,
            audio_codec: None,
            width: None,
            height: None,
            average_frame_rate: None,
            container: None,
            size: None,
            media_sources: json!([]),
            media_streams: json!([]),
            provider_ids: json!({}),
            image_tags: json!({}),
            backdrop_image_tags: json!([]),
            people: json!([]),
            genres: json!(["Action", "Sci-Fi"]),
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
            original_title: None,
            sort_name: Some("season 1".into()),
            item_type: "Season".into(),
            parent_id: Some(series_id),
            series_id: Some(series_id),
            season_id: None,
            index_number: Some(1),
            parent_index_number: None,
            production_year: Some(2024),
            community_rating: None,
            official_rating: None,
            date_created: chrono::Utc::now(),
            date_modified: None,
            premiere_date: None,
            end_date: None,
            run_time_ticks: None,
            is_folder: true,
            is_synthetic: false,
            path: Some("/tmp/emby410-tv/Show A/Season 1".into()),
            source_group: None,
            library_id: lib_id,
            overview: None,
            tagline: None,
            video_codec: None,
            audio_codec: None,
            width: None,
            height: None,
            average_frame_rate: None,
            container: None,
            size: None,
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

    let ep_id = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            name: "Pilot".into(),
            original_title: None,
            sort_name: Some("pilot".into()),
            item_type: "Episode".into(),
            parent_id: Some(season_id),
            series_id: Some(series_id),
            season_id: Some(season_id),
            index_number: Some(1),
            parent_index_number: Some(1),
            production_year: Some(2024),
            community_rating: None,
            official_rating: None,
            date_created: chrono::Utc::now(),
            date_modified: None,
            premiere_date: None,
            end_date: None,
            run_time_ticks: Some(36_000_000_000),
            is_folder: false,
            is_synthetic: false,
            path: Some("/tmp/emby410-tv/Show A/Season 1/S01E01.mkv".into()),
            source_group: None,
            library_id: lib_id,
            overview: None,
            tagline: None,
            video_codec: Some("hevc".into()),
            audio_codec: Some("aac".into()),
            width: Some(1920),
            height: Some(1080),
            average_frame_rate: None,
            container: Some("mkv".into()),
            size: Some(1_000_000),
            media_sources: json!([]),
            media_streams: json!([]),
            provider_ids: json!({}),
            image_tags: json!({ "Primary": "ep-thumb-tag" }),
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

    // 1. GET /Users/{uid}/HomeSections returns 200 JSON array with userviews/resume/latestmedia
    let hs_resp = app
        .get(&format!("/Users/{user_id}/HomeSections"))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap();
    assert_eq!(hs_resp.status(), 200);
    let sections: Vec<serde_json::Value> = hs_resp.json().await.unwrap();
    assert!(
        sections.iter().any(|s| s["SectionType"] == "userviews"),
        "HomeSections must include userviews"
    );
    assert!(
        sections.iter().any(|s| s["SectionType"] == "resume"),
        "HomeSections must include resume"
    );
    let latest_sec = sections
        .iter()
        .find(|s| {
            s["SectionType"] == "latestmedia"
                && s["Name"]
                    .as_str()
                    .is_some_and(|name| name.contains(&format!("emby410-tv-{suffix}")))
        })
        .expect("HomeSections must include latestmedia for the new library");
    let latest_sec_id = latest_sec["Id"].as_str().unwrap();

    let sec_items_resp = app
        .get(&format!("/Users/{user_id}/Sections/{latest_sec_id}/Items"))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap();
    assert_eq!(sec_items_resp.status(), 200);
    let sec_items: serde_json::Value = sec_items_resp.json().await.unwrap();
    assert!(
        sec_items["Items"]
            .as_array()
            .is_some_and(|items| items.len() >= 2),
        "latestmedia section must resolve real items for the library"
    );

    // 2. GET /System/Logs returns JSON array; /System/Logs/Query returns QueryResult object
    let logs_resp = app
        .get("/System/Logs")
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap();
    assert_eq!(logs_resp.status(), 200);
    let logs_val: serde_json::Value = logs_resp.json().await.unwrap();
    assert!(
        logs_val.is_array(),
        "GET /System/Logs must return a JSON array"
    );

    let logs_q_resp = app
        .get("/System/Logs/Query")
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap();
    assert_eq!(logs_q_resp.status(), 200);
    let logs_q_val: serde_json::Value = logs_q_resp.json().await.unwrap();
    assert!(logs_q_val["Items"].is_array());
    assert!(logs_q_val["TotalRecordCount"].is_number());

    // 3. Parent Series artwork inheritance on Season/Episode + Episode aspect ratio + MimeType
    let series_pub = series_id.to_string();

    let seasons_resp = app
        .get(&format!("/Shows/{series_id}/Seasons?UserId={user_id}"))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap();
    assert_eq!(seasons_resp.status(), 200);
    let seasons_body: serde_json::Value = seasons_resp.json().await.unwrap();
    let season_json = &seasons_body["Items"][0];
    assert_eq!(season_json["SeriesPrimaryImageTag"], "series-primary-tag");
    assert_eq!(season_json["ParentLogoItemId"], series_pub);
    assert_eq!(season_json["ParentLogoImageTag"], "series-logo-tag");
    assert_eq!(season_json["ParentBackdropItemId"], series_pub);
    assert_eq!(
        season_json["ParentBackdropImageTags"],
        json!(["series-backdrop-tag"])
    );

    let ep_detail_resp = app
        .get(&format!("/Users/{user_id}/Items/{ep_id}"))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap();
    assert_eq!(ep_detail_resp.status(), 200);
    let ep_json: serde_json::Value = ep_detail_resp.json().await.unwrap();
    assert_eq!(ep_json["SeriesPrimaryImageTag"], "series-primary-tag");
    assert_eq!(ep_json["ParentLogoImageTag"], "series-logo-tag");
    assert_eq!(ep_json["ParentBackdropItemId"], series_pub);
    assert_eq!(ep_json["MimeType"], "video/x-matroska");
    let aspect = ep_json["PrimaryImageAspectRatio"].as_f64().unwrap();
    assert!(
        (aspect - (16.0 / 9.0)).abs() < 0.01,
        "Episode aspect ratio should be ~16:9, got {aspect}"
    );

    // 4. PlaybackInfo returns DirectStreamUrl + MimeType
    let pb_resp = app
        .post(&format!("/Items/{ep_id}/PlaybackInfo?UserId={user_id}"))
        .header("X-Emby-Token", &token)
        .json(&json!({ "UserId": user_id.to_string(), "EnableDirectStream": true }))
        .send()
        .await
        .unwrap();
    assert_eq!(pb_resp.status(), 200);
    let pb_body: serde_json::Value = pb_resp.json().await.unwrap();
    let ms0 = &pb_body["MediaSources"][0];
    assert_eq!(ms0["MimeType"], "video/x-matroska");
    let dsu = ms0["DirectStreamUrl"]
        .as_str()
        .expect("DirectStreamUrl must be populated");
    assert!(
        dsu.contains("/original.mkv?")
            && dsu.contains("MediaSourceId=")
            && dsu.contains("PlaySessionId="),
        "unexpected DirectStreamUrl: {dsu}"
    );

    // 5. Items/{id}/Similar includes UserData
    let sim_resp = app
        .get(&format!(
            "/Items/{series_id}/Similar?UserId={user_id}&Limit=5"
        ))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap();
    assert_eq!(sim_resp.status(), 200);
    let sim_body: serde_json::Value = sim_resp.json().await.unwrap();
    let sim_items = sim_body["Items"].as_array().unwrap();
    assert!(
        !sim_items.is_empty(),
        "Similar should return Show B sharing genres"
    );
    assert!(
        sim_items[0]["UserData"].is_object(),
        "Similar items must include UserData"
    );
    let _ = similar_series_id;

    emby_db::repo::libraries::delete(&pool, lib_id)
        .await
        .unwrap();
    emby_db::repo::users::delete(&pool, user_id).await.unwrap();
}

#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn parameter_matrix_parent_id_taxonomy_filters_and_episode_windowing() {
    let app = TestApp::spawn().await;
    let pool = test_pool().await;

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let user_id = emby_db::repo::users::insert(
        &pool,
        &format!("matrix-user-{suffix}"),
        "",
        &json!({ "IsAdministrator": true, "EnableAllFolders": true }),
        &json!({}),
    )
    .await
    .unwrap();
    let token = format!("matrix-tok-{suffix}");
    emby_db::repo::sessions::upsert_with_access_token(
        &pool,
        &format!("matrix-sess-{suffix}"),
        Some(user_id),
        &format!("matrix-dev-{suffix}"),
        Some("MatrixTest"),
        Some("TestDevice"),
        Some("1.0"),
        Some("127.0.0.1"),
        None,
        &json!({}),
        &token,
    )
    .await
    .unwrap();

    let mv_lib = emby_db::repo::libraries::insert(
        &pool,
        &format!("matrix-movies-{suffix}"),
        "movies",
        &json!(["/tmp/matrix-movies"]),
        &json!({}),
    )
    .await
    .unwrap();
    let tv_lib = emby_db::repo::libraries::insert(
        &pool,
        &format!("matrix-tv-{suffix}"),
        "tvshows",
        &json!(["/tmp/matrix-tv"]),
        &json!({}),
    )
    .await
    .unwrap();

    let mv_lib_pub = mv_lib.to_string();
    let tv_lib_pub = tv_lib.to_string();

    let movie_action = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            name: format!("Alpha Action {suffix}"),
            original_title: None,
            sort_name: Some("alpha action".into()),
            item_type: "Movie".into(),
            parent_id: None,
            series_id: None,
            season_id: None,
            index_number: None,
            parent_index_number: None,
            production_year: Some(2024),
            community_rating: Some(8.5),
            official_rating: Some("PG-13".into()),
            date_created: chrono::Utc::now(),
            date_modified: None,
            premiere_date: None,
            end_date: None,
            run_time_ticks: Some(72_000_000_000),
            is_folder: false,
            is_synthetic: false,
            path: Some("/tmp/matrix-movies/alpha.mkv".into()),
            source_group: None,
            library_id: mv_lib,
            overview: Some("High rated 4K action".into()),
            tagline: None,
            video_codec: Some("hevc".into()),
            audio_codec: Some("aac".into()),
            width: Some(3840),
            height: Some(2160),
            average_frame_rate: None,
            container: Some("mkv".into()),
            size: Some(2_000_000),
            media_sources: json!([]),
            media_streams: json!([]),
            provider_ids: json!({}),
            image_tags: json!({}),
            backdrop_image_tags: json!([]),
            people: json!([]),
            genres: json!(["ActionMatrix"]),
            studios: json!([{"Name": "StudioAlpha"}]),
            tags: json!(["TagMatrix"]),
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

    let _movie_drama = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            name: format!("Zeta Drama {suffix}"),
            original_title: None,
            sort_name: Some("zeta drama".into()),
            item_type: "Movie".into(),
            parent_id: None,
            series_id: None,
            season_id: None,
            index_number: None,
            parent_index_number: None,
            production_year: Some(2020),
            community_rating: Some(5.5),
            official_rating: Some("R".into()),
            date_created: chrono::Utc::now(),
            date_modified: None,
            premiere_date: None,
            end_date: None,
            run_time_ticks: Some(60_000_000_000),
            is_folder: false,
            is_synthetic: false,
            path: Some("/tmp/matrix-movies/zeta.mp4".into()),
            source_group: None,
            library_id: mv_lib,
            overview: None,
            tagline: None,
            video_codec: Some("h264".into()),
            audio_codec: Some("aac".into()),
            width: Some(1920),
            height: Some(1080),
            average_frame_rate: None,
            container: Some("mp4".into()),
            size: Some(1_000_000),
            media_sources: json!([]),
            media_streams: json!([]),
            provider_ids: json!({}),
            image_tags: json!({}),
            backdrop_image_tags: json!([]),
            people: json!([]),
            genres: json!(["DramaMatrix"]),
            studios: json!([{"Name": "StudioZeta"}]),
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

    let series_id = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            name: format!("Beta Show {suffix}"),
            original_title: None,
            sort_name: Some("beta show".into()),
            item_type: "Series".into(),
            parent_id: None,
            series_id: None,
            season_id: None,
            index_number: None,
            parent_index_number: None,
            production_year: Some(2023),
            community_rating: Some(9.0),
            official_rating: Some("TV-MA".into()),
            date_created: chrono::Utc::now(),
            date_modified: None,
            premiere_date: None,
            end_date: None,
            run_time_ticks: None,
            is_folder: true,
            is_synthetic: false,
            path: Some("/tmp/matrix-tv/Beta".into()),
            source_group: None,
            library_id: tv_lib,
            overview: None,
            tagline: None,
            video_codec: None,
            audio_codec: None,
            width: None,
            height: None,
            average_frame_rate: None,
            container: None,
            size: None,
            media_sources: json!([]),
            media_streams: json!([]),
            provider_ids: json!({}),
            image_tags: json!({}),
            backdrop_image_tags: json!([]),
            people: json!([]),
            genres: json!(["TvOnlyGenre"]),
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
            original_title: None,
            sort_name: Some("season 1".into()),
            item_type: "Season".into(),
            parent_id: Some(series_id),
            series_id: Some(series_id),
            season_id: None,
            index_number: Some(1),
            parent_index_number: None,
            production_year: Some(2023),
            community_rating: None,
            official_rating: None,
            date_created: chrono::Utc::now(),
            date_modified: None,
            premiere_date: None,
            end_date: None,
            run_time_ticks: None,
            is_folder: true,
            is_synthetic: false,
            path: Some("/tmp/matrix-tv/Beta/S1".into()),
            source_group: None,
            library_id: tv_lib,
            overview: None,
            tagline: None,
            video_codec: None,
            audio_codec: None,
            width: None,
            height: None,
            average_frame_rate: None,
            container: None,
            size: None,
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

    let mut ep_pub_ids = Vec::new();
    for ep_num in 1..=3 {
        let ep_uuid = emby_db::repo::items::insert(
            &pool,
            &emby_db::repo::items::MediaItemInsert {
                name: format!("Episode {ep_num}"),
                original_title: None,
                sort_name: Some(format!("episode {ep_num:02}")),
                item_type: "Episode".into(),
                parent_id: Some(season_id),
                series_id: Some(series_id),
                season_id: Some(season_id),
                index_number: Some(ep_num),
                parent_index_number: Some(1),
                production_year: Some(2023),
                community_rating: None,
                official_rating: None,
                date_created: chrono::Utc::now(),
                date_modified: None,
                premiere_date: None,
                end_date: None,
                run_time_ticks: Some(30_000_000_000),
                is_folder: false,
                is_synthetic: false,
                path: Some(format!("/tmp/matrix-tv/Beta/S1/E{ep_num}.mkv")),
                source_group: None,
                library_id: tv_lib,
                overview: None,
                tagline: None,
                video_codec: Some("hevc".into()),
                audio_codec: Some("aac".into()),
                width: Some(1920),
                height: Some(1080),
                average_frame_rate: None,
                container: Some("mkv".into()),
                size: Some(500_000),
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
        let pub_id = ep_uuid.to_string();
        ep_pub_ids.push(pub_id);
    }

    // 1. Numeric ParentId works across Genres (both Recursive=true and Recursive=false!)
    for path in [
        format!("/Genres?UserId={user_id}&ParentId={mv_lib_pub}"),
        format!("/Genres?UserId={user_id}&ParentId={mv_lib_pub}&Recursive=false"),
    ] {
        let resp = app
            .get(&path)
            .header("X-Emby-Token", &token)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "{path} must return 200");
        let body: serde_json::Value = resp.json().await.unwrap();
        let names: Vec<&str> = body["Items"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|item| item["Name"].as_str())
            .collect();
        assert!(names.contains(&"ActionMatrix"), "{path}: {names:?}");
        assert!(names.contains(&"DramaMatrix"), "{path}: {names:?}");
        assert!(
            !names.contains(&"TvOnlyGenre"),
            "{path} must stay scoped to mv_lib"
        );
    }

    let genres_body: serde_json::Value = app
        .get(&format!("/Genres?UserId={user_id}&ParentId={mv_lib_pub}"))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let action_genre_id = genres_body["Items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|g| g["Name"] == "ActionMatrix")
        .unwrap()["Id"]
        .as_str()
        .unwrap()
        .to_string();

    let by_genre_id: serde_json::Value = app
        .get(&format!(
            "/Users/{user_id}/Items?ParentId={mv_lib_pub}&Recursive=true&IncludeItemTypes=Movie&GenreIds={action_genre_id}"
        ))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(by_genre_id["Items"].as_array().unwrap().len(), 1);
    assert!(
        by_genre_id["Items"][0]["Name"]
            .as_str()
            .unwrap()
            .starts_with("Alpha Action")
    );

    let studios_body: serde_json::Value = app
        .get(&format!("/Studios?UserId={user_id}&ParentId={mv_lib_pub}"))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let alpha_studio_id = studios_body["Items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["Name"] == "StudioAlpha")
        .unwrap()["Id"]
        .as_str()
        .unwrap()
        .to_string();

    let by_studio_id: serde_json::Value = app
        .get(&format!(
            "/Users/{user_id}/Items?ParentId={mv_lib_pub}&Recursive=true&IncludeItemTypes=Movie&StudioIds={alpha_studio_id}"
        ))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(by_studio_id["Items"].as_array().unwrap().len(), 1);

    // 2. Years, Tags, Containers, VideoCodecs, OfficialRatings, Prefixes scoped to numeric ParentId
    for (path, expected_name) in [
        (
            format!("/Years?UserId={user_id}&ParentId={mv_lib_pub}"),
            "2024",
        ),
        (
            format!("/Tags?UserId={user_id}&ParentId={mv_lib_pub}"),
            "TagMatrix",
        ),
        (format!("/Containers?ParentId={mv_lib_pub}"), "mkv"),
        (format!("/VideoCodecs?ParentId={mv_lib_pub}"), "hevc"),
        (
            format!("/OfficialRatings?UserId={user_id}&ParentId={mv_lib_pub}"),
            "PG-13",
        ),
    ] {
        let resp = app
            .get(&path)
            .header("X-Emby-Token", &token)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "{path} must return 200");
        let body: serde_json::Value = resp.json().await.unwrap();
        let names: Vec<&str> = body["Items"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|item| item["Name"].as_str())
            .collect();
        assert!(names.contains(&expected_name), "{path}: {names:?}");
    }

    let mv_prefixes: serde_json::Value = app
        .get(&format!("/Items/Prefixes?ParentId={mv_lib_pub}"))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let prefix_names: Vec<&str> = mv_prefixes
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["Name"].as_str())
        .collect();
    assert!(prefix_names.contains(&"A"));
    assert!(prefix_names.contains(&"Z"));
    assert!(
        !prefix_names.contains(&"B"),
        "mv_lib prefixes must not leak tv_lib Beta Show: {prefix_names:?}"
    );

    // 3. ItemsQuery filter bar: Is4K, MinCommunityRating, NameStartsWith, ExcludeItemIds, VideoCodecs, Containers
    let mv_action_pub = movie_action.to_string();
    for (qs, expected_prefix) in [
        ("Is4K=true", "Alpha Action"),
        ("MinCommunityRating=8", "Alpha Action"),
        ("NameStartsWith=zeta", "Zeta Drama"),
        ("NameStartsWith=Alpha", "Alpha Action"),
        ("VideoCodecs=h264", "Zeta Drama"),
        ("Containers=mp4", "Zeta Drama"),
        (&format!("ExcludeItemIds={mv_action_pub}"), "Zeta Drama"),
    ] {
        let body: serde_json::Value = app
            .get(&format!(
                "/Users/{user_id}/Items?ParentId={mv_lib_pub}&Recursive=true&IncludeItemTypes=Movie&{qs}"
            ))
            .header("X-Emby-Token", &token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let items = body["Items"].as_array().unwrap();
        assert_eq!(items.len(), 1, "filter {qs} should return exactly 1 movie");
        assert!(
            items[0]["Name"]
                .as_str()
                .unwrap()
                .starts_with(expected_prefix),
            "filter {qs} returned {:?}",
            items[0]["Name"]
        );
    }

    // 4. Resume scoped to ParentId (mark movie_action as resumable; tv_lib Resume must be empty!)
    let now = chrono::Utc::now();
    emby_db::repo::playstate::record_playback_started(&pool, user_id, movie_action, now)
        .await
        .unwrap();
    emby_db::repo::playstate::record_playback_progress(
        &pool,
        user_id,
        movie_action,
        12_000_000_000,
        Some(72_000_000_000),
        Some(false),
        now,
    )
    .await
    .unwrap();
    let resume_mv: serde_json::Value = app
        .get(&format!(
            "/Users/{user_id}/Items/Resume?ParentId={mv_lib_pub}&MediaTypes=Video"
        ))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(resume_mv["Items"].as_array().unwrap().len(), 1);
    let resume_tv: serde_json::Value = app
        .get(&format!(
            "/Users/{user_id}/Items/Resume?ParentId={tv_lib_pub}&MediaTypes=Video"
        ))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        resume_tv["Items"].as_array().unwrap().len(),
        0,
        "tv_lib Resume must not leak mv_lib resumed movie"
    );

    // 5. Episodes StartItemId and AdjacentTo using numeric Emby public IDs
    let ep2_pub = &ep_pub_ids[1];
    let start_ep: serde_json::Value = app
        .get(&format!(
            "/Shows/{series_id}/Episodes?UserId={user_id}&StartItemId={ep2_pub}&Limit=2"
        ))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(start_ep["TotalRecordCount"], 2);
    assert_eq!(start_ep["Items"][0]["IndexNumber"], 2);
    assert_eq!(start_ep["Items"][1]["IndexNumber"], 3);

    let adj_ep: serde_json::Value = app
        .get(&format!(
            "/Shows/{series_id}/Episodes?UserId={user_id}&AdjacentTo={ep2_pub}&Limit=3"
        ))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(adj_ep["TotalRecordCount"], 3);
    assert_eq!(adj_ep["Items"][0]["IndexNumber"], 1);
    assert_eq!(adj_ep["Items"][1]["IndexNumber"], 2);
    assert_eq!(adj_ep["Items"][2]["IndexNumber"], 3);

    emby_db::repo::libraries::delete(&pool, mv_lib)
        .await
        .unwrap();
    emby_db::repo::libraries::delete(&pool, tv_lib)
        .await
        .unwrap();
    emby_db::repo::users::delete(&pool, user_id).await.unwrap();
}

#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn emby_sorting_filters_and_case_insensitive_query_semantics() {
    use chrono::TimeZone;

    let app = TestApp::spawn().await;
    let pool = test_pool().await;

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let user_id = emby_db::repo::users::insert(
        &pool,
        &format!("sort-sem-{suffix}"),
        "",
        &json!({ "IsAdministrator": true, "EnableAllFolders": true }),
        &json!({}),
    )
    .await
    .unwrap();
    let token = format!("sort-sem-tok-{suffix}");
    emby_db::repo::sessions::upsert_with_access_token(
        &pool,
        &format!("sort-sem-sess-{suffix}"),
        Some(user_id),
        &format!("sort-sem-dev-{suffix}"),
        Some("SortSemTest"),
        Some("TestDevice"),
        Some("1.0"),
        Some("127.0.0.1"),
        None,
        &json!({}),
        &token,
    )
    .await
    .unwrap();

    let mv_lib = emby_db::repo::libraries::insert(
        &pool,
        &format!("Sort Movies {suffix}"),
        "movies",
        &json!([format!("/media/sort_mv_{suffix}")]),
        &json!({}),
    )
    .await
    .unwrap();
    let tv_lib = emby_db::repo::libraries::insert(
        &pool,
        &format!("Sort Shows {suffix}"),
        "tvshows",
        &json!([format!("/media/sort_tv_{suffix}")]),
        &json!({}),
    )
    .await
    .unwrap();
    let mv_lib_pub = mv_lib.to_string();
    let tv_lib_pub = tv_lib.to_string();

    let _m1 = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            name: "Zebra Title".into(),
            original_title: None,
            sort_name: Some("alpha_sort".into()),
            item_type: "Movie".into(),
            parent_id: None,
            series_id: None,
            season_id: None,
            index_number: None,
            parent_index_number: None,
            production_year: Some(2018),
            community_rating: Some(8.5),
            official_rating: Some("G".into()),
            date_created: chrono::Utc.with_ymd_and_hms(2025, 1, 1, 0, 0, 0).unwrap(),
            date_modified: None,
            premiere_date: Some(chrono::Utc.with_ymd_and_hms(2018, 5, 1, 0, 0, 0).unwrap()),
            end_date: None,
            run_time_ticks: Some(90_000_000_000),
            is_folder: false,
            is_synthetic: false,
            path: Some(format!("/media/sort_mv_{suffix}/m1.mkv")),
            source_group: None,
            library_id: mv_lib,
            overview: None,
            tagline: None,
            video_codec: Some("hevc".into()),
            audio_codec: Some("truehd".into()),
            width: Some(1920),
            height: Some(1080),
            average_frame_rate: None,
            container: Some("mkv".into()),
            size: Some(1000),
            media_sources: json!([]),
            media_streams: json!([
                { "Type": "Audio", "Codec": "truehd" },
                { "Type": "Subtitle", "Codec": "ass" }
            ]),
            provider_ids: json!({}),
            image_tags: json!({}),
            backdrop_image_tags: json!([]),
            people: json!([{ "Id": "actor-a", "Name": "ActorA", "Type": "Actor" }]),
            genres: json!(["GenreA"]),
            studios: json!([{ "Name": "StudioA" }]),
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
    let _m2 = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            name: "Middle Title".into(),
            original_title: None,
            sort_name: Some("charlie_sort".into()),
            item_type: "Movie".into(),
            parent_id: None,
            series_id: None,
            season_id: None,
            index_number: None,
            parent_index_number: None,
            production_year: Some(2024),
            community_rating: Some(8.5),
            official_rating: Some("R".into()),
            date_created: chrono::Utc.with_ymd_and_hms(2025, 1, 3, 0, 0, 0).unwrap(),
            date_modified: None,
            premiere_date: Some(chrono::Utc.with_ymd_and_hms(2024, 6, 1, 0, 0, 0).unwrap()),
            end_date: None,
            run_time_ticks: Some(50_000_000_000),
            is_folder: false,
            is_synthetic: false,
            path: Some(format!("/media/sort_mv_{suffix}/m2.mkv")),
            source_group: None,
            library_id: mv_lib,
            overview: None,
            tagline: None,
            video_codec: Some("h264".into()),
            audio_codec: Some("aac".into()),
            width: Some(1920),
            height: Some(1080),
            average_frame_rate: None,
            container: Some("mkv".into()),
            size: Some(1000),
            media_sources: json!([]),
            media_streams: json!([
                { "Type": "Audio", "Codec": "aac" },
                { "Type": "Subtitle", "Codec": "subrip" }
            ]),
            provider_ids: json!({}),
            image_tags: json!({}),
            backdrop_image_tags: json!([]),
            people: json!([{ "Id": "actor-z", "Name": "ActorZ", "Type": "Actor" }]),
            genres: json!(["GenreZ"]),
            studios: json!([{ "Name": "StudioZ" }]),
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
    let m3 = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            name: "Apple Title".into(),
            original_title: None,
            sort_name: Some("bravo_sort".into()),
            item_type: "Movie".into(),
            parent_id: None,
            series_id: None,
            season_id: None,
            index_number: None,
            parent_index_number: None,
            production_year: Some(2021),
            community_rating: Some(6.0),
            official_rating: Some("PG-13".into()),
            date_created: chrono::Utc.with_ymd_and_hms(2025, 1, 2, 0, 0, 0).unwrap(),
            date_modified: None,
            premiere_date: Some(chrono::Utc.with_ymd_and_hms(2021, 3, 1, 0, 0, 0).unwrap()),
            end_date: None,
            run_time_ticks: Some(120_000_000_000),
            is_folder: false,
            is_synthetic: false,
            path: Some(format!("/media/sort_mv_{suffix}/m3.mp4")),
            source_group: None,
            library_id: mv_lib,
            overview: None,
            tagline: None,
            video_codec: Some("h264".into()),
            audio_codec: Some("opus".into()),
            width: Some(1920),
            height: Some(1080),
            average_frame_rate: None,
            container: Some("mp4".into()),
            size: Some(1000),
            media_sources: json!([]),
            media_streams: json!([{ "Type": "Audio", "Codec": "opus" }]),
            provider_ids: json!({}),
            image_tags: json!({}),
            backdrop_image_tags: json!([]),
            people: json!([{ "Id": "actor-m", "Name": "ActorM", "Type": "Actor" }]),
            genres: json!(["GenreM"]),
            studios: json!([{ "Name": "StudioM" }]),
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

    emby_db::repo::playstate::mark_played(&pool, user_id, m3, chrono::Utc::now())
        .await
        .unwrap();

    let old_series = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            name: "Older Series Updated".into(),
            original_title: None,
            sort_name: Some("older_series".into()),
            item_type: "Series".into(),
            parent_id: None,
            series_id: None,
            season_id: None,
            index_number: None,
            parent_index_number: None,
            production_year: Some(2020),
            community_rating: None,
            official_rating: None,
            date_created: chrono::Utc.with_ymd_and_hms(2025, 1, 1, 0, 0, 0).unwrap(),
            date_modified: None,
            premiere_date: None,
            end_date: None,
            run_time_ticks: None,
            is_folder: true,
            is_synthetic: true,
            path: None,
            source_group: None,
            library_id: tv_lib,
            overview: None,
            tagline: None,
            video_codec: None,
            audio_codec: None,
            width: None,
            height: None,
            average_frame_rate: None,
            container: None,
            size: None,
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
    let new_series = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            name: "Newer Series Static".into(),
            original_title: None,
            sort_name: Some("newer_series".into()),
            item_type: "Series".into(),
            parent_id: None,
            series_id: None,
            season_id: None,
            index_number: None,
            parent_index_number: None,
            production_year: Some(2024),
            community_rating: None,
            official_rating: None,
            date_created: chrono::Utc.with_ymd_and_hms(2025, 1, 5, 0, 0, 0).unwrap(),
            date_modified: None,
            premiere_date: None,
            end_date: None,
            run_time_ticks: None,
            is_folder: true,
            is_synthetic: true,
            path: None,
            source_group: None,
            library_id: tv_lib,
            overview: None,
            tagline: None,
            video_codec: None,
            audio_codec: None,
            width: None,
            height: None,
            average_frame_rate: None,
            container: None,
            size: None,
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
    let _ep_s1 = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            name: "New Series Ep1".into(),
            original_title: None,
            sort_name: Some("s01e01".into()),
            item_type: "Episode".into(),
            parent_id: Some(new_series),
            series_id: Some(new_series),
            season_id: None,
            index_number: Some(1),
            parent_index_number: Some(1),
            production_year: Some(2024),
            community_rating: None,
            official_rating: None,
            date_created: chrono::Utc.with_ymd_and_hms(2025, 1, 5, 0, 0, 0).unwrap(),
            date_modified: None,
            premiere_date: None,
            end_date: None,
            run_time_ticks: Some(20_000_000_000),
            is_folder: false,
            is_synthetic: false,
            path: Some(format!("/media/sort_tv_{suffix}/ns_s01e01.mkv")),
            source_group: None,
            library_id: tv_lib,
            overview: None,
            tagline: None,
            video_codec: Some("h264".into()),
            audio_codec: Some("aac".into()),
            width: Some(1920),
            height: Some(1080),
            average_frame_rate: None,
            container: Some("mkv".into()),
            size: Some(500),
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
    let _ep_s2 = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            name: "Old Series S2E1".into(),
            original_title: None,
            sort_name: Some("s02e01".into()),
            item_type: "Episode".into(),
            parent_id: Some(old_series),
            series_id: Some(old_series),
            season_id: None,
            index_number: Some(1),
            parent_index_number: Some(2),
            production_year: Some(2025),
            community_rating: None,
            official_rating: None,
            date_created: chrono::Utc.with_ymd_and_hms(2025, 2, 1, 0, 0, 0).unwrap(),
            date_modified: None,
            premiere_date: None,
            end_date: None,
            run_time_ticks: Some(20_000_000_000),
            is_folder: false,
            is_synthetic: false,
            path: Some(format!("/media/sort_tv_{suffix}/os_s02e01.mkv")),
            source_group: None,
            library_id: tv_lib,
            overview: None,
            tagline: None,
            video_codec: Some("h264".into()),
            audio_codec: Some("aac".into()),
            width: Some(1920),
            height: Some(1080),
            average_frame_rate: None,
            container: Some("mkv".into()),
            size: Some(500),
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

    let get_names = |body: &serde_json::Value| -> Vec<String> {
        body["Items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["Name"].as_str().unwrap().to_string())
            .collect()
    };

    // 1. Multi-key SortBy & per-key / case-insensitive SortOrder
    for (qs, expected) in [
        (
            "SortBy=SortName&SortOrder=Ascending",
            vec!["Zebra Title", "Apple Title", "Middle Title"],
        ),
        (
            "SortBy=Name&SortOrder=Ascending",
            vec!["Apple Title", "Middle Title", "Zebra Title"],
        ),
        (
            "SortBy=DateCreated,SortName&SortOrder=Descending",
            vec!["Middle Title", "Apple Title", "Zebra Title"],
        ),
        (
            "SortBy=PremiereDate,ProductionYear,SortName&SortOrder=Descending",
            vec!["Middle Title", "Apple Title", "Zebra Title"],
        ),
        (
            "SortBy=CommunityRating,SortName&SortOrder=Descending",
            vec!["Middle Title", "Zebra Title", "Apple Title"],
        ),
        (
            "sortBy=communityrating,sortname&sortOrder=descending",
            vec!["Middle Title", "Zebra Title", "Apple Title"],
        ),
        (
            "SortBy=CommunityRating,SortName&SortOrder=Descending,Ascending",
            vec!["Zebra Title", "Middle Title", "Apple Title"],
        ),
        (
            "SortBy=Runtime,SortName&SortOrder=Descending",
            vec!["Apple Title", "Zebra Title", "Middle Title"],
        ),
        (
            "SortBy=OfficialRating,SortName&SortOrder=Descending",
            vec!["Middle Title", "Apple Title", "Zebra Title"],
        ),
        (
            "SortBy=DatePlayed,SortName&SortOrder=Descending",
            vec!["Apple Title", "Middle Title", "Zebra Title"],
        ),
        (
            "SortBy=PlayCount,SortName&SortOrder=Descending",
            vec!["Apple Title", "Middle Title", "Zebra Title"],
        ),
    ] {
        let body: serde_json::Value = app
            .get(&format!(
                "/Users/{user_id}/Items?ParentId={mv_lib_pub}&Recursive=true&IncludeItemTypes=Movie&{qs}"
            ))
            .header("X-Emby-Token", &token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(get_names(&body), expected, "Sort query failed: {qs}");
    }

    // IsFolder,SortName DESC puts Series before Movies
    let folder_mix: serde_json::Value = app
        .get(&format!(
            "/Users/{user_id}/Items?Recursive=true&IncludeItemTypes=Movie,Series&SortBy=IsFolder,SortName&SortOrder=Descending"
        ))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let flags: Vec<bool> = folder_mix["Items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["IsFolder"].as_bool().unwrap())
        .collect();
    let first_false = flags.iter().position(|f| !*f).unwrap();
    assert!(
        flags[..first_false].iter().all(|f| *f) && flags[first_false..].iter().all(|f| !*f),
        "IsFolder DESC must group folders before files: {flags:?}"
    );

    // DateLastContentAdded & Latest TV (GroupItems=true) put older Series with newer Episode first!
    let dlca: serde_json::Value = app
        .get(&format!(
            "/Users/{user_id}/Items?ParentId={tv_lib_pub}&Recursive=true&IncludeItemTypes=Series&SortBy=DateLastContentAdded,SortName&SortOrder=Descending"
        ))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        get_names(&dlca),
        vec!["Older Series Updated", "Newer Series Static"]
    );

    // Also verifies camelCase `parentId` + `groupItems` + `limit` canonicalization on Latest!
    let latest_tv: serde_json::Value = app
        .get(&format!(
            "/Users/{user_id}/Items/Latest?parentId={tv_lib_pub}&groupItems=true&limit=10"
        ))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let latest_names: Vec<&str> = latest_tv
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["Name"].as_str().unwrap())
        .collect();
    assert_eq!(
        latest_names,
        vec!["Older Series Updated", "Newer Series Static"],
        "camelCase parentId must scope Latest to tv_lib and order by DateLastContentAdded"
    );

    // 2. Suggestions?includeItemTypes=Movie (camelCase!) returns only Movies
    let suggestions: serde_json::Value = app
        .get(&format!(
            "/Users/{user_id}/Suggestions?parentId={mv_lib_pub}&includeItemTypes=Movie&limit=10"
        ))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let sug_items = suggestions["Items"].as_array().unwrap();
    assert_eq!(sug_items.len(), 3);
    assert!(sug_items.iter().all(|item| item["Type"] == "Movie"));

    // 3. Taxonomy & dictionary SortOrder ASC vs DESC + IsFavorite=true -> 0
    for ep in [
        format!("/Genres?UserId={user_id}&ParentId={mv_lib_pub}"),
        format!("/Studios?UserId={user_id}&ParentId={mv_lib_pub}"),
        format!("/Persons?UserId={user_id}&ParentId={mv_lib_pub}"),
        format!("/Years?UserId={user_id}&ParentId={mv_lib_pub}"),
    ] {
        let asc: serde_json::Value = app
            .get(&format!("{ep}&SortBy=SortName&SortOrder=Ascending"))
            .header("X-Emby-Token", &token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let desc: serde_json::Value = app
            .get(&format!("{ep}&sortBy=sortname&sortOrder=descending"))
            .header("X-Emby-Token", &token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let mut asc_names = get_names(&asc);
        let desc_names = get_names(&desc);
        assert_eq!(asc_names.len(), 3, "{ep} expected 3 entries");
        asc_names.reverse();
        assert_eq!(asc_names, desc_names, "{ep} DESC must reverse ASC");
    }
    for fav_ep in [
        format!("/Genres?UserId={user_id}&ParentId={mv_lib_pub}&IsFavorite=true"),
        format!("/Genres?UserId={user_id}&ParentId={mv_lib_pub}&Filters=IsFavorite"),
        format!("/Studios?UserId={user_id}&ParentId={mv_lib_pub}&IsFavorite=true"),
    ] {
        let fav: serde_json::Value = app
            .get(&fav_ep)
            .header("X-Emby-Token", &token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(fav["TotalRecordCount"], 0, "{fav_ep} must return 0");
    }

    // 4. P1 Filters: MinPremiereDate, MaxPremiereDate, NameLessThan, ParentIndexNumber, AudioCodecs, SubtitleCodecs
    for (qs, expected) in [
        ("MinPremiereDate=2022-01-01", vec!["Middle Title"]),
        ("MaxPremiereDate=2020-01-01", vec!["Zebra Title"]),
        ("NameLessThan=bravo", vec!["Zebra Title"]),
        ("AudioCodecs=truehd", vec!["Zebra Title"]),
        ("SubtitleCodecs=ass", vec!["Zebra Title"]),
        ("AudioCodecs=nonexistent_codec", vec![]),
        ("SubtitleCodecs=nonexistent_codec", vec![]),
    ] {
        let body: serde_json::Value = app
            .get(&format!(
                "/Users/{user_id}/Items?ParentId={mv_lib_pub}&Recursive=true&IncludeItemTypes=Movie&{qs}"
            ))
            .header("X-Emby-Token", &token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(get_names(&body), expected, "Filter query failed: {qs}");
    }

    let s2_eps: serde_json::Value = app
        .get(&format!(
            "/Users/{user_id}/Items?ParentId={tv_lib_pub}&Recursive=true&IncludeItemTypes=Episode&ParentIndexNumber=2"
        ))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(get_names(&s2_eps), vec!["Old Series S2E1"]);

    emby_db::repo::libraries::delete(&pool, mv_lib)
        .await
        .unwrap();
    emby_db::repo::libraries::delete(&pool, tv_lib)
        .await
        .unwrap();
    emby_db::repo::users::delete(&pool, user_id).await.unwrap();
}

#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn rich_media_detail_chips_subtitles_intros_collections_playlists_and_person_profiles() {
    use chrono::TimeZone;

    let app = TestApp::spawn().await;
    let pool = test_pool().await;

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let user_id = emby_db::repo::users::insert(
        &pool,
        &format!("rich-data-{suffix}"),
        "",
        &json!({ "IsAdministrator": true, "EnableAllFolders": true }),
        &json!({}),
    )
    .await
    .unwrap();
    let token = format!("rich-data-tok-{suffix}");
    emby_db::repo::sessions::upsert_with_access_token(
        &pool,
        &format!("rich-data-sess-{suffix}"),
        Some(user_id),
        &format!("rich-data-dev-{suffix}"),
        Some("RichDataTest"),
        Some("TestDevice"),
        Some("1.0"),
        Some("127.0.0.1"),
        None,
        &json!({}),
        &token,
    )
    .await
    .unwrap();

    let mv_lib = emby_db::repo::libraries::insert(
        &pool,
        &format!("Rich Movies {suffix}"),
        "movies",
        &json!([format!("/media/rich_mv_{suffix}")]),
        &json!({}),
    )
    .await
    .unwrap();
    let tv_lib = emby_db::repo::libraries::insert(
        &pool,
        &format!("Rich Shows {suffix}"),
        "tvshows",
        &json!([format!("/media/rich_tv_{suffix}")]),
        &json!({}),
    )
    .await
    .unwrap();

    let movie_id = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            name: format!("Rich Movie {suffix}"),
            original_title: Some("Original Rich".into()),
            sort_name: Some("rich movie".into()),
            item_type: "Movie".into(),
            parent_id: None,
            series_id: None,
            season_id: None,
            index_number: None,
            parent_index_number: None,
            production_year: Some(2024),
            community_rating: Some(8.8),
            official_rating: Some("PG-13".into()),
            date_created: chrono::Utc::now(),
            date_modified: None,
            premiere_date: Some(chrono::Utc.with_ymd_and_hms(2024, 5, 1, 0, 0, 0).unwrap()),
            end_date: None,
            run_time_ticks: Some(60_000_000_000),
            is_folder: false,
            is_synthetic: false,
            path: Some(format!("/media/rich_mv_{suffix}/rich.mkv")),
            source_group: None,
            library_id: mv_lib,
            overview: Some("Rich movie overview".into()),
            tagline: Some("Rich tagline".into()),
            video_codec: Some("hevc".into()),
            audio_codec: Some("aac".into()),
            width: Some(1920),
            height: Some(1080),
            average_frame_rate: None,
            container: Some("mkv".into()),
            size: Some(1000),
            media_sources: json!([]),
            media_streams: json!([
                { "Type": "Video", "Index": 0, "Codec": "hevc" },
                { "Type": "Audio", "Index": 1, "Codec": "aac" },
                {
                    "Type": "Subtitle",
                    "Index": 2,
                    "Codec": "ass",
                    "Language": "zh-CN",
                    "IsExternal": true,
                    "Path": format!("/media/rich_mv_{suffix}/rich.chs.ass")
                }
            ]),
            provider_ids: json!({ "Tmdb": "999001" }),
            image_tags: json!({}),
            backdrop_image_tags: json!([]),
            people: json!([{ "Id": format!("rich-person-{suffix}"), "Name": format!("Rich Actor {suffix}"), "Type": "Actor" }]),
            genres: json!([format!("GenreChip{suffix}")]),
            studios: json!([{ "Id": 999888, "Name": format!("StudioChip{suffix}") }]),
            tags: json!([format!("TagChip{suffix}")]),
            chapters: json!([
                { "StartPositionTicks": 0, "Name": "Chapter 1", "MarkerType": "Chapter" }
            ]),
            external_urls: json!([{ "Name": "IMDb", "Url": "https://www.imdb.com/title/tt0000001" }]),
            remote_trailers: json!([]),
            locked_fields: json!([]),
            extra_data: json!({
                "CriticRating": 91.0,
                "ProductionLocations": ["Japan"]
            }),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let movie_pub = movie_id.to_string();

    // Upsert person profile with birthday + birthplace and refresh projection
    let person_key = format!("rich-person-{suffix}");
    let person_name = format!("Rich Actor {suffix}");
    let stubs = vec![emby_db::repo::people::PersonStub {
        identity_key: person_key.clone(),
        name: person_name.clone(),
        provider_ids: json!({ "Tmdb": "777001" }),
        image_url: None,
    }];
    let people_rows = emby_db::repo::people::upsert_stubs(&pool, &stubs)
        .await
        .unwrap();
    let person_pub = people_rows[0].id.to_string();
    emby_db::repo::people::complete_metadata_refresh(
        &pool,
        &person_key,
        &person_name,
        Some("Rich actor biography"),
        &json!({ "Tmdb": "777001" }),
        &json!([]),
        Some(chrono::Utc.with_ymd_and_hms(1985, 7, 20, 0, 0, 0).unwrap()),
        &json!(["Tokyo, Japan"]),
        None,
        None,
        None,
    )
    .await
    .unwrap();
    emby_db::repo::people::cache_item_person_projection(&pool, movie_id)
        .await
        .unwrap();

    // Insert Episode with IntroStart / IntroEnd chapters
    let ep_id = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            name: format!("Intro Ep {suffix}"),
            original_title: None,
            sort_name: Some("s01e01".into()),
            item_type: "Episode".into(),
            parent_id: None,
            series_id: None,
            season_id: None,
            index_number: Some(1),
            parent_index_number: Some(1),
            production_year: Some(2024),
            community_rating: None,
            official_rating: None,
            date_created: chrono::Utc::now(),
            date_modified: None,
            premiere_date: None,
            end_date: None,
            run_time_ticks: Some(24_000_000_000),
            is_folder: false,
            is_synthetic: false,
            path: Some(format!("/media/rich_tv_{suffix}/s01e01.mkv")),
            source_group: None,
            library_id: tv_lib,
            overview: None,
            tagline: None,
            video_codec: Some("hevc".into()),
            audio_codec: Some("aac".into()),
            width: Some(1920),
            height: Some(1080),
            average_frame_rate: None,
            container: Some("mkv".into()),
            size: Some(500),
            media_sources: json!([]),
            media_streams: json!([]),
            provider_ids: json!({}),
            image_tags: json!({}),
            backdrop_image_tags: json!([]),
            people: json!([]),
            genres: json!([]),
            studios: json!([]),
            tags: json!([]),
            chapters: json!([
                { "StartPositionTicks": 100_000_000, "Name": "IntroStart", "MarkerType": "IntroStart" },
                { "StartPositionTicks": 900_000_000, "Name": "IntroEnd", "MarkerType": "IntroEnd" }
            ]),
            external_urls: json!([]),
            remote_trailers: json!([]),
            locked_fields: json!([]),
            extra_data: json!({}),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let ep_pub = ep_id;

    // 1. Movie detail: CriticRating, ForcedSortName, GenreItems, TagItems + chip navigation
    let mv_det: serde_json::Value = app
        .get(&format!("/Users/{user_id}/Items/{movie_pub}"))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(mv_det["CriticRating"], 91.0);
    assert_eq!(mv_det["ForcedSortName"], "rich movie");
    assert_eq!(mv_det["GenreItems"].as_array().unwrap().len(), 1);
    assert_eq!(mv_det["TagItems"].as_array().unwrap().len(), 1);

    let genre_chip_id = mv_det["GenreItems"][0]["Id"].as_i64().unwrap();
    let by_genre_chip: serde_json::Value = app
        .get(&format!(
            "/Users/{user_id}/Items?Recursive=true&IncludeItemTypes=Movie&GenreIds={genre_chip_id}"
        ))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(by_genre_chip["Items"][0]["Id"], movie_pub);

    let studio_chip_id = mv_det["Studios"][0]["Id"].as_i64().unwrap();
    assert_ne!(studio_chip_id, 999888);
    let by_studio_chip: serde_json::Value = app
        .get(&format!(
            "/Users/{user_id}/Items?Recursive=true&IncludeItemTypes=Movie&StudioIds={studio_chip_id}"
        ))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(by_studio_chip["Items"][0]["Id"], movie_pub);

    // 2. PlaybackInfo external subtitle DeliveryMethod & DeliveryUrl
    let pb: serde_json::Value = app
        .post(&format!("/Items/{movie_pub}/PlaybackInfo?UserId={user_id}"))
        .header("X-Emby-Token", &token)
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let sub_stream = pb["MediaSources"][0]["MediaStreams"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["Type"] == "Subtitle")
        .unwrap();
    assert_eq!(sub_stream["DeliveryMethod"], "External");
    assert_eq!(sub_stream["SupportsExternalStream"], true);
    assert!(
        sub_stream["DeliveryUrl"]
            .as_str()
            .unwrap()
            .contains("/Subtitles/2/0/Stream.ass")
    );

    // 3. GET /Items/Intros extracts chapter IntroStart/IntroEnd markers
    let intros: serde_json::Value = app
        .get("/Items/Intros")
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        intros
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["Id"] == ep_pub
                && row["Start"] == 100_000_000
                && row["End"] == 900_000_000),
        "GET /Items/Intros must include chapter-based intro markers: {intros}"
    );

    // 4. Person detail includes Overview, PremiereDate, ProductionYear, ProductionLocations
    let person_det: serde_json::Value = app
        .get(&format!("/Users/{user_id}/Items/{person_pub}"))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(person_det["Overview"], "Rich actor biography");
    assert_eq!(person_det["ProductionYear"], 1985);
    assert!(
        person_det["PremiereDate"]
            .as_str()
            .unwrap()
            .starts_with("1985-07-20")
    );
    assert_eq!(person_det["ProductionLocations"], json!(["Tokyo, Japan"]));

    // 5. Collection detail preserves Overview + Playlist detail returns 200
    let col_id = emby_db::repo::collections::insert(
        &pool,
        &format!("Rich Collection {suffix}"),
        Some(user_id),
        false,
    )
    .await
    .unwrap();
    sqlx::query("UPDATE collections SET overview = $1 WHERE id = $2")
        .bind("Rich collection overview")
        .bind(col_id)
        .execute(&pool)
        .await
        .unwrap();
    emby_db::repo::collections::add_items(&pool, col_id, &[movie_id])
        .await
        .unwrap();
    let col_pub = col_id.to_string();
    let col_det: serde_json::Value = app
        .get(&format!("/Users/{user_id}/Items/{col_pub}"))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(col_det["Overview"], "Rich collection overview");

    // Anonymous image routes for Genres/Studios/Persons should bypass auth (404 when absent, not 401)
    let anon_person_img = app
        .get(&format!("/Persons/Rich%20Actor%20{suffix}/Images/Primary"))
        .send()
        .await
        .unwrap();
    assert_ne!(anon_person_img.status(), 401);

    let (pl_id, _) = emby_db::repo::playlists::insert_with_items(
        &pool,
        &format!("Rich Playlist {suffix}"),
        user_id,
        Some("Video"),
        &[movie_id],
    )
    .await
    .unwrap();
    let pl_pub = pl_id.to_string();
    let pl_resp = app
        .get(&format!("/Users/{user_id}/Items/{pl_pub}"))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap();
    assert_eq!(pl_resp.status(), 200);
    let pl_det: serde_json::Value = pl_resp.json().await.unwrap();
    assert_eq!(pl_det["Type"], "Playlist");
    assert_eq!(pl_det["ChildCount"], 1);

    // 6. Library detail (CollectionFolder) dispatches directly by numeric ID
    let lib_resp = app
        .get(&format!("/Users/{user_id}/Items/{mv_lib}"))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap();
    assert_eq!(lib_resp.status(), 200);
    let lib_det: serde_json::Value = lib_resp.json().await.unwrap();
    assert_eq!(lib_det["Type"], "CollectionFolder");
    assert_eq!(lib_det["CollectionType"], "movies");
    assert_eq!(lib_det["ChildCount"], 1);

    // 7. Unified server settings persist HardwareAcceleration, LAN discovery,
    // and scan delete protection in DB (no env var indirection)
    let bad_hw = app
        .post("/System/Configuration")
        .header("X-Emby-Token", &token)
        .json(&json!({ "HardwareAcceleration": "bogus" }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_hw.status(), 400);

    let save_cfg = app
        .post("/System/Configuration")
        .header("X-Emby-Token", &token)
        .json(&json!({
            "HardwareAcceleration": "vaapi",
            "EnableLanDiscovery": false,
            "LanDiscoveryAdvertiseUrl": "http://192.168.1.20:8096/",
            "ScanDeleteProtectMinItems": 80,
            "ScanDeleteProtectMaxRatioPercent": 35
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(save_cfg.status(), 204);

    let loaded_cfg: serde_json::Value = app
        .get("/System/Configuration")
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(loaded_cfg["HardwareAcceleration"], "vaapi");
    assert_eq!(loaded_cfg["EnableHardwareEncoding"], true);
    assert_eq!(loaded_cfg["EnableLanDiscovery"], false);
    assert_eq!(
        loaded_cfg["LanDiscoveryAdvertiseUrl"],
        "http://192.168.1.20:8096"
    );
    assert_eq!(loaded_cfg["ScanDeleteProtectMinItems"], 80);
    assert_eq!(loaded_cfg["ScanDeleteProtectMaxRatioPercent"], 35);

    // Reset hardware/discovery/protection back to defaults so shared test DB stays clean
    let reset_cfg = app
        .post("/System/Configuration")
        .header("X-Emby-Token", &token)
        .json(&json!({
            "HardwareAcceleration": "none",
            "EnableLanDiscovery": true,
            "LanDiscoveryAdvertiseUrl": "",
            "ScanDeleteProtectMinItems": 50,
            "ScanDeleteProtectMaxRatioPercent": 20
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(reset_cfg.status(), 204);

    emby_db::repo::playlists::delete(&pool, pl_id)
        .await
        .unwrap();
    emby_db::repo::collections::delete(&pool, col_id)
        .await
        .unwrap();
    emby_db::repo::libraries::delete(&pool, mv_lib)
        .await
        .unwrap();
    emby_db::repo::libraries::delete(&pool, tv_lib)
        .await
        .unwrap();
    emby_db::repo::users::delete(&pool, user_id).await.unwrap();
}

#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn refactor_regressions_lock_data_cache_hot_reload_and_sql_dictionaries() {
    let pool = test_pool().await;

    let instance_id = uuid::Uuid::new_v4();
    let test_data = std::env::temp_dir().join(format!("linlang-refactor-{instance_id}"));
    let config = emby_core::config::AppConfig {
        database_url: crate::common::test_database_url(),
        database_max_connections: 10,
        redis_url: None,
        redis_key_prefix: "linlang:test".into(),
        server_host: "127.0.0.1".into(),
        server_port: 0,
        server_id: instance_id.to_string(),
        transcode_dir: test_data.join("transcodes"),
        cache_dir: test_data.join("cache"),
        config_dir: test_data.join("config"),
        data_dir: test_data,
        ffmpeg_path: std::path::PathBuf::from("/usr/bin/ffmpeg"),
        ffprobe_path: std::path::PathBuf::from("/usr/bin/ffprobe"),
        web_dir: None,
    };
    let (fs_event_tx, _fs_event_rx) = tokio::sync::mpsc::channel(16);
    let (app_state, _activity_rx, _playback_rx) =
        emby_core::state::AppState::new(pool.clone(), config.clone(), fs_event_tx, None);
    let transcode_manager = std::sync::Arc::new(emby_media::transcode::TranscodeManager::new(
        config.ffmpeg_path.clone(),
        config.transcode_dir.clone(),
    ));
    let api_state = emby_api::state::ApiState::new(app_state.clone(), transcode_manager.clone());
    let service = emby_api::router::build_service(api_state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");
    tokio::spawn(async move {
        let _ = axum::serve(listener, service.into_make_service()).await;
    });
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .unwrap();

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let user_id = emby_db::repo::users::insert(
        &pool,
        &format!("refactor-{suffix}"),
        "",
        &json!({ "IsAdministrator": true, "EnableAllFolders": true }),
        &json!({}),
    )
    .await
    .unwrap();
    let token = format!("refactor-tok-{suffix}");
    emby_db::repo::sessions::upsert_with_access_token(
        &pool,
        &format!("refactor-sess-{suffix}"),
        Some(user_id),
        &format!("refactor-dev-{suffix}"),
        Some("RefactorTest"),
        Some("TestDevice"),
        Some("1.0"),
        Some("127.0.0.1"),
        None,
        &json!({}),
        &token,
    )
    .await
    .unwrap();

    let lib_id = emby_db::repo::libraries::insert(
        &pool,
        &format!("Refactor Movies {suffix}"),
        "movies",
        &json!([format!("/media/refactor_{suffix}")]),
        &json!({}),
    )
    .await
    .unwrap();
    let lib_pub = lib_id;

    let unique_tag = format!("sql-push-tag-{suffix}");
    let movie_id = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            name: format!("Refactor Movie {suffix}"),
            original_title: None,
            sort_name: Some(format!("refactor movie {suffix}")),
            item_type: "Movie".into(),
            parent_id: None,
            series_id: None,
            season_id: None,
            index_number: None,
            parent_index_number: None,
            production_year: Some(2029),
            community_rating: Some(8.4),
            official_rating: None,
            date_created: chrono::Utc::now(),
            date_modified: None,
            premiere_date: None,
            end_date: None,
            run_time_ticks: Some(60_000_000_000),
            is_folder: false,
            is_synthetic: false,
            path: Some(format!("/media/refactor_{suffix}/movie.mkv")),
            source_group: None,
            library_id: lib_id,
            overview: Some("Initial overview".into()),
            tagline: None,
            video_codec: Some("av1".into()),
            audio_codec: Some("aac".into()),
            width: Some(3840),
            height: Some(2160),
            average_frame_rate: None,
            container: Some("mkv".into()),
            size: Some(1234),
            media_sources: json!([]),
            media_streams: json!([
                {
                    "Type": "Video",
                    "Index": 0,
                    "Codec": "av1",
                    "VideoRange": "HDR10",
                    "ExtendedVideoType": "Hdr10"
                },
                {
                    "Type": "Audio",
                    "Index": 1,
                    "Codec": "aac",
                    "Language": "jpn"
                },
                {
                    "Type": "Subtitle",
                    "Index": 2,
                    "Codec": "ass",
                    "Language": "chi"
                }
            ]),
            provider_ids: json!({}),
            image_tags: json!({}),
            backdrop_image_tags: json!([]),
            people: json!([]),
            genres: json!([]),
            studios: json!([]),
            tags: json!([unique_tag]),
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
    let movie_pub = movie_id;

    // 1. AppState local cache invalidation (eliminates AppState/ApiState split-brain)
    app_state.cache_item_detail_locally(
        "split-brain-key".into(),
        json!({"stale": true}),
        std::time::Duration::from_secs(60),
    );
    assert!(
        app_state
            .cached_item_detail_locally("split-brain-key")
            .is_some()
    );
    app_state.invalidate_media_read_cache().await;
    assert!(
        app_state
            .cached_item_detail_locally("split-brain-key")
            .is_none()
    );

    // 2. LockData persists via POST /Items/{id}, updates DB lock state, and busts local cache
    let before: serde_json::Value = client
        .get(format!("{base_url}/Users/{user_id}/Items/{movie_pub}"))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(before["LockData"], json!(false));
    assert!(
        !emby_db::repo::items::is_version_locked(&pool, movie_id)
            .await
            .unwrap()
    );

    let lock_resp = client
        .post(format!("{base_url}/Items/{movie_pub}"))
        .header("X-Emby-Token", &token)
        .json(&json!({ "LockData": true }))
        .send()
        .await
        .unwrap();
    assert_eq!(lock_resp.status(), 204);
    assert!(
        emby_db::repo::items::is_version_locked(&pool, movie_id)
            .await
            .unwrap()
    );

    let after_lock: serde_json::Value = client
        .get(format!("{base_url}/Users/{user_id}/Items/{movie_pub}"))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(after_lock["LockData"], json!(true));

    let unlock_resp = client
        .post(format!("{base_url}/Items/{movie_pub}"))
        .header("X-Emby-Token", &token)
        .json(&json!({ "LockData": false }))
        .send()
        .await
        .unwrap();
    assert_eq!(unlock_resp.status(), 204);
    assert!(
        !emby_db::repo::items::is_version_locked(&pool, movie_id)
            .await
            .unwrap()
    );

    // 3. MaxConcurrentTranscodes live hot-reload without server restart
    let reload_resp = client
        .post(format!("{base_url}/System/Configuration"))
        .header("X-Emby-Token", &token)
        .json(&json!({ "MaxConcurrentTranscodes": 9 }))
        .send()
        .await
        .unwrap();
    assert_eq!(reload_resp.status(), 204);
    assert_eq!(transcode_manager.max_concurrent(), 9);

    let restore_resp = client
        .post(format!("{base_url}/System/Configuration"))
        .header("X-Emby-Token", &token)
        .json(&json!({ "MaxConcurrentTranscodes": 5 }))
        .send()
        .await
        .unwrap();
    assert_eq!(restore_resp.status(), 204);
    assert_eq!(transcode_manager.max_concurrent(), 5);

    // 4. All 7 SQL-pushed filter dictionaries
    let dict_checks = [
        ("/Tags", unique_tag.as_str()),
        ("/Years", "2029"),
        ("/Containers", "mkv"),
        ("/VideoCodecs", "av1"),
        ("/SubtitleCodecs", "ass"),
        ("/StreamLanguages", "jpn"),
        ("/ExtendedVideoTypes", "Hdr10"),
    ];
    for (endpoint, expected_name) in dict_checks {
        let resp = client
            .get(format!(
                "{base_url}{endpoint}?ParentId={lib_pub}&UserId={user_id}"
            ))
            .header("X-Emby-Token", &token)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "endpoint {endpoint} failed");
        let body: serde_json::Value = resp.json().await.unwrap();
        let items = body["Items"].as_array().unwrap();
        assert!(
            items.iter().any(|entry| {
                entry["Name"]
                    .as_str()
                    .is_some_and(|n| n.eq_ignore_ascii_case(expected_name))
            }),
            "endpoint {endpoint} did not include {expected_name}: {body}"
        );
    }

    emby_db::repo::libraries::delete(&pool, lib_id)
        .await
        .unwrap();
    emby_db::repo::users::delete(&pool, user_id).await.unwrap();
}
