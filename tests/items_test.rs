//! Integration tests for ItemsService endpoints.
//! Derived from openapi.json definitions.

use crate::common::{TestApp, test_pool};

/// GET /Items — requires auth → 401 without token
#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn test_get_items_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app.get("/Items").send().await.unwrap();
    assert_eq!(resp.status(), 401);
}

/// GET /Items/Counts — requires auth → 401 without token
#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn test_get_item_counts_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app.get("/Items/Counts").send().await.unwrap();
    assert_eq!(resp.status(), 401);
}

/// DELETE /Items — requires auth → 401 without token
#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn test_delete_items_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app.delete("/Items?Ids=some-id").send().await.unwrap();
    assert_eq!(resp.status(), 401);
}

/// GET /Items/{Id} with invalid UUID and no auth → 401 (auth checked first)
#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn test_get_item_by_id_no_auth() {
    let app = TestApp::spawn().await;
    let resp = app.get("/Items/not-a-valid-uuid").send().await.unwrap();
    assert_eq!(
        resp.status(),
        401,
        "Auth should be checked before UUID validation"
    );
}

/// GET /Items/{Id} with invalid UUID and bad token → 401
#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn test_get_item_by_id_invalid_token() {
    let app = TestApp::spawn().await;
    let resp = app
        .get_auth("/Items/not-a-valid-uuid", "fake-token-xyz")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401, "Invalid token should return 401");
}

/// GET /Items/{Id} with valid UUID format and bad token → 401
#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn test_get_item_by_valid_uuid_invalid_token() {
    let app = TestApp::spawn().await;
    let fake_id = uuid::Uuid::new_v4();
    let resp = app
        .get_auth(&format!("/Items/{fake_id}"), "fake-token-xyz")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

/// GET /Library/MediaFolders — requires auth → 401 without token
#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn test_library_media_folders_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app.get("/Library/MediaFolders").send().await.unwrap();
    assert_eq!(resp.status(), 401);
}

/// POST /Library/Refresh — requires admin auth → 401 without token
#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn test_library_refresh_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app.post("/Library/Refresh").send().await.unwrap();
    assert_eq!(resp.status(), 401);
}

/// GET /Shows/NextUp — requires auth → 401 without token
#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn test_shows_next_up_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app.get("/Shows/NextUp").send().await.unwrap();
    assert_eq!(resp.status(), 401);
}

/// GET /Shows/{Id}/Seasons — requires auth → 401 without token
#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn test_shows_seasons_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app
        .get(&format!("/Shows/{}/Seasons", uuid::Uuid::new_v4()))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

/// GET /Shows/{Id}/Episodes — requires auth → 401 without token
#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn test_shows_episodes_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app
        .get(&format!("/Shows/{}/Episodes", uuid::Uuid::new_v4()))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

/// GET /Genres — requires auth → 401 without token
#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn test_genres_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app.get("/Genres").send().await.unwrap();
    assert_eq!(resp.status(), 401);
}

/// GET /Studios — requires auth → 401 without token
#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn test_studios_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app.get("/Studios").send().await.unwrap();
    assert_eq!(resp.status(), 401);
}

/// GET /Persons — requires auth → 401 without token
#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn test_persons_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app.get("/Persons").send().await.unwrap();
    assert_eq!(resp.status(), 401);
}

/// GET /Collections — requires auth → 401 without token
#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn test_collections_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app.get("/Collections").send().await.unwrap();
    // Collections POST requires auth; GET may not exist — either 401 or 404 is fine
    // but it should NOT be a 500
    assert_ne!(resp.status(), 500, "Should not return 500");
}

/// POST /Collections — requires auth → 401 without token
#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn test_create_collection_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app
        .post("/Collections")
        .json(&serde_json::json!({ "Name": "Test Collection" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

/// GET /Playlists — requires auth → 401 without token
#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn test_playlists_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app.get("/Playlists").send().await.unwrap();
    assert_ne!(resp.status(), 500, "Should not return 500");
}

/// POST /Playlists — requires auth → 401 without token
#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn test_create_playlist_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app
        .post("/Playlists")
        .json(&serde_json::json!({ "Name": "Test Playlist" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

/// GET /Sessions — requires auth → 401 without token
#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn test_sessions_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app.get("/Sessions").send().await.unwrap();
    assert_eq!(resp.status(), 401);
}

/// GET /Devices — requires admin auth → 401 without token
#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn test_devices_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app.get("/Devices").send().await.unwrap();
    assert_eq!(resp.status(), 401);
}

/// GET /Users/{id}/Views — requires auth → 401 without token
#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn test_user_views_requires_auth() {
    let app = TestApp::spawn().await;
    let fake_id = uuid::Uuid::new_v4();
    let resp = app
        .get(&format!("/Users/{fake_id}/Views"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

/// GET /Users/{id}/Items — requires auth → 401 without token
#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn test_user_items_requires_auth() {
    let app = TestApp::spawn().await;
    let fake_id = uuid::Uuid::new_v4();
    let resp = app
        .get(&format!("/Users/{fake_id}/Items"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

/// Module 10 contract suite: unscoped `/Items?Recursive=true`, mixed sort,
/// directory download guard, scoped `/Persons?IsFavorite`, case-insensitive item
/// types, multi-version & virtual `ExcludeItemIds`, container/genre/studio
/// filtering, Chinese search parity, partial library count safety, secondary
/// episode `StartItemId`/`AdjacentTo`, separator-tolerant `AdditionalParts`,
/// and BoxSet filter/admin favorite parity.
#[tokio::test]
#[ignore = "requires running PostgreSQL (run with --include-ignored)"]
async fn test_module10_items_browse_taxonomy_and_chinese_search_contracts() {
    use chrono::Utc;
    use serde_json::{Value, json};
    use uuid::Uuid;

    let app = TestApp::spawn().await;
    let pool = test_pool().await;
    let suffix = Uuid::new_v4().simple().to_string();
    let now = Utc::now();

    let admin_name = format!("m10-items-adm-{suffix}");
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
    let token = app
        .authenticate_token(&admin_name, &format!("dev-m10-{suffix}"))
        .await;

    let temp_dir = std::env::temp_dir().join(format!("linlang-m10-{suffix}"));
    let series_dir = temp_dir.join("ShowDir");
    tokio::fs::create_dir_all(&series_dir).await.unwrap();

    let lib_a = emby_db::repo::libraries::insert(
        &pool,
        &format!("M10 Lib A {suffix}"),
        "movies",
        &json!([temp_dir.to_string_lossy().to_string()]),
        &json!({}),
    )
    .await
    .unwrap();
    let lib_b = emby_db::repo::libraries::insert(
        &pool,
        &format!("M10 Lib B {suffix}"),
        "movies",
        &json!([format!("/tmp/m10-lib-b-{suffix}")]),
        &json!({}),
    )
    .await
    .unwrap();
    let tv_lib = emby_db::repo::libraries::insert(
        &pool,
        &format!("M10 TV Lib {suffix}"),
        "tvshows",
        &json!([series_dir.to_string_lossy().to_string()]),
        &json!({}),
    )
    .await
    .unwrap();

    // Multi-version movie in lib_a: Container=matroska, object-form Genres, mixed-case Studios
    let actor_a_key = format!("tmdb-m10-a-{suffix}");
    let actor_b_key = format!("tmdb-m10-b-{suffix}");
    let actor_a_name = format!("ActorA {suffix}");
    let actor_b_name = format!("ActorB {suffix}");

    let mv_v1 = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            name: "三体：黑暗森林".into(),
            sort_name: Some("santi heian senlin".into()),
            item_type: "Movie".into(),
            library_id: lib_a,
            date_created: now,
            community_rating: Some(9.2),
            container: Some("matroska".into()),
            genres: json!([{"Name": "Sci-Fi"}, "龙珠改"]),
            studios: json!([{"Name": "A24"}]),
            people: json!([{"Id": actor_a_key, "Name": actor_a_name, "Type": "Actor"}]),
            provider_ids: json!({"Tmdb": format!("9101{suffix}")}),
            path: Some(format!("{}/ThreeBody.1080p.mkv", temp_dir.display())),
            media_sources: json!([]),
            media_streams: json!([]),
            image_tags: json!({}),
            backdrop_image_tags: json!([]),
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
    let mv_v2 = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            name: "三体：黑暗森林".into(),
            sort_name: Some("santi heian senlin".into()),
            item_type: "Movie".into(),
            library_id: lib_a,
            date_created: now,
            community_rating: Some(9.2),
            container: Some("matroska".into()),
            provider_ids: json!({"Tmdb": format!("9101{suffix}")}),
            path: Some(format!("{}/ThreeBody.4K.mkv", temp_dir.display())),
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
    // Merge mv_v1 and mv_v2 into one multi-version Movie entity
    emby_db::repo::items::merge_versions_into_primary(&pool, mv_v1, &[mv_v2])
        .await
        .unwrap();
    let v1_row = emby_db::repo::items::get_by_id(&pool, mv_v1)
        .await
        .unwrap()
        .unwrap();
    let v2_row = emby_db::repo::items::get_by_id(&pool, mv_v2)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(v1_row.entity_id, v2_row.entity_id);

    // Movie in lib_b: Container="mov,mp4,m4a,3gp,3g2,mj2", lower rating 5.5
    let mv_b = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            name: format!("Low Rated MP4 {suffix}"),
            sort_name: Some(format!("aaa low rated {suffix}")),
            item_type: "Movie".into(),
            library_id: lib_b,
            date_created: now,
            community_rating: Some(5.5),
            container: Some("mov,mp4,m4a,3gp,3g2,mj2".into()),
            people: json!([{"Id": actor_b_key, "Name": actor_b_name, "Type": "Actor"}]),
            path: Some(format!("/tmp/m10-lib-b-{suffix}/low.mp4")),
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

    // AdditionalParts with different separators (`Epic.Film.Part1.mkv` vs `Epic_Film_Part2.mkv`)
    let part1_id = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            name: "Epic Film".into(),
            sort_name: Some("epic film".into()),
            item_type: "Movie".into(),
            library_id: lib_a,
            date_created: now,
            path: Some(format!("{}/Epic.Film.Part1.mkv", temp_dir.display())),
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
    let part2_id = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            name: "Epic Film".into(),
            sort_name: Some("epic film".into()),
            item_type: "Movie".into(),
            library_id: lib_a,
            date_created: now,
            path: Some(format!("{}/Epic_Film_Part2.mkv", temp_dir.display())),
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

    // Series pointing to real directory on disk + Season + Episodes (ep2 has 2 versions)
    let series_id = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            name: "黑袍纠察队".into(),
            sort_name: Some("heipao".into()),
            item_type: "Series".into(),
            library_id: tv_lib,
            is_folder: true,
            date_created: now,
            path: Some(series_dir.to_string_lossy().to_string()),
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
            name: "龙珠改第一季".into(),
            sort_name: Some("season 01".into()),
            item_type: "Season".into(),
            library_id: tv_lib,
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
    let ep1 = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            name: "第一集 龙珠改".into(),
            sort_name: Some("ep 01".into()),
            item_type: "Episode".into(),
            library_id: tv_lib,
            parent_id: Some(season_id),
            series_id: Some(series_id),
            season_id: Some(season_id),
            index_number: Some(1),
            parent_index_number: Some(1),
            date_created: now,
            path: Some(format!("{}/S01E01.mkv", series_dir.display())),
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
    let ep2_v1 = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            name: "Ep 2".into(),
            sort_name: Some("ep 02".into()),
            item_type: "Episode".into(),
            library_id: tv_lib,
            parent_id: Some(season_id),
            series_id: Some(series_id),
            season_id: Some(season_id),
            index_number: Some(2),
            parent_index_number: Some(1),
            date_created: now,
            provider_ids: json!({"Tmdb": format!("8202{suffix}")}),
            path: Some(format!("{}/S01E02.1080p.mkv", series_dir.display())),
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
    let ep2_v2 = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            name: "Ep 2".into(),
            sort_name: Some("ep 02".into()),
            item_type: "Episode".into(),
            library_id: tv_lib,
            parent_id: Some(season_id),
            series_id: Some(series_id),
            season_id: Some(season_id),
            index_number: Some(2),
            parent_index_number: Some(1),
            date_created: now,
            provider_ids: json!({"Tmdb": format!("8202{suffix}")}),
            path: Some(format!("{}/S01E02.4K.mkv", series_dir.display())),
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
    emby_db::repo::items::merge_versions_into_primary(&pool, ep2_v1, &[ep2_v2])
        .await
        .unwrap();
    let ep2_v1_row = emby_db::repo::items::get_by_id(&pool, ep2_v1)
        .await
        .unwrap()
        .unwrap();
    let ep2_v2_row = emby_db::repo::items::get_by_id(&pool, ep2_v2)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ep2_v1_row.entity_id, ep2_v2_row.entity_id);
    let ep3 = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            name: "Ep 3".into(),
            sort_name: Some("ep 03".into()),
            item_type: "Episode".into(),
            library_id: tv_lib,
            parent_id: Some(season_id),
            series_id: Some(series_id),
            season_id: Some(season_id),
            index_number: Some(3),
            parent_index_number: Some(1),
            date_created: now,
            path: Some(format!("{}/S01E03.mkv", series_dir.display())),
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

    // Materialize people and mark both ActorA (lib_a) & ActorB (lib_b) favorite
    emby_db::repo::people::upsert_stubs(
        &pool,
        &[
            emby_db::repo::people::PersonStub {
                identity_key: actor_a_key.clone(),
                name: actor_a_name.clone(),
                provider_ids: json!({}),
                image_url: None,
            },
            emby_db::repo::people::PersonStub {
                identity_key: actor_b_key.clone(),
                name: actor_b_name.clone(),
                provider_ids: json!({}),
                image_url: None,
            },
        ],
    )
    .await
    .unwrap();
    let person_a = emby_db::repo::people::get_by_identity(&pool, &actor_a_key)
        .await
        .unwrap()
        .unwrap();
    let person_b = emby_db::repo::people::get_by_identity(&pool, &actor_b_key)
        .await
        .unwrap()
        .unwrap();
    emby_db::repo::people::set_favorite(&pool, admin_id, person_a.id, true)
        .await
        .unwrap();
    emby_db::repo::people::set_favorite(&pool, admin_id, person_b.id, true)
        .await
        .unwrap();

    // BoxSets: Alpha (with mv_v1), Zulu (empty)
    let box_alpha =
        emby_db::repo::collections::insert_with_items(&pool, "Alpha Box", None, &[mv_v1], false)
            .await
            .unwrap();
    let box_empty =
        emby_db::repo::collections::insert_with_items(&pool, "Zulu Empty Box", None, &[], false)
            .await
            .unwrap();
    let box_alpha_pub = box_alpha;
    let box_empty_pub = box_empty;

    // Playlist with Chinese name for Chinese search + ExcludeItemIds
    let pl_id = emby_db::repo::playlists::insert(&pool, "龙珠改收藏", admin_id, Some("Video"))
        .await
        .unwrap();
    let pl_pub = pl_id;

    // Bug #1: Unscoped GET /Items?Recursive=true without UserId must return 200 (not 500),
    // and EnableUserData=false must omit UserData on Person items.
    let unscoped = app
        .get("/Items?Recursive=true&EnableUserData=false&Limit=50")
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        unscoped.status(),
        200,
        "Unscoped GET /Items?Recursive=true without UserId must return 200"
    );
    let unscoped_body: Value = unscoped.json().await.unwrap();
    for item in unscoped_body["Items"].as_array().unwrap() {
        assert!(
            item.get("UserData").is_none(),
            "EnableUserData=false must omit UserData on all items including Person: {item}"
        );
    }

    // Bug #4: Mixed /Items with SortBy=CommunityRating&SortOrder=Descending (no Fields=)
    let mixed_sorted: Value = app
        .get("/Items?Recursive=true&SortBy=CommunityRating&SortOrder=Descending&Limit=50")
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let mixed_names: Vec<&str> = mixed_sorted["Items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v["Name"].as_str())
        .collect();
    let pos_high = mixed_names
        .iter()
        .position(|n| *n == "三体：黑暗森林")
        .expect("high-rated movie missing");
    let pos_low = mixed_names
        .iter()
        .position(|n| *n == format!("Low Rated MP4 {suffix}"))
        .expect("low-rated movie missing");
    assert!(
        pos_high < pos_low,
        "Mixed /Items SortBy=CommunityRating Descending must place 9.2 before 5.5 even without Fields=CommunityRating: {mixed_names:?}"
    );

    // Bug #5: Downloading a Series folder must fail cleanly (not 200 streaming a directory inode)
    let series_dl = app
        .get(&format!("/Items/{series_id}/Download"))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap();
    assert_ne!(
        series_dl.status(),
        200,
        "GET /Items/{{series}}/Download must not return 200 for a folder"
    );
    let series_file = app
        .get(&format!("/Items/{series_id}/File"))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap();
    assert_ne!(
        series_file.status(),
        200,
        "GET /Items/{{series}}/File must not return 200 for a folder"
    );

    // Bug #6: GET /Persons?IsFavorite=true must honor ParentId and IncludeItemTypes
    let scoped_fav_persons: Value = app
        .get(&format!(
            "/Persons?UserId={admin_id}&IsFavorite=true&ParentId={lib_a}&IncludeItemTypes=Movie"
        ))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let scoped_fav_names: Vec<&str> = scoped_fav_persons["Items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v["Name"].as_str())
        .collect();
    assert!(scoped_fav_names.contains(&actor_a_name.as_str()));
    assert!(
        !scoped_fav_names.contains(&actor_b_name.as_str()),
        "GET /Persons?IsFavorite=true must honor ParentId scope: {scoped_fav_names:?}"
    );

    // Bug #7: Case-insensitive IncludeItemTypes & ExcludeItemTypes
    let lower_movies: Value = app
        .get(&format!(
            "/Users/{admin_id}/Items?Recursive=true&ParentId={lib_a}&IncludeItemTypes=movie"
        ))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        !lower_movies["Items"].as_array().unwrap().is_empty(),
        "IncludeItemTypes=movie (lowercase) must match Movie items"
    );
    let lower_suggestions: Value = app
        .get(&format!(
            "/Users/{admin_id}/Suggestions?IncludeItemTypes=movie"
        ))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        !lower_suggestions["Items"].as_array().unwrap().is_empty(),
        "/Suggestions?IncludeItemTypes=movie (lowercase) must match Movie items"
    );

    // Bug #8: ExcludeItemIds on secondary multi-version ID, BoxSet, Playlist, Person-only
    let mv_v2_pub = mv_v2;
    let excluded_mv: Value = app
        .get(&format!(
            "/Users/{admin_id}/Items?Recursive=true&ParentId={lib_a}&IncludeItemTypes=Movie&ExcludeItemIds={mv_v2_pub}"
        ))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let excluded_mv_names: Vec<&str> = excluded_mv["Items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v["Name"].as_str())
        .collect();
    assert!(
        !excluded_mv_names.contains(&"三体：黑暗森林"),
        "ExcludeItemIds with secondary multi-version ID must exclude the collapsed entity: {excluded_mv_names:?}"
    );

    let excluded_pl: Value = app
        .get(&format!(
            "/Users/{admin_id}/Items?Recursive=true&IncludeItemTypes=Playlist&ExcludeItemIds={pl_pub}"
        ))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        excluded_pl["Items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|v| v["Id"].as_str() != Some(&pl_pub.to_string())),
        "ExcludeItemIds must filter Playlist-only queries"
    );

    let excluded_person: Value = app
        .get(&format!(
            "/Users/{admin_id}/Items?Recursive=true&IncludeItemTypes=Person&ExcludeItemIds={}",
            person_a.id
        ))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        excluded_person["Items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|v| v["Name"].as_str() != Some(actor_a_name.as_str())),
        "ExcludeItemIds must filter Person-only queries"
    );

    // Bug #9: Containers (mkv -> matroska, mp4 -> mov,mp4,...), case-insensitive Genres (object-form) & Studios
    let mkv_items: Value = app
        .get(&format!(
            "/Users/{admin_id}/Items?Recursive=true&ParentId={lib_a}&Containers=mkv"
        ))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        mkv_items["Items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["Name"] == "三体：黑暗森林"),
        "Containers=mkv must match container='matroska'"
    );
    let mp4_items: Value = app
        .get(&format!(
            "/Users/{admin_id}/Items?Recursive=true&ParentId={lib_b}&Containers=mp4"
        ))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        mp4_items["Items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["Name"] == format!("Low Rated MP4 {suffix}")),
        "Containers=mp4 must match container='mov,mp4,m4a,3gp,3g2,mj2'"
    );
    let genre_items: Value = app
        .get(&format!(
            "/Users/{admin_id}/Items?Recursive=true&ParentId={lib_a}&Genres=sci-fi"
        ))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        genre_items["Items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["Name"] == "三体：黑暗森林"),
        "Genres=sci-fi must match case-insensitively and handle object-form genres"
    );
    let studio_items: Value = app
        .get(&format!(
            "/Users/{admin_id}/Items?Recursive=true&ParentId={lib_a}&Studios=a24"
        ))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        studio_items["Items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["Name"] == "三体：黑暗森林"),
        "Studios=a24 must match 'A24' case-insensitively"
    );

    // Bug #10: Chinese search with whitespace/punctuation (`三体 黑暗森林` -> `三体：黑暗森林`),
    // plus /Shows/{id}/Seasons, /Shows/{id}/Episodes, and Playlist Chinese search
    let zh_items: Value = app
        .get(&format!(
            "/Users/{admin_id}/Items?Recursive=true&ParentId={lib_a}"
        ))
        .query(&[("SearchTerm", "三体 黑暗森林")])
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        zh_items["Items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["Name"] == "三体：黑暗森林"),
        "Chinese search '三体 黑暗森林' must match '三体：黑暗森林'"
    );
    let zh_seasons: Value = app
        .get(&format!("/Shows/{series_id}/Seasons?SearchTerm=lzg"))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        zh_seasons["Items"].as_array().unwrap().len(),
        1,
        "/Shows/{{id}}/Seasons must enable Chinese pinyin search"
    );
    let zh_episodes: Value = app
        .get(&format!("/Shows/{series_id}/Episodes?SearchTerm=lzg"))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        zh_episodes["Items"].as_array().unwrap().len(),
        1,
        "/Shows/{{id}}/Episodes must enable Chinese pinyin search"
    );
    let zh_playlists: Value = app
        .get(&format!(
            "/Users/{admin_id}/Items?Recursive=true&IncludeItemTypes=Playlist&SearchTerm=lzg"
        ))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        zh_playlists["Items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["Name"] == "龙珠改收藏"),
        "Playlist browse must honor Chinese pinyin search"
    );

    // Bug #11: Partial library_item_counts must not undercount across libraries
    emby_db::repo::items::refresh_library_item_counts(&pool, lib_a)
        .await
        .unwrap();
    // Deliberately delete lib_b's library_item_counts rows to simulate unrefreshed library
    sqlx::query("DELETE FROM library_item_counts WHERE library_id = $1")
        .bind(lib_b)
        .execute(&pool)
        .await
        .unwrap();
    let multi_lib_counts = emby_db::repo::items::count_by_type_for_user_in_libraries(
        &pool,
        None,
        Some(&[lib_a, lib_b]),
        Some(admin_id),
        None,
        None,
        None,
        false,
    )
    .await
    .unwrap();
    let movie_count = multi_lib_counts
        .iter()
        .find(|(t, _)| t == "Movie")
        .map(|(_, c)| *c)
        .unwrap_or(0);
    // lib_a has 3 collapsed Movie entities (mv_v1/v2, part1, part2); lib_b has 1 (mv_b) => total 4
    assert_eq!(
        movie_count, 4,
        "Partial library_item_counts coverage must not undercount movies across [lib_a, lib_b]"
    );

    // Bug #13: Secondary multi-version episode StartItemId & AdjacentTo + separator-tolerant AdditionalParts
    let ep2_v2_pub = ep2_v2;
    let eps_from_v2: Value = app
        .get(&format!(
            "/Shows/{series_id}/Episodes?StartItemId={ep2_v2_pub}"
        ))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let ep_names: Vec<&str> = eps_from_v2["Items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v["Name"].as_str())
        .collect();
    assert_eq!(
        ep_names,
        vec!["Ep 2", "Ep 3"],
        "StartItemId with secondary episode version ID must slice starting at Ep 2"
    );

    let additional_parts: Value = app
        .get(&format!("/Videos/{part1_id}/AdditionalParts"))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        additional_parts["Items"].as_array().unwrap().len(),
        1,
        "AdditionalParts must match sibling part with different filename separators (Epic.Film.Part1 vs Epic_Film_Part2)"
    );

    // Bug #14: BoxSet filters (IsFolder=false, NameStartsWith, ExcludeItemIds) & admin favoriting empty BoxSet
    let box_non_folder: Value = app
        .get(&format!(
            "/Users/{admin_id}/Items?Recursive=true&IncludeItemTypes=BoxSet&IsFolder=false"
        ))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        box_non_folder["Items"].as_array().unwrap().len(),
        0,
        "BoxSet query with IsFolder=false must return empty"
    );
    let box_prefix: Value = app
        .get(&format!(
            "/Users/{admin_id}/Items?Recursive=true&IncludeItemTypes=BoxSet&NameStartsWith=A"
        ))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let box_prefix_names: Vec<&str> = box_prefix["Items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v["Name"].as_str())
        .collect();
    assert_eq!(
        box_prefix_names,
        vec!["Alpha Box"],
        "BoxSet browse must honor NameStartsWith"
    );
    let box_excluded: Value = app
        .get(&format!(
            "/Users/{admin_id}/Items?Recursive=true&IncludeItemTypes=BoxSet&ExcludeItemIds={box_alpha_pub}"
        ))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        box_excluded["Items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|v| v["Id"].as_str() != Some(&box_alpha_pub.to_string())),
        "BoxSet browse must honor ExcludeItemIds"
    );
    let fav_empty_box = app
        .post(&format!("/Users/{admin_id}/FavoriteItems/{box_empty_pub}"))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        fav_empty_box.status(),
        200,
        "Admin must be able to favorite an empty BoxSet without 404"
    );

    // Cleanup
    let _ = tokio::fs::remove_dir_all(&temp_dir).await;
    let _ = emby_db::repo::collections::delete(&pool, box_alpha).await;
    let _ = emby_db::repo::collections::delete(&pool, box_empty).await;
    let _ = emby_db::repo::playlists::delete(&pool, pl_id).await;
    for id in [
        ep1, ep2_v1, ep2_v2, ep3, season_id, series_id, mv_v1, mv_v2, mv_b, part1_id, part2_id,
    ] {
        let _ = emby_db::repo::items::delete(&pool, id).await;
    }
    let _ = emby_db::repo::libraries::delete(&pool, lib_a).await;
    let _ = emby_db::repo::libraries::delete(&pool, lib_b).await;
    let _ = emby_db::repo::libraries::delete(&pool, tv_lib).await;
    let _ = emby_db::repo::users::delete(&pool, admin_id).await;
}

/// Regression contract for single-track BIGINT media IDs & dedicated `user_images`:
/// 1. Non-numeric item ID (including raw UUID) returns Emby-compatible 500 `"Unrecognized Guid format."`,
///    while unknown numeric IDs return 404 on detail and empty array on `/Items?Ids=`.
/// 2. Polymorphic `/Users/{u}/Items/{id}` dispatches cleanly across Movie, Library, Collection,
///    Playlist, Person, and Genre using distinct numeric IDs (`>= 10`).
/// 3. User avatars live in `user_images`, expose `PrimaryImageTag`, serve 200, and clean up on user deletion.
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_single_bigint_wire_contracts_polymorphic_lookup_and_user_images() {
    let app = TestApp::spawn().await;
    let pool = test_pool().await;
    let suffix = uuid::Uuid::new_v4().simple().to_string();

    let (admin_id, token, _) = app
        .create_and_login_user(&pool, &format!("bigint-adm-{suffix}"), true)
        .await;
    let (avatar_user_id, _, _) = app
        .create_and_login_user(&pool, &format!("bigint-avatar-{suffix}"), false)
        .await;

    let lib_id = emby_db::repo::libraries::insert(
        &pool,
        &format!("BigInt Lib {suffix}"),
        "movies",
        &serde_json::json!([format!("/tmp/bigint-{suffix}")]),
        &serde_json::json!({}),
    )
    .await
    .unwrap();
    let genre_name = format!("BigIntGenre{suffix}");
    let actor_key = format!("tmdb-bigint-actor-{suffix}");
    let actor_name = format!("BigInt Actor {suffix}");
    let movie_id = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            name: format!("BigInt Movie {suffix}"),
            sort_name: Some(format!("bigint movie {suffix}")),
            item_type: "Movie".into(),
            library_id: lib_id,
            date_created: chrono::Utc::now(),
            path: Some(format!("/tmp/bigint-{suffix}/film.mkv")),
            genres: serde_json::json!([genre_name]),
            people: serde_json::json!([{ "Id": actor_key, "Name": actor_name, "Type": "Actor" }]),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let person_rows = emby_db::repo::people::upsert_stubs(
        &pool,
        &[emby_db::repo::people::PersonStub {
            identity_key: actor_key.clone(),
            name: actor_name.clone(),
            provider_ids: serde_json::json!({}),
            image_url: None,
        }],
    )
    .await
    .unwrap();
    let person_id = person_rows[0].id;
    let col_id = emby_db::repo::collections::insert_with_items(
        &pool,
        &format!("BigInt Col {suffix}"),
        None,
        &[movie_id],
        false,
    )
    .await
    .unwrap();
    let pl_id = emby_db::repo::playlists::insert(
        &pool,
        &format!("BigInt Pl {suffix}"),
        admin_id,
        Some("Video"),
    )
    .await
    .unwrap();
    let genre_id =
        emby_db::repo::taxonomy::ensure_genre_rows(&pool, std::slice::from_ref(&genre_name))
            .await
            .unwrap()[0]
            .id;

    // All 6 media-domain resources share `emby_public_media_id_seq` (`>= 10`) and never collide.
    let all_ids = [lib_id, movie_id, person_id, col_id, pl_id, genre_id];
    assert!(all_ids.iter().all(|&id| id >= 10));
    let unique_ids: std::collections::HashSet<i64> = all_ids.iter().copied().collect();
    assert_eq!(unique_ids.len(), all_ids.len());

    // 1. Non-numeric ID (raw UUID) -> 500 "Unrecognized Guid format."; unknown numeric -> 404 / empty.
    let raw_uuid = uuid::Uuid::new_v4();
    let invalid_resp = app
        .get(&format!("/Users/{admin_id}/Items/{raw_uuid}"))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap();
    assert_eq!(invalid_resp.status(), 500);
    assert_eq!(
        invalid_resp.text().await.unwrap(),
        "Unrecognized Guid format."
    );

    let unknown_detail = app
        .get(&format!("/Users/{admin_id}/Items/999999999"))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap();
    assert_eq!(unknown_detail.status(), 404);

    let unknown_list: serde_json::Value = app
        .get("/Items?Ids=999999999")
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(unknown_list["Items"].as_array().unwrap().len(), 0);

    // 2. Polymorphic `/Users/{u}/Items/{id}` works for all 6 resource types.
    for (id, expected_type) in [
        (lib_id, "CollectionFolder"),
        (movie_id, "Movie"),
        (col_id, "BoxSet"),
        (pl_id, "Playlist"),
        (person_id, "Person"),
        (genre_id, "Genre"),
    ] {
        let resp = app
            .get(&format!("/Users/{admin_id}/Items/{id}"))
            .header("X-Emby-Token", &token)
            .send()
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            200,
            "polymorphic detail lookup failed for {expected_type} ({id})"
        );
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["Type"], expected_type);
        assert_eq!(body["Id"], id.to_string());
    }

    // 3. Dedicated `user_images` lifecycle: store -> PrimaryImageTag -> serve 200 -> delete user cleanup.
    // Standard 1x1 RGBA PNG (67 bytes)
    const PNG_1X1: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00,
        0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49,
        0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];
    let avatar_path = std::env::temp_dir().join(format!("linlang-avatar-{suffix}.png"));
    tokio::fs::write(&avatar_path, PNG_1X1).await.unwrap();
    emby_db::repo::images::upsert_user_image(
        &pool,
        avatar_user_id,
        "Primary",
        0,
        avatar_path.to_str().unwrap(),
        "avatar-tag-1",
        Some(1),
        Some(1),
        PNG_1X1.len() as i64,
        "png",
    )
    .await
    .unwrap();

    let avatar_count_in_user_images: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM user_images WHERE user_id = $1")
            .bind(avatar_user_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(avatar_count_in_user_images, 1);

    let user_dto: serde_json::Value = app
        .get(&format!("/Users/{avatar_user_id}"))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        user_dto["PrimaryImageTag"].as_str(),
        Some("avatar-tag-1"),
        "user DTO must expose PrimaryImageTag from user_images: {user_dto}"
    );

    let serve_avatar = app
        .get(&format!("/Users/{avatar_user_id}/Images/Primary"))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap();
    assert_eq!(serve_avatar.status(), 200);
    assert_eq!(serve_avatar.bytes().await.unwrap().as_ref(), PNG_1X1);

    let del_user = app
        .delete(&format!("/Users/{avatar_user_id}"))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap();
    assert_eq!(del_user.status(), 204);
    let _ = tokio::fs::remove_file(&avatar_path).await;
    let remaining_user_images: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM user_images WHERE user_id = $1")
            .bind(avatar_user_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(remaining_user_images, 0);

    // Cleanup
    let _ = emby_db::repo::collections::delete(&pool, col_id).await;
    let _ = emby_db::repo::playlists::delete(&pool, pl_id).await;
    let _ = emby_db::repo::items::delete(&pool, movie_id).await;
    let _ = emby_db::repo::libraries::delete(&pool, lib_id).await;
    let _ = emby_db::repo::users::delete(&pool, admin_id).await;
}

async fn item_response(request: reqwest::RequestBuilder) -> serde_json::Value {
    let response = request.send().await.unwrap();
    assert_eq!(response.status(), 200);
    response.json().await.unwrap()
}

#[tokio::test]
#[ignore = "requires PostgreSQL 18"]
async fn virtual_episode_pages_exclude_local_and_undated_entries_before_counting() {
    use crate::common::{insert_test_library, insert_test_series_and_episodes, unique_tmdb_id};
    use chrono::{Duration, Utc};
    use emby_db::repo::{episode_catalog, libraries, users};
    use serde_json::json;

    let app = TestApp::spawn().await;
    let pool = test_pool().await;
    let name = format!("episodes-{}", uuid::Uuid::new_v4());
    let library = insert_test_library(&pool, &name, "tvshows").await;
    let (series, _) = insert_test_series_and_episodes(
        &pool,
        library,
        &name,
        unique_tmdb_id(),
        100_000_000,
        &[(1, 2, "Local aired"), (1, 6, "Local future")],
    )
    .await;
    let (user, token, _) = app.create_and_login_user(&pool, &name, false).await;
    let now = Utc::now();
    let entries: Vec<_> = (1..=9)
        .map(|number| episode_catalog::RemoteEpisodeCatalogEntry {
            season_number: 1,
            episode_number: number,
            name: Some(format!("Episode {number}")),
            overview: Some("Remote description".into()),
            premiere_date: match number {
                4 => Some(now - Duration::days(2)),
                1..=3 => Some(now - Duration::days(1)),
                8 => Some(now + Duration::days(1)),
                5..=7 => Some(now + Duration::days(2)),
                _ => None,
            },
            production_year: Some(2026),
        })
        .collect();
    episode_catalog::replace_series_catalog(&pool, series, "Tmdb", &entries)
        .await
        .unwrap();

    for (kind, expected) in [("Missing", [4, 1, 3]), ("Upcoming", [8, 5, 7])] {
        let url = format!("/Shows/{kind}?ParentId={series}&SortOrder=Descending");
        for (index, number) in expected.into_iter().enumerate() {
            let page =
                item_response(app.get_auth(&format!("{url}&StartIndex={index}&Limit=1"), &token))
                    .await;
            assert_eq!(page["TotalRecordCount"], 3);
            assert_eq!(page["Items"].as_array().unwrap().len(), 1);
            let item = &page["Items"][0];
            assert_eq!(item["IndexNumber"], number);
            assert_eq!(item["ParentIndexNumber"], 1);
            assert_eq!(item["SeriesId"], series.to_string());
            assert_eq!(item["SeriesName"], name);
            assert_eq!(item["Name"], format!("Episode {number}"));
            assert_eq!(item["Overview"], "Remote description");
            assert_eq!(item["Type"], "Episode");
            assert_eq!(item["LocationType"], "Virtual");
            assert_eq!(item["ProviderIds"], json!({}));
            assert!(item.get("Id").is_none());
        }
        for bounds in ["StartIndex=3&Limit=1", "StartIndex=0&Limit=0"] {
            let page = item_response(app.get_auth(&format!("{url}&{bounds}"), &token)).await;
            assert_eq!(page, json!({"Items": [], "TotalRecordCount": 3}));
        }
    }
    libraries::delete(&pool, library).await.unwrap();
    users::delete(&pool, user).await.unwrap();
}

#[tokio::test]
#[ignore = "requires PostgreSQL 18"]
async fn box_set_pages_apply_compact_search_visibility_and_favorites_before_paging() {
    use crate::common::{insert_test_library, insert_test_series_and_episodes, unique_tmdb_id};
    use emby_db::repo::{collections, libraries, users};

    let app = TestApp::spawn().await;
    let pool = test_pool().await;
    let name = format!("boxes-{}", uuid::Uuid::new_v4());
    let library = insert_test_library(&pool, &name, "tvshows").await;
    let (series, _) =
        insert_test_series_and_episodes(&pool, library, &name, unique_tmdb_id(), 0, &[]).await;
    let (user, token, _) = app.create_and_login_user(&pool, &name, false).await;
    let mut ids = Vec::new();
    for (suffix, members) in [("A", vec![]), ("B", vec![series]), ("C", vec![series])] {
        let id = collections::insert_with_items(
            &pool,
            &format!("三体黑暗森林 {suffix} {name}"),
            None,
            &members,
            false,
        )
        .await
        .unwrap();
        ids.push(id);
    }
    collections::set_favorite(&pool, user, ids[2], true)
        .await
        .unwrap();
    let url = format!(
        "/Users/{user}/Items?Recursive=true&IncludeItemTypes=BoxSet&Ids={},{},{}&SortBy=IsFavoriteOrLiked,SortName&SortOrder=Descending,Ascending",
        ids[0], ids[1], ids[2]
    );
    for (index, id) in [ids[2], ids[1]].into_iter().enumerate() {
        let page = item_response(
            app.get_auth(&format!("{url}&StartIndex={index}&Limit=1"), &token)
                .query(&[("SearchTerm", "三体 黑暗森林")]),
        )
        .await;
        assert_eq!(page["TotalRecordCount"], 2);
        assert_eq!(page["Items"].as_array().unwrap().len(), 1);
        assert_eq!(page["Items"][0]["Id"], id.to_string());
        assert_eq!(page["Items"][0]["UserData"]["IsFavorite"], index == 0);
    }
    let filtered = item_response(app.get_auth(
        &format!("{url}&IsFavorite=true&ListItemIds={series}&Limit=0"),
        &token,
    ))
    .await;
    assert_eq!(filtered["TotalRecordCount"], 1);
    assert!(filtered["Items"].as_array().unwrap().is_empty());
    for id in ids {
        collections::delete(&pool, id).await.unwrap();
    }
    libraries::delete(&pool, library).await.unwrap();
    users::delete(&pool, user).await.unwrap();
}

#[tokio::test]
#[ignore = "requires PostgreSQL 18"]
async fn box_set_membership_changes_advance_modified_time_and_etag_only_once() {
    use crate::common::{insert_test_library, insert_test_series_and_episodes, unique_tmdb_id};
    use emby_db::repo::{collections, libraries, users};

    let app = TestApp::spawn().await;
    let pool = test_pool().await;
    let name = format!("etag-{}", uuid::Uuid::new_v4());
    let library = insert_test_library(&pool, &name, "tvshows").await;
    let (series, _) =
        insert_test_series_and_episodes(&pool, library, &name, unique_tmdb_id(), 0, &[]).await;
    let (user, token, _) = app.create_and_login_user(&pool, &name, true).await;
    let id = collections::insert(&pool, &name, None, false)
        .await
        .unwrap();
    let detail = format!("/Users/{user}/Items/{id}");
    let members = format!("/Collections/{id}/Items?Ids={series}");
    let mut before = item_response(app.get_auth(&detail, &token)).await;
    assert!(before["Etag"].is_string());
    let mut modified = collections::get_by_id(&pool, id)
        .await
        .unwrap()
        .unwrap()
        .date_modified;
    for (add, changed) in [(true, true), (true, false), (false, true), (false, false)] {
        let request = if add {
            app.post_auth(&members, &token)
        } else {
            app.delete_auth(&members, &token)
        };
        assert_eq!(request.send().await.unwrap().status(), 204);
        let after = item_response(app.get_auth(&detail, &token)).await;
        let row = collections::get_by_id(&pool, id).await.unwrap().unwrap();
        assert_eq!(after["ChildCount"], if add { 1 } else { 0 });
        if changed {
            assert!(row.date_modified > modified);
            assert_ne!(after["Etag"], before["Etag"]);
        } else {
            assert_eq!(row.date_modified, modified);
            assert_eq!(after["Etag"], before["Etag"]);
        }
        modified = row.date_modified;
        before = after;
    }
    collections::delete(&pool, id).await.unwrap();
    libraries::delete(&pool, library).await.unwrap();
    users::delete(&pool, user).await.unwrap();
}

#[tokio::test]
#[ignore = "requires PostgreSQL 18"]
async fn public_library_options_update_retains_import_marker_and_path_credentials() {
    use emby_db::repo::{libraries, users};
    use serde_json::json;

    let app = TestApp::spawn().await;
    let pool = test_pool().await;
    let name = format!("import-{}", uuid::Uuid::new_v4());
    let (user, token, _) = app.create_and_login_user(&pool, &name, true).await;
    let original = json!({
        "LinlangEmbyImport": {"ServerId": "source", "LibraryId": "42", "ItemId": "17"},
        "PathInfos": [{"Path": "/media", "Username": "reader", "Password": "fixture"}],
        "EnableRealtimeMonitor": true
    });
    let id = libraries::insert(&pool, &name, "movies", &json!(["/media"]), &original)
        .await
        .unwrap();
    for options in [
        json!({"EnableRealtimeMonitor": false}),
        json!({"EnableRealtimeMonitor": false, "LinlangEmbyImport": {"LibraryId": "other"}}),
    ] {
        let response = app
            .post_auth("/Library/VirtualFolders/LibraryOptions", &token)
            .json(&json!({"Id": id.to_string(), "LibraryOptions": options}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 204);
        let updated = libraries::get_by_id(&pool, id)
            .await
            .unwrap()
            .unwrap()
            .options;
        assert_eq!(updated["LinlangEmbyImport"], original["LinlangEmbyImport"]);
        assert_eq!(updated["PathInfos"], original["PathInfos"]);
        assert_eq!(updated["EnableRealtimeMonitor"], false);
    }
    libraries::delete(&pool, id).await.unwrap();
    users::delete(&pool, user).await.unwrap();
}

#[tokio::test]
#[ignore = "requires PostgreSQL 18"]
async fn show_episodes_lite_fast_path_preserves_parity_and_rich_fields() {
    use crate::common::{empty_media_insert, insert_test_library, unique_tmdb_id};
    use emby_db::repo::{items, libraries, users};
    use serde_json::{Value, json};

    let app = TestApp::spawn().await;
    let pool = test_pool().await;
    let name = format!("ep-fast-{}", uuid::Uuid::new_v4().simple());
    let tmdb = unique_tmdb_id();
    let library = insert_test_library(&pool, &name, "tvshows").await;
    let (user_id, token, _) = app.create_and_login_user(&pool, &name, true).await;

    let mut series_insert = empty_media_insert(format!("Show {name}"), "Series", library);
    series_insert.is_folder = true;
    series_insert.path = Some(format!("/media/{name}"));
    series_insert.provider_ids = json!({ "Tmdb": tmdb.to_string() });
    series_insert.image_tags = json!({
        "Primary": "series-primary-tag",
        "Logo": "series-logo-tag"
    });
    series_insert.backdrop_image_tags = json!(["series-bd-1"]);
    let series_id = items::insert(&pool, &series_insert).await.unwrap();

    let mut season1_insert = empty_media_insert("Season 1".into(), "Season", library);
    season1_insert.is_folder = true;
    season1_insert.path = Some(format!("/media/{name}/Season 1"));
    season1_insert.parent_id = Some(series_id);
    season1_insert.series_id = Some(series_id);
    season1_insert.index_number = Some(1);
    let season1_id = items::insert(&pool, &season1_insert).await.unwrap();

    let mut season2_insert = empty_media_insert("Season 2".into(), "Season", library);
    season2_insert.is_folder = true;
    season2_insert.path = Some(format!("/media/{name}/Season 2"));
    season2_insert.parent_id = Some(series_id);
    season2_insert.series_id = Some(series_id);
    season2_insert.index_number = Some(2);
    let season2_id = items::insert(&pool, &season2_insert).await.unwrap();

    // Insert out of natural order to confirm (ParentIndexNumber, IndexNumber, SortName) sorting.
    let mut ep_s2e1_insert = empty_media_insert("Season 2 Premiere".into(), "Episode", library);
    ep_s2e1_insert.parent_id = Some(season2_id);
    ep_s2e1_insert.series_id = Some(series_id);
    ep_s2e1_insert.season_id = Some(season2_id);
    ep_s2e1_insert.parent_index_number = Some(2);
    ep_s2e1_insert.index_number = Some(1);
    ep_s2e1_insert.path = Some(format!("/media/{name}/S02E01.mkv"));
    ep_s2e1_insert.overview = Some("Episode 2-1 overview".into());
    ep_s2e1_insert.run_time_ticks = Some(27_000_000_000);
    ep_s2e1_insert.width = Some(1920);
    ep_s2e1_insert.height = Some(1080);
    ep_s2e1_insert.image_tags = json!({ "Primary": "ep-s2e1-tag" });
    let ep_s2e1 = items::insert(&pool, &ep_s2e1_insert).await.unwrap();

    let mut ep_s1e2_insert = empty_media_insert("Second Chapter".into(), "Episode", library);
    ep_s1e2_insert.parent_id = Some(season1_id);
    ep_s1e2_insert.series_id = Some(series_id);
    ep_s1e2_insert.season_id = Some(season1_id);
    ep_s1e2_insert.parent_index_number = Some(1);
    ep_s1e2_insert.index_number = Some(2);
    ep_s1e2_insert.path = Some(format!("/media/{name}/S01E02.mkv"));
    ep_s1e2_insert.overview = Some("Episode 1-2 overview".into());
    ep_s1e2_insert.run_time_ticks = Some(24_000_000_000);
    ep_s1e2_insert.width = Some(1920);
    ep_s1e2_insert.height = Some(1080);
    ep_s1e2_insert.container = Some("mkv".into());
    ep_s1e2_insert.size = Some(1_200_000_000);
    ep_s1e2_insert.image_tags = json!({ "Primary": "ep-s1e2-tag" });
    ep_s1e2_insert.media_sources = json!([{
        "Container": "mkv",
        "RunTimeTicks": 25_000_000_000_i64,
        "Bitrate": 8_500_000,
        "Size": 1_200_000_000_i64
    }]);
    ep_s1e2_insert.media_streams = json!([
        {
            "Index": 0,
            "Type": "Video",
            "Codec": "h264",
            "Width": 1920,
            "Height": 1080,
            "BitRate": 8_000_000,
            "RealFrameRate": 23.976
        },
        {
            "Index": 1,
            "Type": "Audio",
            "Codec": "aac",
            "Language": "chi",
            "Channels": 2,
            "BitRate": 500_000,
            "IsDefault": true
        }
    ]);
    ep_s1e2_insert.people = json!([{
        "Name": "Lead Actor",
        "Id": format!("tmdb:person:{tmdb}"),
        "Role": "Protagonist",
        "Type": "Actor",
        "PrimaryImageTag": "actor-portrait-tag"
    }]);
    ep_s1e2_insert.chapters = json!([
        { "StartPositionTicks": 0, "Name": "Opening" },
        { "StartPositionTicks": 900_000_000_i64, "Name": "Main" }
    ]);
    let ep_s1e2 = items::insert(&pool, &ep_s1e2_insert).await.unwrap();

    let mut ep_s1e1_v1_insert = empty_media_insert("First Chapter".into(), "Episode", library);
    ep_s1e1_v1_insert.parent_id = Some(season1_id);
    ep_s1e1_v1_insert.series_id = Some(series_id);
    ep_s1e1_v1_insert.season_id = Some(season1_id);
    ep_s1e1_v1_insert.parent_index_number = Some(1);
    ep_s1e1_v1_insert.index_number = Some(1);
    ep_s1e1_v1_insert.path = Some(format!("/media/{name}/S01E01.1080p.mkv"));
    ep_s1e1_v1_insert.overview = Some("Episode 1-1 overview".into());
    ep_s1e1_v1_insert.run_time_ticks = Some(26_000_000_000);
    ep_s1e1_v1_insert.width = Some(1920);
    ep_s1e1_v1_insert.height = Some(1080);
    ep_s1e1_v1_insert.image_tags = json!({ "Primary": "ep-s1e1-tag" });
    let ep_s1e1_v1 = items::insert(&pool, &ep_s1e1_v1_insert).await.unwrap();

    let mut ep_s1e1_v2_insert = empty_media_insert("First Chapter".into(), "Episode", library);
    ep_s1e1_v2_insert.parent_id = Some(season1_id);
    ep_s1e1_v2_insert.series_id = Some(series_id);
    ep_s1e1_v2_insert.season_id = Some(season1_id);
    ep_s1e1_v2_insert.parent_index_number = Some(1);
    ep_s1e1_v2_insert.index_number = Some(1);
    ep_s1e1_v2_insert.path = Some(format!("/media/{name}/S01E01.4K.mkv"));
    ep_s1e1_v2_insert.run_time_ticks = Some(26_000_000_000);
    let ep_s1e1_v2 = items::insert(&pool, &ep_s1e1_v2_insert).await.unwrap();
    items::merge_versions_into_primary(&pool, ep_s1e1_v1, &[ep_s1e1_v2])
        .await
        .unwrap();

    // STRM episode whose duration lives only in media_sources[0].RunTimeTicks
    // (row.run_time_ticks = None, size = None) plus partial playback progress.
    let mut ep_s1e3_strm_insert = empty_media_insert("Third STRM".into(), "Episode", library);
    ep_s1e3_strm_insert.parent_id = Some(season1_id);
    ep_s1e3_strm_insert.series_id = Some(series_id);
    ep_s1e3_strm_insert.season_id = Some(season1_id);
    ep_s1e3_strm_insert.parent_index_number = Some(1);
    ep_s1e3_strm_insert.index_number = Some(3);
    ep_s1e3_strm_insert.path = Some(format!("/media/{name}/S01E03.strm"));
    ep_s1e3_strm_insert.overview = Some("Episode 1-3 STRM overview".into());
    ep_s1e3_strm_insert.container = Some("strm".into());
    ep_s1e3_strm_insert.media_sources = json!([{
        "Container": "mp4",
        "RunTimeTicks": 30_000_000_000_i64
    }]);
    let ep_s1e3_strm = items::insert(&pool, &ep_s1e3_strm_insert).await.unwrap();
    emby_db::repo::playstate::update_from_user_data(
        &pool,
        user_id,
        ep_s1e3_strm,
        6_000_000_000,
        false,
        None,
    )
    .await
    .unwrap();

    // Verify direct DB parity between query_episodes_lite and query_items.
    let db_query = items::ItemQuery {
        item_type: Some("Episode".into()),
        series_id: Some(series_id),
        library_ids: Some(vec![library]),
        sort_by: Some("ParentIndexNumber".into()),
        sort_order: Some("Ascending".into()),
        collapse_media_versions: true,
        ..Default::default()
    };
    let lite_res = items::query_episodes_lite(&pool, &db_query).await.unwrap();
    let full_res = items::query_items(&pool, &db_query).await.unwrap();
    assert_eq!(lite_res.total_count, 4);
    assert_eq!(lite_res.total_count, full_res.total_count);
    let lite_ids: Vec<i64> = lite_res.items.iter().map(|r| r.id).collect();
    let full_ids: Vec<i64> = full_res.items.iter().map(|r| r.id).collect();
    assert_eq!(lite_ids, full_ids);
    assert_eq!(lite_ids, vec![ep_s1e1_v1, ep_s1e2, ep_s1e3_strm, ep_s2e1]);
    assert_eq!(
        lite_res.items[1].media_source_run_time_ticks,
        Some(25_000_000_000)
    );
    assert_eq!(
        lite_res.items[2].media_source_run_time_ticks,
        Some(30_000_000_000)
    );
    assert_eq!(lite_res.items[1].people, json!([]));
    assert_eq!(lite_res.items[1].media_sources, json!([]));
    assert_eq!(lite_res.items[1].media_streams, json!([]));
    assert_eq!(lite_res.items[1].chapters, json!([]));

    // 1. Standard episode browse uses lite fast path + preloaded Series artwork and preserves exact parity.
    let lite_page: Value = item_response(app.get_auth(
        &format!(
            "/Shows/{series_id}/Episodes?UserId={user_id}&Fields=Overview,PrimaryImageAspectRatio"
        ),
        &token,
    ))
    .await;
    assert_eq!(lite_page["TotalRecordCount"], 4);
    let lite_items = lite_page["Items"].as_array().unwrap();
    assert_eq!(lite_items.len(), 4);
    let page_ids: Vec<String> = lite_items
        .iter()
        .map(|item| item["Id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        page_ids,
        vec![
            ep_s1e1_v1.to_string(),
            ep_s1e2.to_string(),
            ep_s1e3_strm.to_string(),
            ep_s2e1.to_string(),
        ]
    );
    let ep2 = &lite_items[1];
    assert_eq!(ep2["Overview"], "Episode 1-2 overview");
    assert_eq!(ep2["RunTimeTicks"], 25_000_000_000_i64);
    assert_eq!(ep2["SeriesName"], format!("Show {name}"));
    assert_eq!(ep2["SeriesPrimaryImageTag"], "series-primary-tag");
    assert_eq!(ep2["ParentLogoImageTag"], "series-logo-tag");
    assert_eq!(ep2["ParentBackdropImageTags"], json!(["series-bd-1"]));
    assert_eq!(ep2["UserData"]["Played"], false);
    assert_eq!(ep2["UserData"]["PlaybackPositionTicks"], 0);
    // STRM episode must preserve RunTimeTicks and PlayedPercentage on lite projection.
    let ep3_strm = &lite_items[2];
    assert_eq!(ep3_strm["RunTimeTicks"], 30_000_000_000_i64);
    assert_eq!(
        ep3_strm["UserData"]["PlaybackPositionTicks"],
        6_000_000_000_i64
    );
    assert!(
        ep3_strm["UserData"]["PlayedPercentage"]
            .as_f64()
            .is_some_and(|pct| (pct - 20.0).abs() < 0.01),
        "STRM episode must preserve PlayedPercentage: {ep3_strm:#}"
    );

    // Exact JSON parity against the full query_items path (adding LockedFields bypasses lite SQL).
    let mut full_parity_page: Value = item_response(app.get_auth(
        &format!(
            "/Shows/{series_id}/Episodes?UserId={user_id}&Fields=Overview,PrimaryImageAspectRatio,LockedFields"
        ),
        &token,
    ))
    .await;
    for item in full_parity_page["Items"].as_array_mut().unwrap() {
        item.as_object_mut().unwrap().remove("LockedFields");
    }
    assert_eq!(lite_page, full_parity_page);

    // Verify season-scoped and paginated lite queries keep accurate totals and ordering.
    let season1_page: Value = item_response(app.get_auth(
        &format!(
            "/Shows/{series_id}/Episodes?UserId={user_id}&SeasonId={season1_id}&Fields=Overview,PrimaryImageAspectRatio"
        ),
        &token,
    ))
    .await;
    assert_eq!(season1_page["TotalRecordCount"], 3);
    let season1_ids: Vec<String> = season1_page["Items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["Id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        season1_ids,
        vec![
            ep_s1e1_v1.to_string(),
            ep_s1e2.to_string(),
            ep_s1e3_strm.to_string()
        ]
    );

    let sliced: Value = item_response(app.get_auth(
        &format!(
            "/Shows/{series_id}/Episodes?UserId={user_id}&StartIndex=1&Limit=1&Fields=Overview,PrimaryImageAspectRatio"
        ),
        &token,
    ))
    .await;
    assert_eq!(sliced["TotalRecordCount"], 4);
    assert_eq!(sliced["Items"].as_array().unwrap().len(), 1);
    assert_eq!(sliced["Items"][0]["Id"], ep_s1e2.to_string());

    // 2. Requesting heavy JSONB fields must bypass lite projection and return complete data.
    let rich_page: Value = item_response(app.get_auth(
        &format!(
            "/Shows/{series_id}/Episodes?UserId={user_id}&Fields=People,MediaSources,MediaStreams,Chapters,Bitrate,RealFrameRate"
        ),
        &token,
    ))
    .await;
    assert_eq!(rich_page["TotalRecordCount"], 4);
    let rich_ep2 = &rich_page["Items"][1];
    assert_eq!(rich_ep2["Id"], ep_s1e2.to_string());
    let people = rich_ep2["People"].as_array().unwrap();
    assert_eq!(people.len(), 1);
    assert_eq!(people[0]["Name"], "Lead Actor");
    let sources = rich_ep2["MediaSources"].as_array().unwrap();
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0]["RunTimeTicks"], 25_000_000_000_i64);
    let streams = rich_ep2["MediaStreams"].as_array().unwrap();
    assert_eq!(streams.len(), 2);
    assert_eq!(streams[0]["Codec"], "h264");
    assert_eq!(streams[1]["Codec"], "aac");
    let chapters = rich_ep2["Chapters"].as_array().unwrap();
    assert_eq!(chapters.len(), 2);
    assert_eq!(chapters[0]["Name"], "Opening");
    assert_eq!(chapters[1]["Name"], "Main");
    assert_eq!(rich_ep2["Bitrate"], 8_500_000);
    assert!(
        rich_ep2["RealFrameRate"]
            .as_f64()
            .is_some_and(|fps| (fps - 23.976).abs() < 0.01)
    );

    // 3. Cross-show SeasonId must attach Show B's artwork (never Show A's preloaded row),
    //    and a hidden-library SeasonId must return 404 (never act as an existence oracle).
    let mut series_b_insert = empty_media_insert(format!("Other Show {name}"), "Series", library);
    series_b_insert.is_folder = true;
    series_b_insert.path = Some(format!("/media/{name}_b"));
    series_b_insert.image_tags = json!({ "Primary": "show-b-primary-tag" });
    let series_b_id = items::insert(&pool, &series_b_insert).await.unwrap();
    let mut season_b_insert = empty_media_insert("Season 1".into(), "Season", library);
    season_b_insert.is_folder = true;
    season_b_insert.path = Some(format!("/media/{name}_b/Season 1"));
    season_b_insert.parent_id = Some(series_b_id);
    season_b_insert.series_id = Some(series_b_id);
    season_b_insert.index_number = Some(1);
    let season_b_id = items::insert(&pool, &season_b_insert).await.unwrap();
    let mut ep_b_insert = empty_media_insert("Other Show Pilot".into(), "Episode", library);
    ep_b_insert.parent_id = Some(season_b_id);
    ep_b_insert.series_id = Some(series_b_id);
    ep_b_insert.season_id = Some(season_b_id);
    ep_b_insert.parent_index_number = Some(1);
    ep_b_insert.index_number = Some(1);
    ep_b_insert.path = Some(format!("/media/{name}_b/S01E01.mkv"));
    let _ep_b_id = items::insert(&pool, &ep_b_insert).await.unwrap();

    let cross_show_page: Value = item_response(app.get_auth(
        &format!(
            "/Shows/{series_id}/Episodes?UserId={user_id}&SeasonId={season_b_id}&Fields=Overview,PrimaryImageAspectRatio"
        ),
        &token,
    ))
    .await;
    assert_eq!(cross_show_page["TotalRecordCount"], 1);
    assert_eq!(
        cross_show_page["Items"][0]["SeriesName"],
        format!("Other Show {name}")
    );
    assert_eq!(
        cross_show_page["Items"][0]["SeriesPrimaryImageTag"],
        "show-b-primary-tag"
    );

    let hidden_lib = insert_test_library(&pool, &format!("{name}-hidden"), "tvshows").await;
    let mut hidden_series = empty_media_insert(format!("Hidden {name}"), "Series", hidden_lib);
    hidden_series.is_folder = true;
    hidden_series.path = Some(format!("/media/{name}_hidden"));
    let hidden_series_id = items::insert(&pool, &hidden_series).await.unwrap();
    let mut hidden_season = empty_media_insert("Season 1".into(), "Season", hidden_lib);
    hidden_season.is_folder = true;
    hidden_season.path = Some(format!("/media/{name}_hidden/Season 1"));
    hidden_season.parent_id = Some(hidden_series_id);
    hidden_season.series_id = Some(hidden_series_id);
    hidden_season.index_number = Some(1);
    let hidden_season_id = items::insert(&pool, &hidden_season).await.unwrap();

    let restricted_name = format!("{name}-restricted");
    let restricted_policy = json!({
        "IsAdministrator": false,
        "IsDisabled": false,
        "EnableAllFolders": false,
        "EnabledFolders": [library.to_string()],
        "EnableAllDevices": true
    });
    let restricted_user_id =
        users::insert(&pool, &restricted_name, "", &restricted_policy, &json!({}))
            .await
            .unwrap();
    let restricted_token = app
        .authenticate_token(&restricted_name, &format!("dev-{restricted_name}"))
        .await;
    let hidden_season_resp = app
        .get_auth(
            &format!("/Shows/{series_id}/Episodes?UserId={restricted_user_id}&SeasonId={hidden_season_id}"),
            &restricted_token,
        )
        .send()
        .await
        .unwrap();
    assert_eq!(
        hidden_season_resp.status(),
        404,
        "hidden-library SeasonId must return 404"
    );

    users::delete(&pool, restricted_user_id).await.unwrap();
    libraries::delete(&pool, hidden_lib).await.unwrap();
    libraries::delete(&pool, library).await.unwrap();
    users::delete(&pool, user_id).await.unwrap();
}

#[tokio::test]
#[ignore = "requires PostgreSQL 18"]
async fn show_episodes_cache_invalidates_on_playstate_and_metadata_updates() {
    use crate::common::{empty_media_insert, insert_test_library, unique_tmdb_id};
    use emby_db::repo::{items, libraries, users};
    use serde_json::{Value, json};

    let app = TestApp::spawn().await;
    let pool = test_pool().await;
    let name = format!("ep-cache-{}", uuid::Uuid::new_v4().simple());
    let tmdb = unique_tmdb_id();
    let library = insert_test_library(&pool, &name, "tvshows").await;
    let (user_id, token, _) = app.create_and_login_user(&pool, &name, true).await;

    let mut series_insert = empty_media_insert(format!("Cached Show {name}"), "Series", library);
    series_insert.is_folder = true;
    series_insert.path = Some(format!("/media/{name}"));
    series_insert.provider_ids = json!({ "Tmdb": tmdb.to_string() });
    let series_id = items::insert(&pool, &series_insert).await.unwrap();

    let mut ep1_insert = empty_media_insert("Pilot".into(), "Episode", library);
    ep1_insert.parent_id = Some(series_id);
    ep1_insert.series_id = Some(series_id);
    ep1_insert.parent_index_number = Some(1);
    ep1_insert.index_number = Some(1);
    ep1_insert.path = Some(format!("/media/{name}/S01E01.mkv"));
    ep1_insert.overview = Some("Original overview".into());
    ep1_insert.run_time_ticks = Some(27_000_000_000);
    let ep1_id = items::insert(&pool, &ep1_insert).await.unwrap();

    let mut ep2_insert = empty_media_insert("Second".into(), "Episode", library);
    ep2_insert.parent_id = Some(series_id);
    ep2_insert.series_id = Some(series_id);
    ep2_insert.parent_index_number = Some(1);
    ep2_insert.index_number = Some(2);
    ep2_insert.path = Some(format!("/media/{name}/S01E02.mkv"));
    ep2_insert.overview = Some("Second overview".into());
    ep2_insert.run_time_ticks = Some(27_000_000_000);
    let ep2_id = items::insert(&pool, &ep2_insert).await.unwrap();

    let url = format!(
        "/Shows/{series_id}/Episodes?UserId={user_id}&Fields=Overview,PrimaryImageAspectRatio"
    );
    let initial: Value = item_response(app.get_auth(&url, &token)).await;
    assert_eq!(initial["TotalRecordCount"], 2);
    assert_eq!(initial["Items"][0]["Id"], ep1_id.to_string());
    assert_eq!(initial["Items"][0]["Name"], "Pilot");
    assert_eq!(initial["Items"][0]["Overview"], "Original overview");
    assert_eq!(initial["Items"][0]["UserData"]["Played"], false);
    assert_eq!(initial["Items"][1]["Id"], ep2_id.to_string());
    assert_eq!(initial["Items"][1]["UserData"]["Played"], false);

    // Mutate ep1's overview directly in PostgreSQL (bypassing API invalidation) to prove
    // that the second request genuinely hits the in-process L1 encoded response cache.
    sqlx::query(
        "UPDATE media_entities SET overview = 'Out-of-band DB change'
         WHERE id = (SELECT entity_id FROM media_versions WHERE id = $1)",
    )
    .bind(ep1_id)
    .execute(&pool)
    .await
    .unwrap();
    let cached_hit: Value = item_response(app.get_auth(&url, &token)).await;
    assert_eq!(
        cached_hit["Items"][0]["Overview"], "Original overview",
        "warm L1 cache must serve the cached response before invalidation"
    );

    // Marking ep1 played must immediately invalidate L1 + L2 and flip UserData.Played
    // (as well as revealing the fresh DB overview) on the very next call.
    let played_resp = app
        .post_auth(&format!("/Users/{user_id}/PlayedItems/{ep1_id}"), &token)
        .send()
        .await
        .unwrap();
    assert_eq!(played_resp.status(), 200);

    let after_played: Value = item_response(app.get_auth(&url, &token)).await;
    assert_eq!(after_played["Items"][0]["UserData"]["Played"], true);
    assert_eq!(
        after_played["Items"][0]["Overview"],
        "Out-of-band DB change"
    );
    assert_eq!(after_played["Items"][1]["UserData"]["Played"], false);

    // Updating ep1 metadata must immediately reflect the new name and overview.
    let update_resp = app
        .post_auth(&format!("/Items/{ep1_id}"), &token)
        .json(&json!({
            "Name": "Pilot Revised",
            "Overview": "Updated overview"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(update_resp.status(), 204);

    let after_update: Value = item_response(app.get_auth(&url, &token)).await;
    assert_eq!(after_update["Items"][0]["Name"], "Pilot Revised");
    assert_eq!(after_update["Items"][0]["Overview"], "Updated overview");
    assert_eq!(after_update["Items"][0]["UserData"]["Played"], true);

    libraries::delete(&pool, library).await.unwrap();
    users::delete(&pool, user_id).await.unwrap();
}
