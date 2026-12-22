//! Module 2 contract tests: multi-version entity-level user-state filters & counts,
//! primary-version deletion state migration, primary_version_id selection in
//! NextUp & TMDB collections, people::upsert_stubs deduplication & Unicode lookup,
//! metadata reset / intro columns / library_item_counts refresh / task cancel.

use chrono::{Duration, Utc};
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
        r#"MediaBrowser Client="DbMultiVersionTest", Device="Test", DeviceId="{device_id}", Version="1.0""#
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

fn empty_media_insert(
    name: String,
    item_type: &str,
    library_id: Uuid,
) -> emby_db::repo::items::MediaItemInsert {
    emby_db::repo::items::MediaItemInsert {
        sort_name: Some(name.to_lowercase()),
        name,
        item_type: item_type.into(),
        library_id,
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
    }
}

/// Contract 1 (H2): Multi-version Movie/Episode user-state filters
/// (`IsPlayed=false`, `IsFavorite=false`, `IsResumable=false`) and
/// `/Items/Counts?IsFavorite=false` must evaluate at the entity level so a
/// watched/favorited/resumable primary version does NOT leak its secondary
/// version into false-filter results or double-count movies.
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn multi_version_user_state_filters_and_counts_use_entity_level() {
    let app = TestApp::spawn().await;
    let pool = test_pool().await;
    let suffix = Uuid::new_v4().simple().to_string();

    let user_id = emby_db::repo::users::insert(
        &pool,
        &format!("mv-user-{suffix}"),
        "",
        &json!({ "IsAdministrator": false, "EnableAllFolders": false }),
        &json!({}),
    )
    .await
    .unwrap();
    let lib_id = emby_db::repo::libraries::insert(
        &pool,
        &format!("MV Filter Lib {suffix}"),
        "movies",
        &json!(["/tmp/mv-filter-lib"]),
        &json!({}),
    )
    .await
    .unwrap();
    let lib_pub = emby_db::repo::libraries::get_by_id(&pool, lib_id)
        .await
        .unwrap()
        .unwrap()
        .public_id;
    // Restrict user to ONLY this isolated library so /Items/Counts reflects exact counts
    emby_db::repo::users::update_policy(
        &pool,
        user_id,
        &json!({
            "IsAdministrator": false,
            "EnableAllFolders": false,
            "EnabledFolders": [lib_id.simple().to_string()]
        }),
    )
    .await
    .unwrap();
    let token = authenticate(&app, &format!("mv-user-{suffix}"), &format!("dev-{suffix}")).await;

    // Movie 1: 2 versions (V1 primary, V2 secondary), marked Played + Favorite on V2
    let mut m1_v1_in = empty_media_insert(format!("Watched Fav Movie {suffix}"), "Movie", lib_id);
    m1_v1_in.path = Some(format!("/tmp/mv-filter-lib/m1-{suffix}-1080p.mkv"));
    m1_v1_in.source_group = Some(format!("group-m1-{suffix}"));
    m1_v1_in.run_time_ticks = Some(72_000_000_000);
    let m1_v1 = emby_db::repo::items::insert(&pool, &m1_v1_in)
        .await
        .unwrap();

    let mut m1_v2_in = empty_media_insert(format!("Watched Fav Movie {suffix}"), "Movie", lib_id);
    m1_v2_in.path = Some(format!("/tmp/mv-filter-lib/m1-{suffix}-4k.mkv"));
    m1_v2_in.source_group = Some(format!("group-m1-{suffix}"));
    m1_v2_in.run_time_ticks = Some(72_000_000_000);
    let m1_v2 = emby_db::repo::items::insert(&pool, &m1_v2_in)
        .await
        .unwrap();

    // Movie 2: 2 versions (V3 primary, V4 secondary), marked Resumable on V3 (not played, not favorite)
    let mut m2_v1_in = empty_media_insert(format!("Resumable Movie {suffix}"), "Movie", lib_id);
    m2_v1_in.path = Some(format!("/tmp/mv-filter-lib/m2-{suffix}-1080p.mkv"));
    m2_v1_in.source_group = Some(format!("group-m2-{suffix}"));
    m2_v1_in.run_time_ticks = Some(72_000_000_000);
    let m2_v1 = emby_db::repo::items::insert(&pool, &m2_v1_in)
        .await
        .unwrap();

    let mut m2_v2_in = empty_media_insert(format!("Resumable Movie {suffix}"), "Movie", lib_id);
    m2_v2_in.path = Some(format!("/tmp/mv-filter-lib/m2-{suffix}-4k.mkv"));
    m2_v2_in.source_group = Some(format!("group-m2-{suffix}"));
    m2_v2_in.run_time_ticks = Some(72_000_000_000);
    let m2_v2 = emby_db::repo::items::insert(&pool, &m2_v2_in)
        .await
        .unwrap();

    let m1_v1_pub = emby_db::repo::items::get_by_id(&pool, m1_v1)
        .await
        .unwrap()
        .unwrap()
        .public_id
        .to_string();
    let m1_v2_pub = emby_db::repo::items::get_by_id(&pool, m1_v2)
        .await
        .unwrap()
        .unwrap()
        .public_id
        .to_string();
    let m2_v1_pub = emby_db::repo::items::get_by_id(&pool, m2_v1)
        .await
        .unwrap()
        .unwrap()
        .public_id
        .to_string();
    let m2_v2_pub = emby_db::repo::items::get_by_id(&pool, m2_v2)
        .await
        .unwrap()
        .unwrap()
        .public_id
        .to_string();

    // Only the secondary version carries the flags.
    assert_eq!(
        app.post(&format!("/Users/{user_id}/PlayedItems/{m1_v2_pub}"))
            .header("X-Emby-Token", &token)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(
        app.post(&format!("/Users/{user_id}/FavoriteItems/{m1_v2_pub}"))
            .header("X-Emby-Token", &token)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    // Mark M2 (V3) resumable (mid-playback, unplayed)
    emby_db::repo::playstate::update_from_user_data(
        &pool,
        user_id,
        m2_v1,
        15_000_000_000,
        false,
        None,
    )
    .await
    .unwrap();

    let favorites: Value = app
        .get(&format!(
            "/Users/{user_id}/Items?ParentId={lib_pub}&Recursive=true&IncludeItemTypes=Movie&Filters=IsFavorite"
        ))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(favorites["TotalRecordCount"], 1);
    assert_eq!(favorites["Items"][0]["Id"], m1_v1_pub);
    assert_eq!(favorites["Items"][0]["UserData"]["IsFavorite"], true);
    assert_eq!(favorites["Items"][0]["UserData"]["Played"], true);

    // 1. IsPlayed=false MUST return ONLY M2 (primary V3), NEVER M1 (V1 or V2)
    let unplayed: Value = app
        .get(&format!(
            "/Users/{user_id}/Items?ParentId={lib_pub}&Recursive=true&IncludeItemTypes=Movie&IsPlayed=false"
        ))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let unplayed_ids: Vec<&str> = unplayed["Items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|i| i["Id"].as_str())
        .collect();
    assert_eq!(
        unplayed_ids,
        vec![m2_v1_pub.as_str()],
        "IsPlayed=false must exclude watched multi-version M1 (including secondary V2 {m1_v2_pub}), got {unplayed_ids:?}"
    );
    assert_eq!(unplayed["TotalRecordCount"], 1);

    // 2. IsFavorite=false MUST return ONLY M2 (primary V3), NEVER M1 (V1 or V2)
    let non_fav: Value = app
        .get(&format!(
            "/Users/{user_id}/Items?ParentId={lib_pub}&Recursive=true&IncludeItemTypes=Movie&IsFavorite=false"
        ))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let non_fav_ids: Vec<&str> = non_fav["Items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|i| i["Id"].as_str())
        .collect();
    assert_eq!(
        non_fav_ids,
        vec![m2_v1_pub.as_str()],
        "IsFavorite=false must exclude favorited multi-version M1, got {non_fav_ids:?}"
    );
    assert_eq!(non_fav["TotalRecordCount"], 1);

    // 3. Filters=IsResumable returns M2 (V3); IsResumable=false returns ONLY M1 (V1), NEVER M2 (V3 or V4)
    let non_resumable: Value = app
        .get(&format!(
            "/Users/{user_id}/Items?ParentId={lib_pub}&Recursive=true&IncludeItemTypes=Movie&IsResumable=false"
        ))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let non_resumable_ids: Vec<&str> = non_resumable["Items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|i| i["Id"].as_str())
        .collect();
    assert_eq!(
        non_resumable_ids,
        vec![m1_v1_pub.as_str()],
        "IsResumable=false must exclude resumable multi-version M2 (including secondary V4 {m2_v2_pub}), got {non_resumable_ids:?}"
    );
    assert_eq!(non_resumable["TotalRecordCount"], 1);

    // 4. /Items/Counts?IsFavorite=true == 1 AND IsFavorite=false == 1 (zero double counting)
    let fav_counts: Value = app
        .get(&format!("/Items/Counts?UserId={user_id}&IsFavorite=true"))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(fav_counts["MovieCount"], 1);

    let non_fav_counts: Value = app
        .get(&format!("/Items/Counts?UserId={user_id}&IsFavorite=false"))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        non_fav_counts["MovieCount"], 1,
        "Favorited multi-version Movie must NOT also be counted under IsFavorite=false"
    );

    // Cleanup
    let _ = emby_db::repo::items::delete_many(&pool, &[m1_v1, m1_v2, m2_v1, m2_v2]).await;
    let _ = emby_db::repo::libraries::delete(&pool, lib_id).await;
    let _ = emby_db::repo::users::delete(&pool, user_id).await;
}

/// Contract 2 (M1): Deleting the primary version of a multi-version entity when
/// a sibling survives must migrate/merge `user_item_data`, `collection_items`,
/// and `playlist_items` to the surviving primary version instead of letting
/// `ON DELETE CASCADE` wipe them out.
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn deleting_primary_version_migrates_userdata_collections_and_playlists_to_survivor() {
    let pool = test_pool().await;
    let suffix = Uuid::new_v4().simple().to_string();

    let user_id = emby_db::repo::users::insert(
        &pool,
        &format!("migrate-user-{suffix}"),
        "",
        &json!({ "IsAdministrator": false, "EnableAllFolders": true }),
        &json!({}),
    )
    .await
    .unwrap();
    let lib_id = emby_db::repo::libraries::insert(
        &pool,
        &format!("Migrate Lib {suffix}"),
        "movies",
        &json!(["/tmp/migrate-lib"]),
        &json!({}),
    )
    .await
    .unwrap();

    let mut v1_in = empty_media_insert(format!("Upgraded Movie {suffix}"), "Movie", lib_id);
    v1_in.path = Some(format!("/tmp/migrate-lib/movie-{suffix}-1080p.mkv"));
    v1_in.source_group = Some(format!("grp-mig-{suffix}"));
    v1_in.run_time_ticks = Some(72_000_000_000);
    let v1 = emby_db::repo::items::insert(&pool, &v1_in).await.unwrap();

    let mut v2_in = empty_media_insert(format!("Upgraded Movie {suffix}"), "Movie", lib_id);
    v2_in.path = Some(format!("/tmp/migrate-lib/movie-{suffix}-4k.mkv"));
    v2_in.source_group = Some(format!("grp-mig-{suffix}"));
    v2_in.run_time_ticks = Some(72_000_000_000);
    let v2 = emby_db::repo::items::insert(&pool, &v2_in).await.unwrap();

    // Record user_item_data on V1 (primary)
    emby_db::repo::playstate::update_from_user_data(&pool, user_id, v1, 300_000_000, true, Some(3))
        .await
        .unwrap();
    emby_db::repo::playstate::set_favorite(&pool, user_id, v1, true)
        .await
        .unwrap();

    // V2 shares the same entity `user_data_key`, so it immediately sees V1's
    // state and updating resume position via V2 updates the shared work state.
    let shared_before_delete = emby_db::repo::playstate::get(&pool, user_id, v2)
        .await
        .unwrap()
        .expect("V2 must share V1's content-addressed user_item_data");
    assert!(shared_before_delete.played);
    assert!(shared_before_delete.is_favorite);
    assert_eq!(shared_before_delete.play_count, 3);

    emby_db::repo::playstate::update_from_user_data(&pool, user_id, v2, 20_000_000, false, None)
        .await
        .unwrap();
    let latest = emby_db::repo::playstate::get(&pool, user_id, v2)
        .await
        .unwrap()
        .unwrap();

    // Add V1 to a collection and a playlist
    let col_id = emby_db::repo::collections::insert_with_items(
        &pool,
        &format!("Migrate BoxSet {suffix}"),
        None,
        &[v1],
        false,
    )
    .await
    .unwrap();
    let (pl_id, _) = emby_db::repo::playlists::insert_with_items(
        &pool,
        &format!("Migrate Playlist {suffix}"),
        user_id,
        Some("Video"),
        &[v1],
    )
    .await
    .unwrap();

    // Delete V1 (e.g. 1080p removed after 4K upgrade); V2 survives
    let cleanup = emby_db::repo::items::delete_many(&pool, &[v1])
        .await
        .unwrap();
    assert_eq!(cleanup.version_ids, vec![v1]);
    assert!(
        cleanup.entity_ids.is_empty(),
        "Entity must survive while V2 still exists"
    );

    // V2 must retain the shared user_item_data, collection membership, and playlist entry
    let preserved_ud = emby_db::repo::playstate::get(&pool, user_id, v2)
        .await
        .unwrap()
        .expect("user_item_data must survive deletion of version V1");
    assert!(!preserved_ud.played);
    assert!(preserved_ud.is_favorite);
    assert_eq!(preserved_ud.playback_position_ticks, 20_000_000);
    assert_eq!(preserved_ud.last_played_date, latest.last_played_date);
    assert_eq!(preserved_ud.play_count, 3);

    let col_items = emby_db::repo::collections::get_item_ids(&pool, col_id)
        .await
        .unwrap();
    assert_eq!(
        col_items,
        vec![v2],
        "collection_items must resolve to surviving version V2"
    );

    let pl_items = emby_db::repo::playlists::get_items(&pool, pl_id)
        .await
        .unwrap();
    assert_eq!(
        pl_items.iter().map(|e| e.item_id).collect::<Vec<_>>(),
        vec![Some(v2)],
        "playlist_items must resolve to surviving version V2"
    );

    // Cleanup
    let _ = emby_db::repo::playlists::delete(&pool, pl_id).await;
    let _ = emby_db::repo::collections::delete(&pool, col_id).await;
    let _ = emby_db::repo::items::delete(&pool, v2).await;
    let _ = emby_db::repo::libraries::delete(&pool, lib_id).await;
    let _ = emby_db::repo::users::delete(&pool, user_id).await;
}

/// Contract 3 (M2): `get_next_up_global` and
/// `list_library_movie_version_ids_by_tmdb_collection` must always select
/// `media_entities.primary_version_id` rather than an arbitrary secondary version.
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn next_up_global_and_tmdb_collection_always_select_primary_version_id() {
    let pool = test_pool().await;
    let suffix = Uuid::new_v4().simple().to_string();

    let user_id = emby_db::repo::users::insert(
        &pool,
        &format!("prim-user-{suffix}"),
        "",
        &json!({ "IsAdministrator": false, "EnableAllFolders": true }),
        &json!({}),
    )
    .await
    .unwrap();
    let tv_lib = emby_db::repo::libraries::insert(
        &pool,
        &format!("Prim TV Lib {suffix}"),
        "tvshows",
        &json!(["/tmp/prim-tv"]),
        &json!({}),
    )
    .await
    .unwrap();
    let mv_lib = emby_db::repo::libraries::insert(
        &pool,
        &format!("Prim Movie Lib {suffix}"),
        "movies",
        &json!(["/tmp/prim-mv"]),
        &json!({}),
    )
    .await
    .unwrap();

    // TV Series + Season + Ep 1 (watched) + Ep 2 (2 versions where LARGER UUID is probed/primary)
    let mut series_in = empty_media_insert(format!("Prim Series {suffix}"), "Series", tv_lib);
    series_in.is_folder = true;
    series_in.is_synthetic = true;
    let series_id = emby_db::repo::items::insert(&pool, &series_in)
        .await
        .unwrap();

    let mut season_in = empty_media_insert("Season 1".into(), "Season", tv_lib);
    season_in.is_folder = true;
    season_in.is_synthetic = true;
    season_in.parent_id = Some(series_id);
    season_in.series_id = Some(series_id);
    season_in.index_number = Some(1);
    let season_id = emby_db::repo::items::insert(&pool, &season_in)
        .await
        .unwrap();

    let mut ep1_in = empty_media_insert("Ep 1".into(), "Episode", tv_lib);
    ep1_in.parent_id = Some(season_id);
    ep1_in.series_id = Some(series_id);
    ep1_in.season_id = Some(season_id);
    ep1_in.parent_index_number = Some(1);
    ep1_in.index_number = Some(1);
    ep1_in.path = Some(format!("/tmp/prim-tv/{suffix}/s01e01.mkv"));
    ep1_in.run_time_ticks = Some(25_000_000_000);
    let ep1_id = emby_db::repo::items::insert(&pool, &ep1_in).await.unwrap();

    let mut ep2_a_in = empty_media_insert("Ep 2".into(), "Episode", tv_lib);
    ep2_a_in.parent_id = Some(season_id);
    ep2_a_in.series_id = Some(series_id);
    ep2_a_in.season_id = Some(season_id);
    ep2_a_in.parent_index_number = Some(1);
    ep2_a_in.index_number = Some(2);
    ep2_a_in.source_group = Some(format!("ep2-grp-{suffix}"));
    ep2_a_in.path = Some(format!("/tmp/prim-tv/{suffix}/s01e02-a.mkv"));
    let ep2_a = emby_db::repo::items::insert(&pool, &ep2_a_in)
        .await
        .unwrap();

    let mut ep2_b_in = empty_media_insert("Ep 2".into(), "Episode", tv_lib);
    ep2_b_in.parent_id = Some(season_id);
    ep2_b_in.series_id = Some(series_id);
    ep2_b_in.season_id = Some(season_id);
    ep2_b_in.parent_index_number = Some(1);
    ep2_b_in.index_number = Some(2);
    ep2_b_in.source_group = Some(format!("ep2-grp-{suffix}"));
    ep2_b_in.path = Some(format!("/tmp/prim-tv/{suffix}/s01e02-b.mkv"));
    let ep2_b = emby_db::repo::items::insert(&pool, &ep2_b_in)
        .await
        .unwrap();

    // Give the LARGER UUID a probed run_time_ticks so it becomes primary_version_id,
    // while the SMALLER UUID stays NULL (so ORDER BY version.id ASC would pick the wrong one!).
    let ep2_primary = ep2_a.max(ep2_b);
    emby_db::repo::items::update_media_info(
        &pool,
        ep2_primary,
        &json!([]),
        &json!([]),
        Some("hevc"),
        Some("aac"),
        Some(1920),
        Some(1080),
        Some(24.0),
        Some("mkv"),
        Some(1_000_000),
        Some(25_000_000_000),
    )
    .await
    .unwrap();

    emby_db::repo::playstate::mark_played(&pool, user_id, ep1_id, Utc::now())
        .await
        .unwrap();

    let (next_up_rows, _) = emby_db::repo::items::get_next_up_global(
        &pool,
        user_id,
        &[tv_lib],
        None,
        false,
        None,
        0,
        10,
    )
    .await
    .unwrap();
    let next_up_ids: Vec<Uuid> = next_up_rows.iter().map(|r| r.id).collect();
    assert_eq!(
        next_up_ids,
        vec![ep2_primary],
        "get_next_up_global must return primary_version_id ({ep2_primary}), got {next_up_ids:?}"
    );

    // TMDB collection movie: older unprobed version vs newer probed version (primary_version_id)
    let tmdb_col_id = format!("col-{suffix}");
    let mut mv_old_in = empty_media_insert(format!("Saga Part 1 {suffix}"), "Movie", mv_lib);
    mv_old_in.path = Some(format!("/tmp/prim-mv/{suffix}/old.mkv"));
    mv_old_in.source_group = Some(format!("mv-col-grp-{suffix}"));
    mv_old_in.date_created = Utc::now() - Duration::hours(2);
    mv_old_in.tmdb_collection_id = Some(tmdb_col_id.clone());
    mv_old_in.tmdb_collection_name = Some("Saga Collection".into());
    let mv_old = emby_db::repo::items::insert(&pool, &mv_old_in)
        .await
        .unwrap();

    let mut mv_new_in = empty_media_insert(format!("Saga Part 1 {suffix}"), "Movie", mv_lib);
    mv_new_in.path = Some(format!("/tmp/prim-mv/{suffix}/new-probed.mkv"));
    mv_new_in.source_group = Some(format!("mv-col-grp-{suffix}"));
    mv_new_in.date_created = Utc::now();
    mv_new_in.run_time_ticks = Some(72_000_000_000);
    let mv_new = emby_db::repo::items::insert(&pool, &mv_new_in)
        .await
        .unwrap();

    let col_version_ids =
        emby_db::repo::collections::list_library_movie_version_ids_by_tmdb_collection(
            &pool,
            mv_lib,
            &tmdb_col_id,
        )
        .await
        .unwrap();
    assert_eq!(
        col_version_ids,
        vec![mv_new],
        "TMDB collection movie lookup must select primary_version_id ({mv_new}), not older unprobed {mv_old}"
    );

    // Cleanup
    let _ = emby_db::repo::items::delete_many(
        &pool,
        &[ep1_id, ep2_a, ep2_b, season_id, series_id, mv_old, mv_new],
    )
    .await;
    let _ = emby_db::repo::libraries::delete(&pool, tv_lib).await;
    let _ = emby_db::repo::libraries::delete(&pool, mv_lib).await;
    let _ = emby_db::repo::users::delete(&pool, user_id).await;
}

/// Contract 4 (H3, H4, L1): `people::upsert_stubs` must handle duplicate
/// `identity_key` entries in one batch without failing with SQLSTATE 21000,
/// and `/Persons` + `/Persons?SearchTerm=` must resolve Unicode-accented person
/// names (e.g. `"Édith Piaf"`) using full Unicode lowercasing and bigram search.
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn people_upsert_stubs_deduplicates_and_unicode_person_lookup_works() {
    let app = TestApp::spawn().await;
    let pool = test_pool().await;
    let suffix = Uuid::new_v4().simple().to_string();

    let edith_key = format!("tmdb-edith-{suffix}");
    let dup_key = format!("tmdb-dup-{suffix}");
    let edith_name = format!("Édith Piaf {suffix}");

    // Deliberately pass duplicate identity_keys in reverse order with split fields
    let stubs = vec![
        emby_db::repo::people::PersonStub {
            identity_key: dup_key.clone(),
            name: String::new(),
            provider_ids: json!({ "Tmdb": "1001" }),
            image_url: None,
        },
        emby_db::repo::people::PersonStub {
            identity_key: edith_key.clone(),
            name: edith_name.clone(),
            provider_ids: json!({ "Tmdb": "2002" }),
            image_url: Some("https://example.invalid/edith.jpg".into()),
        },
        emby_db::repo::people::PersonStub {
            identity_key: dup_key.clone(),
            name: format!("Duplicate Actor {suffix}"),
            provider_ids: json!({ "Imdb": "nm0001001" }),
            image_url: Some("https://example.invalid/dup.jpg".into()),
        },
    ];
    let rows = emby_db::repo::people::upsert_stubs(&pool, &stubs)
        .await
        .expect("upsert_stubs must deduplicate duplicate identity_keys instead of crashing");
    assert_eq!(rows.len(), 2);
    let dup_row = rows.iter().find(|r| r.identity_key == dup_key).unwrap();
    assert_eq!(dup_row.name, format!("Duplicate Actor {suffix}"));
    assert_eq!(dup_row.provider_ids["Tmdb"], "1001");
    assert_eq!(dup_row.provider_ids["Imdb"], "nm0001001");
    assert_eq!(
        dup_row.image_url.as_deref(),
        Some("https://example.invalid/dup.jpg")
    );
    let edith_row = rows.iter().find(|r| r.identity_key == edith_key).unwrap();
    let edith_pub = edith_row.public_id.to_string();

    // Attach Édith Piaf to a movie in a library and query /Persons?SearchTerm=Édith
    let user_id = emby_db::repo::users::insert(
        &pool,
        &format!("unicode-user-{suffix}"),
        "",
        &json!({ "IsAdministrator": false, "EnableAllFolders": true }),
        &json!({}),
    )
    .await
    .unwrap();
    let token = authenticate(
        &app,
        &format!("unicode-user-{suffix}"),
        &format!("u-{suffix}"),
    )
    .await;
    let lib_id = emby_db::repo::libraries::insert(
        &pool,
        &format!("Unicode Lib {suffix}"),
        "movies",
        &json!(["/tmp/unicode-lib"]),
        &json!({}),
    )
    .await
    .unwrap();
    let mut mv_in = empty_media_insert(format!("La Vie {suffix}"), "Movie", lib_id);
    mv_in.path = Some(format!("/tmp/unicode-lib/{suffix}.mkv"));
    mv_in.people = json!([{ "Name": edith_name, "Id": edith_key, "Type": "Actor" }]);
    let mv_id = emby_db::repo::items::insert(&pool, &mv_in).await.unwrap();

    // Search with uppercase Unicode É (%C3%89dith) -> must find Édith AND resolve stored numeric public_id
    let resp: Value = app
        .get(&format!(
            "/Persons?UserId={user_id}&SearchTerm=%C3%89dith%20Piaf%20{suffix}"
        ))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let items = resp["Items"].as_array().unwrap();
    assert_eq!(
        items.len(),
        1,
        "Expected Édith Piaf in /Persons search, got {resp}"
    );
    assert_eq!(
        items[0]["Id"].as_str(),
        Some(edith_pub.as_str()),
        "Unicode-accented person must resolve stored canonical person public_id instead of synthetic fallback"
    );

    // Cleanup
    let _ = emby_db::repo::items::delete(&pool, mv_id).await;
    let _ = emby_db::repo::libraries::delete(&pool, lib_id).await;
    let _ = emby_db::repo::users::delete(&pool, user_id).await;
    let _ = sqlx::query("DELETE FROM people WHERE identity_key = ANY($1)")
        .bind(vec![edith_key, dup_key])
        .execute(&pool)
        .await;
}

/// Contract 5 (M4, M5, L2):
/// - `reset_provider_identity_for_version` clears `tmdb_collection_id`/`tmdb_collection_name`.
/// - `update_chapters` syncs typed `intro_start_ticks`/`intro_end_ticks`/`credits_start_ticks`
///   so `list_episode_intros` works strictly from indexed typed columns.
/// - `POST /Videos/MergeVersions` and `DELETE /Items/{id}` refresh `library_item_counts`
///   immediately so `/Items/Counts` stays accurate.
/// - `tasks::request_cancel` atomically rejects non-running/missing tasks.
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn metadata_reset_chapters_intros_counts_refresh_and_task_cancel_contracts() {
    let app = TestApp::spawn().await;
    let pool = test_pool().await;
    let suffix = Uuid::new_v4().simple().to_string();

    let admin_id = emby_db::repo::users::insert(
        &pool,
        &format!("m5-admin-{suffix}"),
        "",
        &json!({
            "IsAdministrator": true,
            "EnableAllFolders": true,
            "EnableContentDeletion": true
        }),
        &json!({}),
    )
    .await
    .unwrap();
    let lib_id = emby_db::repo::libraries::insert(
        &pool,
        &format!("M5 Lib {suffix}"),
        "movies",
        &json!(["/tmp/m5-lib"]),
        &json!({}),
    )
    .await
    .unwrap();
    let viewer_id = emby_db::repo::users::insert(
        &pool,
        &format!("m5-viewer-{suffix}"),
        "",
        &json!({
            "IsAdministrator": false,
            "EnableAllFolders": false,
            "EnabledFolders": [lib_id.simple().to_string()]
        }),
        &json!({}),
    )
    .await
    .unwrap();
    let admin_token =
        authenticate(&app, &format!("m5-admin-{suffix}"), &format!("a-{suffix}")).await;
    let viewer_token =
        authenticate(&app, &format!("m5-viewer-{suffix}"), &format!("v-{suffix}")).await;

    // 1. reset_provider_identity_for_version must clear tmdb_collection_id & tmdb_collection_name
    let mut m1_in = empty_media_insert(format!("Collection Movie {suffix}"), "Movie", lib_id);
    m1_in.path = Some(format!("/tmp/m5-lib/m1-{suffix}.mkv"));
    m1_in.provider_ids = json!({ "Tmdb": format!("90001{suffix}") });
    m1_in.tmdb_collection_id = Some("77777".into());
    m1_in.tmdb_collection_name = Some("Old Collection".into());
    let m1 = emby_db::repo::items::insert(&pool, &m1_in).await.unwrap();

    emby_db::repo::items::reset_provider_identity_for_version(&pool, m1)
        .await
        .unwrap();
    let m1_after = emby_db::repo::items::get_by_id(&pool, m1)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        m1_after.tmdb_collection_id, None,
        "reset_provider_identity_for_version must clear stale tmdb_collection_id"
    );
    assert_eq!(
        m1_after.tmdb_collection_name, None,
        "reset_provider_identity_for_version must clear stale tmdb_collection_name"
    );

    // 2. update_chapters must sync typed intro_start_ticks/intro_end_ticks/credits_start_ticks
    let mut ep_in = empty_media_insert(format!("Intro Ep {suffix}"), "Episode", lib_id);
    ep_in.path = Some(format!("/tmp/m5-lib/ep-{suffix}.mkv"));
    let ep = emby_db::repo::items::insert(&pool, &ep_in).await.unwrap();
    let ep_pub = emby_db::repo::items::get_by_id(&pool, ep)
        .await
        .unwrap()
        .unwrap()
        .public_id;
    emby_db::repo::items::update_chapters(
        &pool,
        ep,
        &json!([
            { "StartPositionTicks": 100_000_000_i64, "Name": "IntroStart", "MarkerType": "IntroStart" },
            { "StartPositionTicks": 900_000_000_i64, "Name": "IntroEnd", "MarkerType": "IntroEnd" },
            { "StartPositionTicks": 20_000_000_000_i64, "Name": "CreditsStart", "MarkerType": "CreditsStart" }
        ]),
    )
    .await
    .unwrap();
    let ep_after = emby_db::repo::items::get_by_id(&pool, ep)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        ep_after.intro_start_ticks,
        Some(100_000_000),
        "update_chapters must populate typed intro_start_ticks"
    );
    assert_eq!(
        ep_after.intro_end_ticks,
        Some(900_000_000),
        "update_chapters must populate typed intro_end_ticks"
    );
    assert_eq!(
        ep_after.credits_start_ticks,
        Some(20_000_000_000),
        "update_chapters must populate typed credits_start_ticks"
    );
    let intros = emby_db::repo::items::list_episode_intros(&pool)
        .await
        .unwrap();
    assert!(
        intros
            .iter()
            .any(|(pid, _, s, e)| *pid == ep_pub && *s == 100_000_000 && *e == 900_000_000),
        "list_episode_intros must include the episode updated via update_chapters"
    );

    // 3. library_item_counts stays fresh after Videos/MergeVersions and DELETE /Items/{id}
    let mut m2_in = empty_media_insert(format!("Merge Movie A {suffix}"), "Movie", lib_id);
    m2_in.path = Some(format!("/tmp/m5-lib/m2-{suffix}.mkv"));
    let m2 = emby_db::repo::items::insert(&pool, &m2_in).await.unwrap();
    let mut m3_in = empty_media_insert(format!("Merge Movie B {suffix}"), "Movie", lib_id);
    m3_in.path = Some(format!("/tmp/m5-lib/m3-{suffix}.mkv"));
    let m3 = emby_db::repo::items::insert(&pool, &m3_in).await.unwrap();

    emby_db::repo::items::refresh_library_item_counts(&pool, lib_id)
        .await
        .unwrap();
    let counts_initial: Value = app
        .get(&format!("/Items/Counts?UserId={viewer_id}"))
        .header("X-Emby-Token", &viewer_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(counts_initial["MovieCount"], 3);

    // Merge m2 and m3 -> MovieCount must drop from 3 to 2 immediately
    let merge_resp = app
        .post(&format!("/Videos/MergeVersions?Ids={m2},{m3}"))
        .header("X-Emby-Token", &admin_token)
        .send()
        .await
        .unwrap();
    assert_eq!(merge_resp.status(), 204);

    let counts_after_merge: Value = app
        .get(&format!("/Items/Counts?UserId={viewer_id}"))
        .header("X-Emby-Token", &viewer_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        counts_after_merge["MovieCount"], 2,
        "Videos/MergeVersions must refresh library_item_counts immediately"
    );

    // Delete m1 via API -> MovieCount must drop from 2 to 1 immediately
    let m1_pub = m1_after.public_id;
    let del_resp = app
        .delete(&format!("/Items/{m1_pub}"))
        .header("X-Emby-Token", &admin_token)
        .send()
        .await
        .unwrap();
    assert_eq!(del_resp.status(), 204);

    let counts_after_del: Value = app
        .get(&format!("/Items/Counts?UserId={viewer_id}"))
        .header("X-Emby-Token", &viewer_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        counts_after_del["MovieCount"], 1,
        "DELETE /Items/{{id}} must refresh library_item_counts immediately"
    );

    // 4. tasks::request_cancel returns NotFound for unknown ID and NotRunning for Idle task
    assert!(matches!(
        emby_db::repo::tasks::request_cancel(&pool, &format!("missing-task-{suffix}"))
            .await
            .unwrap(),
        emby_db::repo::tasks::CancelTaskResult::NotFound
    ));
    let task_id = format!("idle-task-{suffix}");
    sqlx::query(
        r#"INSERT INTO scheduled_tasks (id, key, name, state, triggers)
           VALUES ($1, $2, $3, 'Idle', '[]'::jsonb)"#,
    )
    .bind(&task_id)
    .bind(&task_id)
    .bind("Idle Test Task")
    .execute(&pool)
    .await
    .unwrap();
    assert!(matches!(
        emby_db::repo::tasks::request_cancel(&pool, &task_id)
            .await
            .unwrap(),
        emby_db::repo::tasks::CancelTaskResult::NotRunning
    ));

    // Cleanup
    let _ = sqlx::query("DELETE FROM scheduled_tasks WHERE id = $1")
        .bind(&task_id)
        .execute(&pool)
        .await;
    let _ = emby_db::repo::items::delete_many(&pool, &[m2, m3, ep]).await;
    let _ = emby_db::repo::libraries::delete(&pool, lib_id).await;
    let _ = emby_db::repo::users::delete(&pool, viewer_id).await;
    let _ = emby_db::repo::users::delete(&pool, admin_id).await;
}

#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn concurrent_probe_and_subtitle_edits_keep_both_stream_lists_in_sync() {
    use emby_db::repo::items;
    let pool = test_pool().await;
    let suffix = Uuid::new_v4();
    let lib_id = emby_db::repo::libraries::insert(
        &pool,
        &format!("Probe {suffix}"),
        "movies",
        &json!(["/tmp/probe"]),
        &json!({}),
    )
    .await
    .unwrap();
    let mut movie = empty_media_insert(format!("Probe {suffix}"), "Movie", lib_id);
    movie.path = Some(format!("/tmp/probe/{suffix}.mkv"));
    movie.media_streams = json!([
        {"Type": "Subtitle", "Index": 1, "IsExternal": true, "Path": "sidecar.srt"}
    ]);
    let id = items::insert(&pool, &movie).await.unwrap();
    let fields = emby_core::media_info::ProbedMediaFields {
        media_streams: json!([{"Type": "Video", "Index": 0}]),
        media_sources: json!([{"Id": "main"}]),
        video_codec: Some("h264".into()),
        audio_codec: None,
        width: None,
        height: None,
        frame_rate: None,
        container: None,
        size: None,
        bitrate: None,
        run_time_ticks: None,
        has_av_stream: true,
    };
    let (probe, upload, deletion) = tokio::join!(
        items::persist_probed_media(&pool, id, &fields),
        items::edit_media_streams(&pool, id, |streams| {
            streams.push(json!({
                "Type": "Subtitle", "Index": 2, "IsExternal": true, "Path": "upload.srt"
            }));
            Ok(())
        }),
        items::edit_media_streams(&pool, id, |streams| {
            streams.retain(|stream| stream["Path"] != "sidecar.srt");
            Ok(())
        }),
    );
    probe.unwrap();
    upload.unwrap();
    deletion.unwrap();
    let row = items::get_by_id(&pool, id).await.unwrap().unwrap();
    assert_eq!(row.media_streams.as_array().unwrap().len(), 2);
    assert_eq!(row.media_streams[0]["Type"], "Video");
    assert_eq!(row.media_streams[1]["Path"], "upload.srt");
    assert_eq!(row.media_sources[0]["MediaStreams"], row.media_streams);
    emby_db::repo::libraries::delete(&pool, lib_id)
        .await
        .unwrap();
}
