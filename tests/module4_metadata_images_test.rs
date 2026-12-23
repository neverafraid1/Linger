//! Module 4 contract tests: Identify clearing old ProviderIds & descendants,
//! collection refresh respecting LockData, and image upload validation + Backdrop append.

use chrono::Utc;
use serde_json::{Value, json};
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
        r#"MediaBrowser Client="Module4Test", Device="Test", DeviceId="{device_id}", Version="1.0""#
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

fn png_crc32(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = if (crc & 1) != 0 {
                (crc >> 1) ^ 0xedb8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

fn push_png_chunk(out: &mut Vec<u8>, chunk_type: &[u8; 4], payload: &[u8]) {
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    let start = out.len();
    out.extend_from_slice(chunk_type);
    out.extend_from_slice(payload);
    let crc = png_crc32(&out[start..]);
    out.extend_from_slice(&crc.to_be_bytes());
}

fn minimal_valid_png(r: u8, g: u8, b: u8) -> Vec<u8> {
    let mut out = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    // IHDR: 1x1, 8-bit RGB (color type 2)
    push_png_chunk(&mut out, b"IHDR", &[0, 0, 0, 1, 0, 0, 0, 1, 8, 2, 0, 0, 0]);
    // Uncompressed zlib block for filter=0 + [r, g, b]
    let raw = [0u8, r, g, b];
    let mut s1: u32 = 1;
    let mut s2: u32 = 0;
    for &byte in &raw {
        s1 = (s1 + u32::from(byte)) % 65521;
        s2 = (s2 + s1) % 65521;
    }
    let adler = (s2 << 16) | s1;
    let mut zlib = vec![0x78, 0x01, 0x01, 0x04, 0x00, 0xfb, 0xff];
    zlib.extend_from_slice(&raw);
    zlib.extend_from_slice(&adler.to_be_bytes());
    push_png_chunk(&mut out, b"IDAT", &zlib);
    push_png_chunk(&mut out, b"IEND", &[]);
    out
}

/// Contract 1: `POST /Items/RemoteSearch/Apply/{id}` must clear stale ProviderIds
/// (and `tmdb_collection_*`) on the target item AND clear stale ProviderIds on
/// Season/Episode descendants when identifying a Series.
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn identify_clears_stale_provider_ids_on_target_and_series_descendants() {
    let app = TestApp::spawn().await;
    let pool = test_pool().await;
    let suffix = Uuid::new_v4().simple().to_string();

    let admin_id = emby_db::repo::users::insert(
        &pool,
        &format!("m4-id-admin-{suffix}"),
        "",
        &json!({ "IsAdministrator": true, "EnableAllFolders": true }),
        &json!({}),
    )
    .await
    .unwrap();
    let token = authenticate(
        &app,
        &format!("m4-id-admin-{suffix}"),
        &format!("m4-{suffix}"),
    )
    .await;
    let lib_id = emby_db::repo::libraries::insert(
        &pool,
        &format!("M4 TV Lib {suffix}"),
        "tvshows",
        &json!(["/tmp/m4-tv"]),
        &json!({}),
    )
    .await
    .unwrap();

    // Create a Series + Season + Episode with old wrong provider_ids
    let series_id = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            name: format!("Wrong Show {suffix}"),
            sort_name: Some("wrong show".into()),
            item_type: "Series".into(),
            library_id: lib_id,
            date_created: Utc::now(),
            is_folder: true,
            is_synthetic: true,
            provider_ids: json!({
                "Tmdb": format!("111{suffix}"),
                "Tvdb": format!("222{suffix}"),
                "Imdb": format!("tt111{suffix}")
            }),
            tmdb_collection_id: Some("999".into()),
            tmdb_collection_name: Some("Old Col".into()),
            media_sources: json!([]),
            media_streams: json!([]),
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
            name: "Wrong Ep 1".into(),
            sort_name: Some("wrong ep 1".into()),
            item_type: "Episode".into(),
            library_id: lib_id,
            parent_id: Some(series_id),
            series_id: Some(series_id),
            parent_index_number: Some(1),
            index_number: Some(1),
            path: Some(format!("/tmp/m4-tv/{suffix}/s01e01.mkv")),
            date_created: Utc::now(),
            provider_ids: json!({
                "Tmdb": format!("111{suffix}:1:1"),
                "Tvdb": format!("9991{suffix}")
            }),
            media_sources: json!([]),
            media_streams: json!([]),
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
    let locked_ids = json!({ "Tmdb": format!("locked-{suffix}") });
    let locked_id = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            name: "Locked Ep 2".into(),
            item_type: "Episode".into(),
            library_id: lib_id,
            parent_id: Some(series_id),
            series_id: Some(series_id),
            parent_index_number: Some(1),
            index_number: Some(2),
            path: Some(format!("/tmp/m4-tv/{suffix}/s01e02.mkv")),
            date_created: Utc::now(),
            provider_ids: locked_ids.clone(),
            is_locked: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let locked = emby_db::repo::items::get_by_id(&pool, locked_id)
        .await
        .unwrap()
        .unwrap();
    let response = app
        .post(&format!("/Items/RemoteSearch/Apply/{}", locked.public_id))
        .header("X-Emby-Token", &token)
        .json(&json!({ "ProviderIds": { "Tmdb": "new" } }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 204);

    let series_pub = emby_db::repo::items::get_by_id(&pool, series_id)
        .await
        .unwrap()
        .unwrap()
        .public_id;

    // Apply a new TMDB-only identify result (no Tvdb/Imdb)
    let new_tmdb = format!("888{suffix}");
    let resp = app
        .post(&format!("/Items/RemoteSearch/Apply/{series_pub}"))
        .header("X-Emby-Token", &token)
        .json(&json!({
            "Name": format!("Right Show {suffix}"),
            "ProviderIds": { "Tmdb": new_tmdb }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 204);

    let series_after = emby_db::repo::items::get_by_id(&pool, series_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(series_after.provider_ids["Tmdb"], new_tmdb);
    assert!(
        series_after.provider_ids.get("Tvdb").is_none(),
        "Identify must clear stale Tvdb ProviderId, got {}",
        series_after.provider_ids
    );
    assert!(
        series_after.provider_ids.get("Imdb").is_none(),
        "Identify must clear stale Imdb ProviderId, got {}",
        series_after.provider_ids
    );
    assert_eq!(series_after.tmdb_collection_id, None);

    let ep_after = emby_db::repo::items::get_by_id(&pool, ep_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        ep_after.provider_ids,
        json!({}),
        "Identify on Series must clear stale descendant Episode ProviderIds before re-scraping, got {}",
        ep_after.provider_ids
    );

    let locked = emby_db::repo::items::get_by_id(&pool, locked_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(locked.provider_ids, locked_ids);

    // A second identify merges a duplicate Series into this existing one.
    // Its original, unlocked episode must keep its corrected identity.
    let corrected = json!({"Tmdb": format!("{new_tmdb}:1:1")});
    emby_db::repo::items::update_metadata(
        &pool,
        ep_id,
        &emby_db::repo::items::MediaItemUpdate {
            provider_ids: Some(corrected.clone()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let duplicate = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            name: format!("Duplicate {suffix}"),
            item_type: "Series".into(),
            library_id: lib_id,
            date_created: Utc::now(),
            is_folder: true,
            is_synthetic: true,
            provider_ids: json!({}),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let duplicate_pub = emby_db::repo::items::get_by_id(&pool, duplicate)
        .await
        .unwrap()
        .unwrap()
        .public_id;
    let merged = app
        .post(&format!("/Items/RemoteSearch/Apply/{duplicate_pub}"))
        .header("X-Emby-Token", &token)
        .json(&json!({ "ProviderIds": { "Tmdb": new_tmdb } }))
        .send()
        .await
        .unwrap();
    assert_eq!(merged.status(), 204);
    assert!(
        emby_db::repo::items::get_by_id(&pool, duplicate)
            .await
            .unwrap()
            .is_none()
    );
    let episode = emby_db::repo::items::get_by_id(&pool, ep_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(episode.provider_ids, corrected);

    // Cleanup
    let _ = emby_db::repo::items::delete_many(&pool, &[ep_id, locked_id, series_id]).await;
    let _ = emby_db::repo::libraries::delete(&pool, lib_id).await;
    let _ = emby_db::repo::users::delete(&pool, admin_id).await;
}

/// Contract 2: Image upload must reject invalid/empty bodies with 400 and
/// append new Backdrops (index 0 -> index 1) when uploaded without an explicit index.
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn image_upload_validates_payload_and_appends_backdrops() {
    let app = TestApp::spawn().await;
    let pool = test_pool().await;
    let suffix = Uuid::new_v4().simple().to_string();

    let admin_id = emby_db::repo::users::insert(
        &pool,
        &format!("m4-img-admin-{suffix}"),
        "",
        &json!({ "IsAdministrator": true, "EnableAllFolders": true }),
        &json!({}),
    )
    .await
    .unwrap();
    let token = authenticate(
        &app,
        &format!("m4-img-admin-{suffix}"),
        &format!("img-{suffix}"),
    )
    .await;
    let lib_id = emby_db::repo::libraries::insert(
        &pool,
        &format!("M4 Img Lib {suffix}"),
        "movies",
        &json!(["/tmp/m4-img"]),
        &json!({}),
    )
    .await
    .unwrap();
    let movie_id = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            name: format!("Artwork Movie {suffix}"),
            sort_name: Some("artwork movie".into()),
            item_type: "Movie".into(),
            library_id: lib_id,
            path: Some(format!("/tmp/m4-img/{suffix}.mkv")),
            date_created: Utc::now(),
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

    // 1. Invalid / empty payloads must be rejected with 400 (never saved as .jpg)
    let download = format!("/Items/{movie_pub}/RemoteImages/Download");
    let waited = app
        .post(&format!("{download}?Wait=true&ImageUrl=invalid-url"))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap();
    assert_eq!(waited.status(), 400);
    assert!(waited.text().await.unwrap().contains("Invalid image URL"));
    let queued = app
        .post(&format!("{download}?ImageUrl=another-invalid-url"))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap();
    assert_eq!(queued.status(), 204);

    let invalid_resp = app
        .post(&format!("/Items/{movie_pub}/Images/Primary"))
        .header("X-Emby-Token", &token)
        .body(b"not-a-valid-image".to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(
        invalid_resp.status(),
        400,
        "Invalid image upload body must be rejected with 400"
    );

    let empty_resp = app
        .post(&format!("/Items/{movie_pub}/Images/Primary"))
        .header("X-Emby-Token", &token)
        .body(Vec::new())
        .send()
        .await
        .unwrap();
    assert_eq!(
        empty_resp.status(),
        400,
        "Empty image upload body must be rejected with 400"
    );

    // 2. Uploading two distinct Backdrops without an index must APPEND (0 then 1)
    let png1 = minimal_valid_png(10, 20, 30);
    let png2 = minimal_valid_png(200, 100, 50);
    let upload = |body: Vec<u8>| {
        app.post(&format!("/Items/{movie_pub}/Images/Backdrop"))
            .header("X-Emby-Token", &token)
            .body(body)
            .send()
    };
    let (first, second) = tokio::join!(upload(png1), upload(png2));
    assert_eq!(first.unwrap().status(), 204);
    assert_eq!(second.unwrap().status(), 204);
    let images: Value = app
        .get(&format!("/Items/{movie_pub}/Images"))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let backdrops: Vec<&Value> = images
        .as_array()
        .unwrap()
        .iter()
        .filter(|img| img["ImageType"] == "Backdrop")
        .collect();
    assert_eq!(
        backdrops.len(),
        2,
        "Uploading Backdrop without index must append instead of overwriting index 0: {images}"
    );

    assert_eq!(backdrops[0]["ImageIndex"], 0);
    assert_eq!(backdrops[1]["ImageIndex"], 1);
    let before = emby_db::repo::items::get_by_id(&pool, movie_id)
        .await
        .unwrap()
        .unwrap();
    let path = format!("/Items/{movie_pub}/Images/Backdrop/0");
    let deleted = app
        .delete(&path)
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap();
    assert_eq!(deleted.status(), 204);
    let after = emby_db::repo::items::get_by_id(&pool, movie_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        after.backdrop_image_tags,
        json!([before.backdrop_image_tags[1]])
    );
    let remaining =
        emby_db::repo::images::list_owner_images_ordered(&pool, "Entity", after.entity_id)
            .await
            .unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].image_index, 0);
    assert_eq!(backdrops[1]["Path"], remaining[0].path);
    let response = app
        .get(&path)
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        upload(minimal_valid_png(1, 2, 3)).await.unwrap().status(),
        204
    );
    let replaced = emby_db::repo::items::get_by_id(&pool, movie_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        replaced.backdrop_image_tags[0],
        after.backdrop_image_tags[0]
    );
    assert_eq!(replaced.backdrop_image_tags.as_array().unwrap().len(), 2);

    // Cleanup
    let _ = emby_db::repo::items::delete(&pool, movie_id).await;
    let _ = emby_db::repo::libraries::delete(&pool, lib_id).await;
    let _ = emby_db::repo::users::delete(&pool, admin_id).await;
}

#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn manual_metadata_edits_preserve_omissions_and_replace_provider_bindings() {
    use emby_db::repo::items::{self, MediaItemInsert, MediaItemUpdate};

    let app = TestApp::spawn().await;
    let pool = test_pool().await;
    let suffix = Uuid::new_v4().simple().to_string();
    let username = format!("metadata-admin-{suffix}");
    let admin_id = emby_db::repo::users::insert(
        &pool,
        &username,
        "",
        &json!({ "IsAdministrator": true, "EnableAllFolders": true }),
        &json!({}),
    )
    .await
    .unwrap();
    let token = authenticate(&app, &username, &format!("edit-{suffix}")).await;
    let lib_id = emby_db::repo::libraries::insert(
        &pool,
        &format!("Metadata {suffix}"),
        "tvshows",
        &json!(["/tmp/metadata"]),
        &json!({}),
    )
    .await
    .unwrap();
    let people = json!([{ "Name": "Guest", "Type": "Actor", "Role": "Detective" }]);
    let id = items::insert(
        &pool,
        &MediaItemInsert {
            name: "Original".into(),
            item_type: "Episode".into(),
            library_id: lib_id,
            path: Some(format!("/tmp/metadata/{suffix}.mkv")),
            date_created: Utc::now(),
            production_year: Some(2021),
            community_rating: Some(8.5),
            media_sources: json!([]),
            media_streams: json!([]),
            image_tags: json!({}),
            backdrop_image_tags: json!([]),
            genres: json!([]),
            studios: json!([]),
            tags: json!([]),
            chapters: json!([]),
            external_urls: json!([]),
            remote_trailers: json!([]),
            extra_data: json!({}),
            people: people.clone(),
            locked_fields: json!(["Overview"]),
            provider_ids: json!({ "Custom": "existing" }),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    // Scraper updates must still merge with the existing object.
    items::update_metadata(
        &pool,
        id,
        &MediaItemUpdate {
            provider_ids: Some(json!({ "Tmdb": "123", "Imdb": "tt-old", "Tvdb": "456" })),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let before = items::get_by_id(&pool, id).await.unwrap().unwrap();
    assert_eq!(before.provider_ids["Custom"], "existing");
    let edit = |body: Value| {
        app.post(&format!("/Items/{}", before.public_id))
            .header("X-Emby-Token", &token)
            .json(&body)
            .send()
    };
    let response = edit(json!({ "Name": "Edited" })).await.unwrap();
    assert_eq!(response.status(), 204);
    let renamed = items::get_by_id(&pool, id).await.unwrap().unwrap();
    assert_eq!(renamed.name, "Edited");
    assert_eq!(renamed.people, people);
    assert_eq!(renamed.locked_fields, json!(["Overview"]));
    assert_eq!(renamed.provider_ids, before.provider_ids);
    assert_eq!(renamed.production_year, Some(2021));
    assert_eq!(renamed.community_rating, Some(8.5));

    let replacement = json!({ "Tmdb": "123", "Imdb": "tt-new" });
    let response = edit(json!({ "ProductionYear": null, "ProviderIds": replacement }))
        .await
        .unwrap();
    assert_eq!(response.status(), 204);
    let updated = items::get_by_id(&pool, id).await.unwrap().unwrap();
    assert_eq!(updated.production_year, None);
    assert_eq!(updated.community_rating, Some(8.5));
    assert_eq!(updated.provider_ids, replacement);
    let bindings = || {
        sqlx::query_scalar::<_, String>(
            "SELECT external_id FROM media_entity_provider_ids
             WHERE entity_id = $1 ORDER BY provider",
        )
        .bind(before.entity_id)
        .fetch_all(&pool)
    };
    assert_eq!(bindings().await.unwrap(), ["tt-new", "123"]);

    let response = edit(json!({ "CommunityRating": null, "ProviderIds": {} }))
        .await
        .unwrap();
    assert_eq!(response.status(), 204);
    let cleared = items::get_by_id(&pool, id).await.unwrap().unwrap();
    assert_eq!(cleared.community_rating, None);
    assert_eq!(cleared.provider_ids, json!({}));
    assert!(bindings().await.unwrap().is_empty());
    assert_eq!(cleared.people, people);
    assert_eq!(cleared.locked_fields, json!(["Overview"]));

    let _ = items::delete(&pool, id).await;
    let _ = emby_db::repo::libraries::delete(&pool, lib_id).await;
    let _ = emby_db::repo::users::delete(&pool, admin_id).await;
}

/// Contract 3: `POST /Items/{collection_id}/Refresh` must respect `is_locked`
/// and NOT wipe a locked collection's custom name, overview, or ProviderIds.
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn collection_refresh_respects_lock_data() {
    let app = TestApp::spawn().await;
    let pool = test_pool().await;
    let suffix = Uuid::new_v4().simple().to_string();

    let admin_id = emby_db::repo::users::insert(
        &pool,
        &format!("m4-col-admin-{suffix}"),
        "",
        &json!({ "IsAdministrator": true, "EnableAllFolders": true }),
        &json!({}),
    )
    .await
    .unwrap();
    let token = authenticate(
        &app,
        &format!("m4-col-admin-{suffix}"),
        &format!("col-{suffix}"),
    )
    .await;

    let col_id =
        emby_db::repo::collections::insert(&pool, &format!("Original {suffix}"), None, false)
            .await
            .unwrap();
    emby_db::repo::collections::update_manual_metadata(
        &pool,
        col_id,
        Some(&format!("Locked Custom BoxSet {suffix}")),
        Some("Custom overview"),
        true,
        Some(&json!({ "Tmdb": "12345" })),
        Some(true),
    )
    .await
    .unwrap();
    let col_pub = emby_db::repo::collections::get_by_id(&pool, col_id)
        .await
        .unwrap()
        .unwrap()
        .public_id;

    let resp = app
        .post(&format!("/Items/{col_pub}/Refresh"))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 204);

    let after = emby_db::repo::collections::get_by_id(&pool, col_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after.name, format!("Locked Custom BoxSet {suffix}"));
    assert_eq!(after.overview.as_deref(), Some("Custom overview"));
    assert_eq!(after.provider_ids["Tmdb"], "12345");
    assert!(after.is_locked);

    let other_ids = json!({ "Custom": "manual" });
    emby_db::repo::collections::update_manual_metadata(
        &pool,
        col_id,
        None,
        None,
        false,
        Some(&other_ids),
        Some(false),
    )
    .await
    .unwrap();
    let response = app
        .post(&format!("/Items/{col_pub}/Refresh?ReplaceAllMetadata=true"))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 204);
    let unlocked = emby_db::repo::collections::get_by_id(&pool, col_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(unlocked.name, after.name);
    assert_eq!(unlocked.overview, after.overview);
    assert_eq!(unlocked.provider_ids, other_ids);

    // Cleanup
    let _ = emby_db::repo::collections::delete(&pool, col_id).await;
    let _ = emby_db::repo::users::delete(&pool, admin_id).await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL (run with --include-ignored)"]
async fn test_rendered_image_cache_respects_source_mime_and_head_prunes_missing_file() {
    let app = TestApp::spawn().await;
    let pool = test_pool().await;
    let suffix = Uuid::new_v4().simple().to_string();

    let admin_name = format!("m4-img-admin-{suffix}");
    let admin_id = emby_db::repo::users::insert(
        &pool,
        &admin_name,
        "",
        &json!({ "IsAdministrator": true, "EnableAllFolders": true }),
        &json!({}),
    )
    .await
    .unwrap();
    let admin_token = authenticate(&app, &admin_name, &format!("img-a-{suffix}")).await;

    let user_name = format!("m4-img-user-{suffix}");
    let user_id = emby_db::repo::users::insert(
        &pool,
        &user_name,
        "",
        &json!({ "IsAdministrator": false, "EnableAllFolders": true }),
        &json!({}),
    )
    .await
    .unwrap();
    let user_token = authenticate(&app, &user_name, &format!("img-u-{suffix}")).await;

    let library_id = emby_db::repo::libraries::insert(
        &pool,
        &format!("ImgLib {suffix}"),
        "movies",
        &json!(["/tmp/m4-img-lib"]),
        &json!({}),
    )
    .await
    .unwrap();
    let item_id = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            name: format!("ImgMovie {suffix}"),
            sort_name: Some("imgmovie".into()),
            item_type: "Movie".into(),
            library_id,
            date_created: Utc::now(),
            is_folder: false,
            is_synthetic: false,
            path: Some(format!("/tmp/m4-img-lib/ImgMovie-{suffix}.mkv")),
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
    let item = emby_db::repo::items::get_by_id(&pool, item_id)
        .await
        .unwrap()
        .unwrap();

    // 1. Non-admin users must NOT be allowed to call RemoteSearch endpoints.
    for endpoint in [
        "/Items/RemoteSearch/Movie",
        "/Items/RemoteSearch/Series",
        "/Items/RemoteSearch/Person",
        "/Items/RemoteSearch/BoxSet",
    ] {
        let resp = app
            .post(endpoint)
            .header("X-Emby-Token", &user_token)
            .json(&json!({ "SearchInfo": { "Name": "Inception" } }))
            .send()
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            403,
            "non-admin must receive 403 on {endpoint}"
        );
    }

    // 2. Upload a PNG using lowercase `primary` — must normalize to `Primary`
    //    and be retrievable via PascalCase `/Images/Primary` without duplicates.
    let png_bytes = minimal_valid_png(12, 180, 220);
    let upload = app
        .post(&format!("/Items/{}/Images/primary", item.public_id))
        .header("X-Emby-Token", &admin_token)
        .header("Content-Type", "image/png")
        .body(png_bytes)
        .send()
        .await
        .unwrap();
    assert_eq!(upload.status(), 204);

    let stored =
        emby_db::repo::images::get_owner_image(&pool, "Entity", item.entity_id, "Primary", 0)
            .await
            .unwrap()
            .expect("lowercase 'primary' upload must normalize to canonical 'Primary' row");

    // 3. Prime rendered cache with explicit format=jpg, then request default
    //    format for the same maxWidth. Default MUST still serve image/png!
    let jpg_resp = app
        .get(&format!(
            "/Items/{}/Images/Primary?maxWidth=64&format=jpg",
            item.public_id
        ))
        .header("X-Emby-Token", &admin_token)
        .send()
        .await
        .unwrap();
    assert_eq!(jpg_resp.status(), 200);
    assert_eq!(
        jpg_resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("image/jpeg")
    );

    let default_resp = app
        .get(&format!(
            "/Items/{}/Images/Primary?maxWidth=64",
            item.public_id
        ))
        .header("X-Emby-Token", &admin_token)
        .send()
        .await
        .unwrap();
    assert_eq!(default_resp.status(), 200);
    assert_eq!(
        default_resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("image/png"),
        "PNG source requested without explicit format must not reuse a cached JPEG variant"
    );

    // 4. Upload a Logo, delete its backing blob on disk, and send HEAD with an
    //    uncached render dimension. HEAD must return 404 (not 500) and prune the row.
    let logo_upload = app
        .post(&format!("/Items/{}/Images/logo", item.public_id))
        .header("X-Emby-Token", &admin_token)
        .header("Content-Type", "image/png")
        .body(minimal_valid_png(40, 90, 210))
        .send()
        .await
        .unwrap();
    assert_eq!(logo_upload.status(), 204);
    let stored_logo =
        emby_db::repo::images::get_owner_image(&pool, "Entity", item.entity_id, "Logo", 0)
            .await
            .unwrap()
            .expect("lowercase 'logo' upload must normalize to canonical 'Logo' row");
    tokio::fs::remove_file(&stored_logo.path).await.unwrap();
    let head_resp = app
        .client
        .head(format!(
            "{}/Items/{}/Images/Logo?maxWidth=48",
            app.base_url, item.public_id
        ))
        .header("X-Emby-Token", &admin_token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        head_resp.status(),
        404,
        "HEAD for a rendered Logo whose source file disappeared must return 404, not 500"
    );
    let after_head =
        emby_db::repo::images::get_owner_image(&pool, "Entity", item.entity_id, "Logo", 0)
            .await
            .unwrap();
    assert!(
        after_head.is_none(),
        "HEAD on missing rendered source file must clean up the stale DB image row"
    );
    let _ = tokio::fs::remove_file(&stored.path).await;

    let _ = emby_db::repo::libraries::delete(&pool, library_id).await;
    let _ = emby_db::repo::users::delete(&pool, user_id).await;
    let _ = emby_db::repo::users::delete(&pool, admin_id).await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL (run with --include-ignored)"]
async fn test_season_scrape_sets_index_number_and_conflicting_nfo_drops_stale_provider_ids() {
    let pool = test_pool().await;
    let suffix = Uuid::new_v4().simple().to_string();
    let temp = tempfile::tempdir().unwrap();
    let cache_dir = temp.path().join("cache");
    tokio::fs::create_dir_all(&cache_dir).await.unwrap();

    // 1. Season scrape via local season.nfo must set index_number = 2 and keep
    //    parent_index_number = NULL (never corrupt parent_index_number).
    let tv_lib_id = emby_db::repo::libraries::insert(
        &pool,
        &format!("M4 Season Lib {suffix}"),
        "tvshows",
        &json!([temp.path().to_string_lossy()]),
        &json!({}),
    )
    .await
    .unwrap();
    let series_id = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            name: format!("Test Show {suffix}"),
            sort_name: Some("test show".into()),
            item_type: "Series".into(),
            library_id: tv_lib_id,
            date_created: Utc::now(),
            is_folder: true,
            is_synthetic: true,
            provider_ids: json!({ "Tmdb": "1396" }),
            media_sources: json!([]),
            media_streams: json!([]),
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
    let season_dir = temp.path().join("Season 2");
    tokio::fs::create_dir_all(&season_dir).await.unwrap();
    let season_nfo = season_dir.join("season.nfo");
    tokio::fs::write(
        &season_nfo,
        r#"<?xml version="1.0" encoding="UTF-8"?>
<season>
  <title>Season 2: Rise &amp; Fall</title>
  <season>2</season>
  <plot>Second season overview.</plot>
  <tmdbid>3573</tmdbid>
</season>"#,
    )
    .await
    .unwrap();
    let season_id = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            name: "Season 2".into(),
            sort_name: Some("0002-season 2".into()),
            item_type: "Season".into(),
            library_id: tv_lib_id,
            parent_id: Some(series_id),
            series_id: Some(series_id),
            index_number: None,
            parent_index_number: None,
            path: Some(season_dir.to_string_lossy().into_owned()),
            date_created: Utc::now(),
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

    let opts = emby_metadata::scraper::ScrapeOptions {
        read_local_metadata: true,
        save_local_metadata: false,
        ..Default::default()
    };
    emby_metadata::scraper::scrape_item_full(
        &pool,
        season_id,
        "Season 2",
        None,
        "Season",
        &[],
        Some(&season_dir),
        Some(&season_nfo),
        &[],
        &cache_dir,
        Some("zh-CN"),
        None,
        &opts,
    )
    .await
    .unwrap();
    let scraped_season = emby_db::repo::items::get_by_id(&pool, season_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        scraped_season.index_number,
        Some(2),
        "Season scrape must populate index_number from season_number"
    );
    assert_eq!(
        scraped_season.parent_index_number, None,
        "Season scrape must NOT corrupt parent_index_number with season_number"
    );
    assert_eq!(scraped_season.name, "Season 2: Rise & Fall");

    // 2. Conflicting local NFO re-identification on a Movie must drop stale
    //    DB Imdb/Tvdb IDs from the old misidentified title.
    let movie_lib_id = emby_db::repo::libraries::insert(
        &pool,
        &format!("M4 Movie Lib {suffix}"),
        "movies",
        &json!([temp.path().to_string_lossy()]),
        &json!({}),
    )
    .await
    .unwrap();
    let movie_path = temp.path().join("Movie.mkv");
    let movie_nfo = temp.path().join("Movie.nfo");
    tokio::fs::write(&movie_path, b"fake").await.unwrap();
    tokio::fs::write(
        &movie_nfo,
        r#"<?xml version="1.0" encoding="UTF-8"?>
<movie>
  <title>Corrected Movie B</title>
  <year>2022</year>
  <plot>New corrected plot.</plot>
  <tmdbid>200</tmdbid>
</movie>"#,
    )
    .await
    .unwrap();
    let movie_id = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            name: "Wrong Movie A".into(),
            sort_name: Some("wrong movie a".into()),
            item_type: "Movie".into(),
            library_id: movie_lib_id,
            path: Some(movie_path.to_string_lossy().into_owned()),
            date_created: Utc::now(),
            is_folder: false,
            is_synthetic: false,
            provider_ids: json!({
                "Tmdb": "100",
                "Tvdb": "555",
                "Imdb": "tt0000100"
            }),
            media_sources: json!([]),
            media_streams: json!([]),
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

    emby_metadata::scraper::scrape_item_full(
        &pool,
        movie_id,
        "Wrong Movie A",
        Some(2020),
        "Movie",
        &[],
        Some(&movie_path),
        Some(&movie_nfo),
        &[],
        &cache_dir,
        Some("zh-CN"),
        None,
        &opts,
    )
    .await
    .unwrap();
    let rescrape = emby_db::repo::items::get_by_id(&pool, movie_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(rescrape.provider_ids["Tmdb"], "200");
    assert!(
        rescrape.provider_ids.get("Tvdb").is_none(),
        "stale Tvdb ID from old misidentified movie must be cleared on conflicting NFO: {:?}",
        rescrape.provider_ids
    );
    assert!(
        rescrape.provider_ids.get("Imdb").is_none(),
        "stale Imdb ID from old misidentified movie must be cleared on conflicting NFO: {:?}",
        rescrape.provider_ids
    );

    let _ = emby_db::repo::libraries::delete(&pool, tv_lib_id).await;
    let _ = emby_db::repo::libraries::delete(&pool, movie_lib_id).await;
}
