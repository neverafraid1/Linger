//! Integration coverage for canonical media entities, presentations, and playable versions.

use crate::common::TestApp;
use emby_db::repo::items::{self, MediaItemInsert, MediaItemUpdate};
use serde_json::json;
use std::{sync::Arc, time::Duration};
use uuid::Uuid;

fn movie_version(library_id: Uuid, name: &str, path: &str, source_group: &str) -> MediaItemInsert {
    MediaItemInsert {
        name: name.into(),
        sort_name: Some(name.to_lowercase()),
        item_type: "Movie".into(),
        library_id,
        path: Some(path.into()),
        source_group: Some(source_group.into()),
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
    }
}

fn episode_version(
    library_id: Uuid,
    series_id: Uuid,
    season_id: Uuid,
    name: &str,
    path: &str,
) -> MediaItemInsert {
    MediaItemInsert {
        name: name.into(),
        sort_name: Some(name.to_lowercase()),
        item_type: "Episode".into(),
        library_id,
        parent_id: Some(season_id),
        series_id: Some(series_id),
        season_id: Some(season_id),
        index_number: Some(1),
        parent_index_number: Some(1),
        path: Some(path.into()),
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
        extra_data: json!({ "SeriesName": "Versioned Series", "SeasonName": "Season 1" }),
        media_sources: json!([{
            "Id": format!("source-{}", Uuid::new_v4()),
            "Path": path,
            "Name": name,
            "Protocol": "File",
            "Container": "mkv",
            "SupportsDirectPlay": true,
            "SupportsDirectStream": true,
            "SupportsTranscoding": true
        }]),
        media_streams: json!([]),
        ..Default::default()
    }
}

fn tmdb_update(name: &str, tmdb_id: &str) -> MediaItemUpdate {
    MediaItemUpdate {
        name: Some(name.into()),
        sort_name: Some(name.to_lowercase()),
        provider_ids: Some(json!({ "Tmdb": tmdb_id })),
        ..Default::default()
    }
}

fn synthetic_hierarchy_version(
    library_id: Uuid,
    name: &str,
    item_type: &str,
    parent_id: Option<Uuid>,
    series_id: Option<Uuid>,
) -> MediaItemInsert {
    MediaItemInsert {
        name: name.into(),
        sort_name: Some(name.to_lowercase()),
        item_type: item_type.into(),
        parent_id,
        series_id,
        library_id,
        is_folder: true,
        is_synthetic: true,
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
    }
}

#[tokio::test]
#[ignore = "requires PostgreSQL (run with --include-ignored)"]
async fn duplicate_synthetic_series_collapses_into_the_canonical_hierarchy() {
    let database_url = std::env::var("TEST_DATABASE_URL")
        .or_else(|_| std::env::var("DATABASE_URL"))
        .unwrap_or_else(|_| "postgres://linlang:password@localhost:5432/linlang_test".into());
    let pool = emby_db::pool::create_pool(&database_url, 4)
        .await
        .expect("Cannot connect to test database");
    emby_db::pool::run_migrations(&pool)
        .await
        .expect("Test database migration failed");

    let library_id = Uuid::new_v4();
    sqlx::query("INSERT INTO libraries (id, name, type) VALUES ($1, $2, 'tvshows')")
        .bind(library_id)
        .bind(format!("Synthetic hierarchy merge {library_id}"))
        .execute(&pool)
        .await
        .expect("Cannot create test library");

    let target_series = items::insert(
        &pool,
        &synthetic_hierarchy_version(library_id, "Sex Education", "Series", None, None),
    )
    .await
    .expect("Cannot create canonical series");
    items::update_metadata(&pool, target_series, &tmdb_update("性爱自修室", "81356"))
        .await
        .expect("Cannot identify canonical series");

    let duplicate_series = items::insert(
        &pool,
        &synthetic_hierarchy_version(library_id, "Sex Education", "Series", None, None),
    )
    .await
    .expect("Cannot create duplicate series");
    let duplicate_season = items::insert(
        &pool,
        &synthetic_hierarchy_version(
            library_id,
            "Season 1",
            "Season",
            Some(duplicate_series),
            Some(duplicate_series),
        ),
    )
    .await
    .expect("Cannot create duplicate season");

    let canonical_version =
        items::update_metadata(&pool, duplicate_series, &tmdb_update("性爱自修室", "81356"))
            .await
            .expect("Cannot merge duplicate synthetic series");
    assert_eq!(canonical_version, target_series);
    assert!(
        items::get_by_id(&pool, duplicate_series)
            .await
            .expect("Cannot query duplicate series")
            .is_none()
    );

    let season = items::get_by_id(&pool, duplicate_season)
        .await
        .expect("Cannot load child season")
        .expect("Child season disappeared");
    assert_eq!(season.parent_id, Some(target_series));
    assert_eq!(season.series_id, Some(target_series));
    assert!(!season.is_playable());
    let synthetic_series_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM media_versions WHERE entity_id = (SELECT entity_id FROM media_versions WHERE id = $1) AND is_synthetic",
    )
    .bind(target_series)
    .fetch_one(&pool)
    .await
    .expect("Cannot count canonical synthetic versions");
    assert_eq!(synthetic_series_count, 1);

    sqlx::query("DELETE FROM libraries WHERE id = $1")
        .bind(library_id)
        .execute(&pool)
        .await
        .expect("Cannot remove test library");
}

#[tokio::test]
#[ignore = "requires PostgreSQL (run with --include-ignored)"]
async fn source_group_versions_share_metadata_but_keep_presentations_separate() {
    let database_url = std::env::var("TEST_DATABASE_URL")
        .or_else(|_| std::env::var("DATABASE_URL"))
        .unwrap_or_else(|_| "postgres://linlang:password@localhost:5432/linlang_test".into());
    let pool = emby_db::pool::create_pool(&database_url, 4)
        .await
        .expect("Cannot connect to test database");
    emby_db::pool::run_migrations(&pool)
        .await
        .expect("Test database migration failed");

    let library_id = Uuid::new_v4();
    sqlx::query("INSERT INTO libraries (id, name, type) VALUES ($1, $2, 'movies')")
        .bind(library_id)
        .bind(format!("Canonical versions {library_id}"))
        .execute(&pool)
        .await
        .expect("Cannot create test library");

    let make_version = |name: &str, path: &str, source_group: &str| MediaItemInsert {
        name: name.into(),
        sort_name: Some("train to busan".into()),
        item_type: "Movie".into(),
        library_id,
        path: Some(path.into()),
        source_group: Some(source_group.into()),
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
        media_sources: json!([{
            "Id": format!("source-{}", Uuid::new_v4()),
            "Path": path,
            "Name": name,
            "Protocol": "File",
            "Container": "mkv",
            "SupportsDirectPlay": true,
            "SupportsDirectStream": true,
            "SupportsTranscoding": true
        }]),
        media_streams: json!([]),
        ..Default::default()
    };
    let first_id = items::insert(
        &pool,
        &make_version(
            "Train to Busan 1080p",
            "/media/Train to Busan (2016)/Train to Busan 1080p.mkv",
            "/media/Train to Busan (2016)",
        ),
    )
    .await
    .expect("Cannot create first version");
    let second_id = items::insert(
        &pool,
        &make_version(
            "Train to Busan 2160p",
            "/media/Train to Busan (2016)/Train to Busan 2160p.mkv",
            "/media/Train to Busan (2016)",
        ),
    )
    .await
    .expect("Cannot create second version");
    let third_id = items::insert(
        &pool,
        &make_version(
            "Train to Busan director's cut",
            "/media/Archive/Train to Busan (2016)/Train to Busan director's cut.mkv",
            "/media/Archive/Train to Busan (2016)",
        ),
    )
    .await
    .expect("Cannot create third version");

    let first_before = items::get_by_id(&pool, first_id)
        .await
        .expect("Cannot load first version")
        .expect("First version disappeared");
    let second_before = items::get_by_id(&pool, second_id)
        .await
        .expect("Cannot load second version")
        .expect("Second version disappeared");
    let third_before = items::get_by_id(&pool, third_id)
        .await
        .expect("Cannot load third version")
        .expect("Third version disappeared");
    assert_eq!(first_before.entity_id, second_before.entity_id);
    let source_id = second_before.media_sources[0]["Id"].as_str().unwrap();
    let selected = items::get_by_entity_media_source_id(&pool, first_before.entity_id, source_id)
        .await
        .expect("Alternate source lookup must execute valid SQL")
        .expect("Alternate source must select its physical version");
    assert_eq!(selected.id, second_id);
    assert!(selected.is_playable());
    assert_eq!(first_before.presentation_id, second_before.presentation_id);
    assert_ne!(first_before.entity_id, third_before.entity_id);
    assert_ne!(first_before.presentation_id, third_before.presentation_id);

    let update = || MediaItemUpdate {
        name: Some("Train to Busan".into()),
        provider_ids: Some(json!({ "Tmdb": "146" , "Imdb": "tt5700672" })),
        ..Default::default()
    };
    // Identify the separate directory first, then concurrently identify the
    // already multi-version source group. This exercises entity-wide merging.
    items::update_metadata(&pool, third_id, &update())
        .await
        .expect("Cannot identify third version");
    let first_update = update();
    let second_update = update();
    let (first_result, second_result) = tokio::join!(
        items::update_metadata(&pool, first_id, &first_update),
        items::update_metadata(&pool, second_id, &second_update),
    );
    first_result.expect("Cannot identify first version");
    second_result.expect("Cannot identify second version");

    let first = items::get_by_id(&pool, first_id)
        .await
        .expect("Cannot load first version")
        .expect("First version disappeared");
    let second = items::get_by_id(&pool, second_id)
        .await
        .expect("Cannot load second version")
        .expect("Second version disappeared");
    let third = items::get_by_id(&pool, third_id)
        .await
        .expect("Cannot load third version")
        .expect("Third version disappeared");
    assert_eq!(first.entity_id, second.entity_id);
    assert_eq!(first.entity_id, third.entity_id);
    assert_eq!(first.presentation_id, second.presentation_id);
    assert_ne!(first.presentation_id, third.presentation_id);
    assert_eq!(first.name, "Train to Busan");
    assert_eq!(second.name, "Train to Busan");

    let entity_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM media_entities WHERE library_id = $1")
            .bind(library_id)
            .fetch_one(&pool)
            .await
            .expect("Cannot count media entities");
    let version_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM media_versions WHERE library_id = $1")
            .bind(library_id)
            .fetch_one(&pool)
            .await
            .expect("Cannot count media versions");
    let presentation_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM media_presentations WHERE library_id = $1")
            .bind(library_id)
            .fetch_one(&pool)
            .await
            .expect("Cannot count media presentations");
    let provider_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM media_entity_provider_ids WHERE entity_id = $1")
            .bind(first.entity_id)
            .fetch_one(&pool)
            .await
            .expect("Cannot count provider identifiers");
    assert_eq!(entity_count, 1);
    assert_eq!(version_count, 3);
    assert_eq!(presentation_count, 2);
    assert_eq!(provider_count, 2);

    let collapsed = items::query_items(
        &pool,
        &items::ItemQuery {
            library_id: Some(library_id),
            item_type: Some("Movie".into()),
            collapse_media_versions: true,
            limit: Some(20),
            ..Default::default()
        },
    )
    .await
    .expect("Cannot query movie presentations");
    assert_eq!(collapsed.total_count, 1);
    assert_eq!(collapsed.items.len(), 1);

    let first_presentation = items::get_by_presentation_ids(&pool, &[first.presentation_id])
        .await
        .expect("Cannot load first presentation");
    let third_presentation = items::get_by_presentation_ids(&pool, &[third.presentation_id])
        .await
        .expect("Cannot load third presentation");
    assert_eq!(first_presentation.len(), 2);
    assert_eq!(third_presentation.len(), 1);

    // Verify the Emby-facing contract as well as the DAO: browse returns one
    // canonical item, while detail and PlaybackInfo retain every selectable
    // physical version, including versions stored in another directory.
    let api_key = format!("canonical-versions-{library_id}");
    sqlx::query("INSERT INTO api_keys (key, name) VALUES ($1, $2)")
        .bind(&api_key)
        .bind("Canonical versions integration test")
        .execute(&pool)
        .await
        .expect("Cannot create integration-test API key");
    let library_public_id: i64 =
        sqlx::query_scalar("SELECT public_id FROM libraries WHERE id = $1")
            .bind(library_id)
            .fetch_one(&pool)
            .await
            .expect("Cannot load library public id");
    let app = TestApp::spawn().await;
    let nil_user = Uuid::nil();

    let browse: serde_json::Value = app
        .get_auth(
            &format!(
                "/Users/{nil_user}/Items?ParentId={library_public_id}&Recursive=true&IncludeItemTypes=Movie"
            ),
            &api_key,
        )
        .send()
        .await
        .expect("Movie browse request failed")
        .error_for_status()
        .expect("Movie browse returned an error")
        .json()
        .await
        .expect("Movie browse returned invalid JSON");
    assert_eq!(browse["TotalRecordCount"], 1);
    let item_id = browse["Items"][0]["Id"]
        .as_str()
        .expect("Browse item has no Id");

    let search: serde_json::Value = app
        .get_auth(
            &format!(
                "/Items?UserId={nil_user}&SearchTerm=Train%20to%20Busan&Recursive=true&IncludeItemTypes=Movie"
            ),
            &api_key,
        )
        .send()
        .await
        .expect("Movie search request failed")
        .error_for_status()
        .expect("Movie search returned an error")
        .json()
        .await
        .expect("Movie search returned invalid JSON");
    assert_eq!(search["TotalRecordCount"], 1);
    assert_eq!(search["Items"].as_array().map(Vec::len), Some(1));
    assert_eq!(search["Items"][0]["Id"], item_id);

    let detail: serde_json::Value = app
        .get_auth(&format!("/Users/{nil_user}/Items/{item_id}"), &api_key)
        .send()
        .await
        .expect("Movie detail request failed")
        .error_for_status()
        .expect("Movie detail returned an error")
        .json()
        .await
        .expect("Movie detail returned invalid JSON");
    assert_eq!(detail["MediaSources"].as_array().map(Vec::len), Some(3));

    let playback: serde_json::Value = app
        .get_auth(&format!("/Items/{item_id}/PlaybackInfo"), &api_key)
        .send()
        .await
        .expect("PlaybackInfo request failed")
        .error_for_status()
        .expect("PlaybackInfo returned an error")
        .json()
        .await
        .expect("PlaybackInfo returned invalid JSON");
    assert_eq!(playback["MediaSources"].as_array().map(Vec::len), Some(3));

    sqlx::query("DELETE FROM api_keys WHERE key = $1")
        .bind(&api_key)
        .execute(&pool)
        .await
        .expect("Cannot remove integration-test API key");

    sqlx::query("DELETE FROM libraries WHERE id = $1")
        .bind(library_id)
        .execute(&pool)
        .await
        .expect("Cannot remove test library");
}

#[tokio::test]
#[ignore = "requires PostgreSQL (run with --include-ignored)"]
async fn episode_versions_are_one_item_with_all_playable_sources() {
    let database_url = std::env::var("TEST_DATABASE_URL")
        .or_else(|_| std::env::var("DATABASE_URL"))
        .unwrap_or_else(|_| "postgres://linlang:password@localhost:5432/linlang_test".into());
    let pool = emby_db::pool::create_pool(&database_url, 4)
        .await
        .expect("Cannot connect to test database");
    emby_db::pool::run_migrations(&pool)
        .await
        .expect("Test database migration failed");

    let library_id = Uuid::new_v4();
    sqlx::query("INSERT INTO libraries (id, name, type) VALUES ($1, $2, 'tvshows')")
        .bind(library_id)
        .bind(format!("Versioned episode {library_id}"))
        .execute(&pool)
        .await
        .expect("Cannot create test library");
    let series_id = items::insert(
        &pool,
        &synthetic_hierarchy_version(library_id, "Versioned Series", "Series", None, None),
    )
    .await
    .expect("Cannot create test series");
    let season_id = items::insert(
        &pool,
        &synthetic_hierarchy_version(
            library_id,
            "Season 1",
            "Season",
            Some(series_id),
            Some(series_id),
        ),
    )
    .await
    .expect("Cannot create test season");

    let first_id = items::insert(
        &pool,
        &episode_version(
            library_id,
            series_id,
            season_id,
            "Pilot 1080p",
            "/media/Versioned Series/Season 1/Pilot 1080p.mkv",
        ),
    )
    .await
    .expect("Cannot create first episode version");
    let second_id = items::insert(
        &pool,
        &episode_version(
            library_id,
            series_id,
            season_id,
            "Pilot 2160p",
            "/archive/Versioned Series/Season 1/Pilot 2160p.mkv",
        ),
    )
    .await
    .expect("Cannot create second episode version");
    let update = || MediaItemUpdate {
        name: Some("Pilot".into()),
        provider_ids: Some(json!({ "Tmdb": "900001", "Tvdb": "800001" })),
        index_number: Some(1),
        parent_index_number: Some(1),
        ..Default::default()
    };
    items::update_metadata(&pool, first_id, &update())
        .await
        .expect("Cannot identify first episode version");
    items::update_metadata(&pool, second_id, &update())
        .await
        .expect("Cannot identify second episode version");

    let first = items::get_by_id(&pool, first_id)
        .await
        .expect("Cannot load first episode version")
        .expect("First episode version disappeared");
    let second = items::get_by_id(&pool, second_id)
        .await
        .expect("Cannot load second episode version")
        .expect("Second episode version disappeared");
    assert_eq!(first.entity_id, second.entity_id);
    assert_ne!(first.presentation_id, second.presentation_id);

    let collapsed = items::query_items(
        &pool,
        &items::ItemQuery {
            series_id: Some(series_id),
            item_type: Some("Episode".into()),
            collapse_media_versions: true,
            limit: Some(20),
            ..Default::default()
        },
    )
    .await
    .expect("Cannot query episode versions");
    assert_eq!(collapsed.total_count, 1);
    assert_eq!(collapsed.items.len(), 1);

    let api_key = format!("episode-versions-{library_id}");
    sqlx::query("INSERT INTO api_keys (key, name) VALUES ($1, $2)")
        .bind(&api_key)
        .bind("Episode versions integration test")
        .execute(&pool)
        .await
        .expect("Cannot create integration-test API key");
    let series_public_id: i64 =
        sqlx::query_scalar("SELECT public_id FROM media_versions WHERE id = $1")
            .bind(series_id)
            .fetch_one(&pool)
            .await
            .expect("Cannot load series public id");
    let app = TestApp::spawn().await;
    let nil_user = Uuid::nil();
    let episodes: serde_json::Value = app
        .get_auth(
            &format!("/Shows/{series_public_id}/Episodes?UserId={nil_user}"),
            &api_key,
        )
        .send()
        .await
        .expect("Episode browse request failed")
        .error_for_status()
        .expect("Episode browse returned an error")
        .json()
        .await
        .expect("Episode browse returned invalid JSON");
    assert_eq!(episodes["TotalRecordCount"], 1);
    let item_id = episodes["Items"][0]["Id"]
        .as_str()
        .expect("Episode browse item has no Id");

    let detail: serde_json::Value = app
        .get_auth(&format!("/Users/{nil_user}/Items/{item_id}"), &api_key)
        .send()
        .await
        .expect("Episode detail request failed")
        .error_for_status()
        .expect("Episode detail returned an error")
        .json()
        .await
        .expect("Episode detail returned invalid JSON");
    assert_eq!(detail["MediaSources"].as_array().map(Vec::len), Some(2));

    let playback: serde_json::Value = app
        .get_auth(&format!("/Items/{item_id}/PlaybackInfo"), &api_key)
        .send()
        .await
        .expect("Episode PlaybackInfo request failed")
        .error_for_status()
        .expect("Episode PlaybackInfo returned an error")
        .json()
        .await
        .expect("Episode PlaybackInfo returned invalid JSON");
    assert_eq!(playback["MediaSources"].as_array().map(Vec::len), Some(2));

    sqlx::query("DELETE FROM api_keys WHERE key = $1")
        .bind(&api_key)
        .execute(&pool)
        .await
        .expect("Cannot remove integration-test API key");
    sqlx::query("DELETE FROM libraries WHERE id = $1")
        .bind(library_id)
        .execute(&pool)
        .await
        .expect("Cannot remove test library");
}

#[tokio::test]
#[ignore = "requires PostgreSQL (run with --include-ignored)"]
async fn conflicting_source_group_identity_splits_the_current_version() {
    let database_url = std::env::var("TEST_DATABASE_URL")
        .or_else(|_| std::env::var("DATABASE_URL"))
        .unwrap_or_else(|_| "postgres://linlang:password@localhost:5432/linlang_test".into());
    let pool = emby_db::pool::create_pool(&database_url, 4)
        .await
        .expect("Cannot connect to test database");
    emby_db::pool::run_migrations(&pool)
        .await
        .expect("Test database migration failed");

    let library_id = Uuid::new_v4();
    sqlx::query("INSERT INTO libraries (id, name, type) VALUES ($1, $2, 'movies')")
        .bind(library_id)
        .bind(format!("Split conflicting source group {library_id}"))
        .execute(&pool)
        .await
        .expect("Cannot create test library");

    let source_group = "/media/Conflict Package (2020)";
    let first_id = items::insert(
        &pool,
        &movie_version(
            library_id,
            "Conflict package part one",
            "/media/Conflict Package (2020)/part-one.mkv",
            source_group,
        ),
    )
    .await
    .expect("Cannot create first version");
    let second_id = items::insert(
        &pool,
        &movie_version(
            library_id,
            "Conflict package part two",
            "/media/Conflict Package (2020)/part-two.mkv",
            source_group,
        ),
    )
    .await
    .expect("Cannot create second version");

    items::update_metadata(&pool, first_id, &tmdb_update("Movie One", "100001"))
        .await
        .expect("Cannot identify first version");
    items::update_metadata(&pool, second_id, &tmdb_update("Movie Two", "200002"))
        .await
        .expect("Cannot split and identify second version");

    let first = items::get_by_id(&pool, first_id)
        .await
        .expect("Cannot load first version")
        .expect("First version disappeared");
    let second = items::get_by_id(&pool, second_id)
        .await
        .expect("Cannot load second version")
        .expect("Second version disappeared");
    assert_ne!(first.entity_id, second.entity_id);
    assert_ne!(first.presentation_id, second.presentation_id);
    assert_eq!(first.name, "Movie One");
    assert_eq!(second.name, "Movie Two");

    let first_tmdb: String = sqlx::query_scalar(
        "SELECT external_id FROM media_entity_provider_ids WHERE entity_id = $1 AND provider = 'tmdb'",
    )
    .bind(first.entity_id)
    .fetch_one(&pool)
    .await
    .expect("Cannot load first provider identity");
    let second_tmdb: String = sqlx::query_scalar(
        "SELECT external_id FROM media_entity_provider_ids WHERE entity_id = $1 AND provider = 'tmdb'",
    )
    .bind(second.entity_id)
    .fetch_one(&pool)
    .await
    .expect("Cannot load second provider identity");
    assert_eq!(first_tmdb, "100001");
    assert_eq!(second_tmdb, "200002");

    let second_source_group: Option<String> =
        sqlx::query_scalar("SELECT source_group FROM media_versions WHERE id = $1")
            .bind(second_id)
            .fetch_one(&pool)
            .await
            .expect("Cannot load detached source group");
    assert_eq!(second_source_group, None);

    sqlx::query("DELETE FROM libraries WHERE id = $1")
        .bind(library_id)
        .execute(&pool)
        .await
        .expect("Cannot remove test library");
}

#[tokio::test]
#[ignore = "requires PostgreSQL (run with --include-ignored)"]
async fn single_version_conflicting_identity_replaces_only_its_presentation() {
    let database_url = std::env::var("TEST_DATABASE_URL")
        .or_else(|_| std::env::var("DATABASE_URL"))
        .unwrap_or_else(|_| "postgres://linlang:password@localhost:5432/linlang_test".into());
    let pool = emby_db::pool::create_pool(&database_url, 4)
        .await
        .expect("Cannot connect to test database");
    emby_db::pool::run_migrations(&pool)
        .await
        .expect("Test database migration failed");

    let library_id = Uuid::new_v4();
    sqlx::query("INSERT INTO libraries (id, name, type) VALUES ($1, $2, 'movies')")
        .bind(library_id)
        .bind(format!("Single-version conflict {library_id}"))
        .execute(&pool)
        .await
        .expect("Cannot create test library");

    let item_id = items::insert(
        &pool,
        &movie_version(
            library_id,
            "Single version",
            "/media/Single Version (2023)/movie.mkv",
            "/media/Single Version (2023)",
        ),
    )
    .await
    .expect("Cannot create single version");
    items::update_metadata(&pool, item_id, &tmdb_update("Original Movie", "700007"))
        .await
        .expect("Cannot identify single version");

    items::update_metadata(&pool, item_id, &tmdb_update("Corrected Movie", "800008"))
        .await
        .expect("A corrected identity must replace only this presentation");

    let item = items::get_by_id(&pool, item_id)
        .await
        .expect("Cannot load single version")
        .expect("Single version disappeared");
    assert_eq!(item.name, "Corrected Movie");
    let tmdb: String = sqlx::query_scalar(
        "SELECT external_id FROM media_entity_provider_ids WHERE entity_id = $1 AND provider = 'tmdb'",
    )
    .bind(item.entity_id)
    .fetch_one(&pool)
    .await
    .expect("Cannot load retained provider identity");
    assert_eq!(tmdb, "800008");

    let entity_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM media_entities WHERE library_id = $1")
            .bind(library_id)
            .fetch_one(&pool)
            .await
            .expect("Cannot count media entities");
    assert_eq!(entity_count, 1);

    sqlx::query("DELETE FROM libraries WHERE id = $1")
        .bind(library_id)
        .execute(&pool)
        .await
        .expect("Cannot remove test library");
}

#[tokio::test]
#[ignore = "requires PostgreSQL (run with --include-ignored)"]
async fn lower_priority_shared_imdb_does_not_merge_distinct_tmdb_items() {
    let database_url = std::env::var("TEST_DATABASE_URL")
        .or_else(|_| std::env::var("DATABASE_URL"))
        .unwrap_or_else(|_| "postgres://linlang:password@localhost:5432/linlang_test".into());
    let pool = emby_db::pool::create_pool(&database_url, 4)
        .await
        .expect("Cannot connect to test database");
    emby_db::pool::run_migrations(&pool)
        .await
        .expect("Test database migration failed");

    let library_id = Uuid::new_v4();
    sqlx::query("INSERT INTO libraries (id, name, type) VALUES ($1, $2, 'movies')")
        .bind(library_id)
        .bind(format!("Mixed provider conflict {library_id}"))
        .execute(&pool)
        .await
        .expect("Cannot create test library");

    let source_group = "/media/Mixed Provider Package (2022)";
    let first_id = items::insert(
        &pool,
        &movie_version(
            library_id,
            "Mixed package first",
            "/media/Mixed Provider Package (2022)/first.mkv",
            source_group,
        ),
    )
    .await
    .expect("Cannot create first version");
    let second_id = items::insert(
        &pool,
        &movie_version(
            library_id,
            "Mixed package second",
            "/media/Mixed Provider Package (2022)/second.mkv",
            source_group,
        ),
    )
    .await
    .expect("Cannot create second version");

    let first_update = MediaItemUpdate {
        name: Some("Original Movie".into()),
        provider_ids: Some(json!({ "Tmdb": "500005", "Imdb": "tt-shared" })),
        ..Default::default()
    };
    items::update_metadata(&pool, first_id, &first_update)
        .await
        .expect("Cannot identify first version");
    let conflicting_update = MediaItemUpdate {
        name: Some("Conflicting Movie".into()),
        provider_ids: Some(json!({ "Tmdb": "600006", "Imdb": "tt-shared" })),
        ..Default::default()
    };
    items::update_metadata(&pool, second_id, &conflicting_update)
        .await
        .expect("A shared lower-priority IMDb ID must not block the distinct TMDB item");

    let first = items::get_by_id(&pool, first_id)
        .await
        .expect("Cannot load first version")
        .expect("First version disappeared");
    let second = items::get_by_id(&pool, second_id)
        .await
        .expect("Cannot load second version")
        .expect("Second version disappeared");
    assert_ne!(first.entity_id, second.entity_id);
    assert_eq!(first.name, "Original Movie");
    assert_eq!(second.name, "Conflicting Movie");

    let second_provider_ids: serde_json::Value =
        sqlx::query_scalar("SELECT provider_ids FROM media_entities WHERE id = $1")
            .bind(second.entity_id)
            .fetch_one(&pool)
            .await
            .expect("Cannot load second item provider IDs");
    assert_eq!(second_provider_ids["Tmdb"], "600006");
    assert!(second_provider_ids.get("Imdb").is_none());

    let second_tmdb: String = sqlx::query_scalar(
        "SELECT external_id FROM media_entity_provider_ids WHERE entity_id = $1 AND provider = 'tmdb'",
    )
    .bind(second.entity_id)
    .fetch_one(&pool)
    .await
    .expect("Cannot load second normalized TMDB ID");
    assert_eq!(second_tmdb, "600006");
    let normalized_imdb_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM media_entity_provider_ids WHERE library_id = $1 AND media_type = 'Movie' AND provider = 'imdb' AND external_id = 'tt-shared'",
    )
    .bind(library_id)
    .fetch_one(&pool)
    .await
    .expect("Cannot count shared IMDb identity");
    assert_eq!(normalized_imdb_count, 1);

    let second_source_group: Option<String> =
        sqlx::query_scalar("SELECT source_group FROM media_versions WHERE id = $1")
            .bind(second_id)
            .fetch_one(&pool)
            .await
            .expect("Cannot load retained source group");
    assert_eq!(second_source_group, None);

    sqlx::query("DELETE FROM libraries WHERE id = $1")
        .bind(library_id)
        .execute(&pool)
        .await
        .expect("Cannot remove test library");
}

#[tokio::test]
#[ignore = "requires PostgreSQL (run with --include-ignored)"]
async fn lower_priority_imdb_conflict_does_not_detach_matching_tmdb_version() {
    let database_url = std::env::var("TEST_DATABASE_URL")
        .or_else(|_| std::env::var("DATABASE_URL"))
        .unwrap_or_else(|_| "postgres://linlang:password@localhost:5432/linlang_test".into());
    let pool = emby_db::pool::create_pool(&database_url, 4)
        .await
        .expect("Cannot connect to test database");
    emby_db::pool::run_migrations(&pool)
        .await
        .expect("Test database migration failed");

    let library_id = Uuid::new_v4();
    sqlx::query("INSERT INTO libraries (id, name, type) VALUES ($1, $2, 'movies')")
        .bind(library_id)
        .bind(format!("Lower-priority conflict {library_id}"))
        .execute(&pool)
        .await
        .expect("Cannot create test library");

    let item_id = items::insert(
        &pool,
        &movie_version(
            library_id,
            "Stable movie",
            "/media/Stable Movie (2024)/movie.mkv",
            "/media/Stable Movie (2024)",
        ),
    )
    .await
    .expect("Cannot create test item");
    let first_update = MediaItemUpdate {
        provider_ids: Some(json!({ "Tmdb": "700007", "Imdb": "tt-old" })),
        ..Default::default()
    };
    items::update_metadata(&pool, item_id, &first_update)
        .await
        .expect("Cannot identify test item");

    let original = items::get_by_id(&pool, item_id)
        .await
        .expect("Cannot load test item")
        .expect("Test item disappeared");
    let second_update = MediaItemUpdate {
        provider_ids: Some(json!({ "Tmdb": "700007", "Imdb": "tt-new" })),
        ..Default::default()
    };
    items::update_metadata(&pool, item_id, &second_update)
        .await
        .expect("A lower-priority conflict must not detach a matching TMDB item");
    let updated = items::get_by_id(&pool, item_id)
        .await
        .expect("Cannot reload test item")
        .expect("Test item disappeared after update");
    assert_eq!(updated.entity_id, original.entity_id);
    assert_eq!(updated.presentation_id, original.presentation_id);
    assert_eq!(updated.provider_ids["Tmdb"], "700007");
    assert_eq!(updated.provider_ids["Imdb"], "tt-old");

    sqlx::query("DELETE FROM libraries WHERE id = $1")
        .bind(library_id)
        .execute(&pool)
        .await
        .expect("Cannot remove test library");
}

#[tokio::test]
#[ignore = "requires PostgreSQL (run with --include-ignored)"]
async fn different_source_group_identities_serialize_without_deadlock() {
    let database_url = std::env::var("TEST_DATABASE_URL")
        .or_else(|_| std::env::var("DATABASE_URL"))
        .unwrap_or_else(|_| "postgres://linlang:password@localhost:5432/linlang_test".into());
    let pool = emby_db::pool::create_pool(&database_url, 4)
        .await
        .expect("Cannot connect to test database");
    emby_db::pool::run_migrations(&pool)
        .await
        .expect("Test database migration failed");

    let library_id = Uuid::new_v4();
    sqlx::query("INSERT INTO libraries (id, name, type) VALUES ($1, $2, 'movies')")
        .bind(library_id)
        .bind(format!("Concurrent source group {library_id}"))
        .execute(&pool)
        .await
        .expect("Cannot create test library");

    let target_id = items::insert(
        &pool,
        &movie_version(
            library_id,
            "Canonical target",
            "/archive/Canonical Target (2021)/target.mkv",
            "/archive/Canonical Target (2021)",
        ),
    )
    .await
    .expect("Cannot create canonical target");
    items::update_metadata(&pool, target_id, &tmdb_update("Canonical Movie", "300003"))
        .await
        .expect("Cannot identify canonical target");

    let source_group = "/media/Concurrent Package (2021)";
    let first_id = items::insert(
        &pool,
        &movie_version(
            library_id,
            "Concurrent package first",
            "/media/Concurrent Package (2021)/first.mkv",
            source_group,
        ),
    )
    .await
    .expect("Cannot create first concurrent version");
    let second_id = items::insert(
        &pool,
        &movie_version(
            library_id,
            "Concurrent package second",
            "/media/Concurrent Package (2021)/second.mkv",
            source_group,
        ),
    )
    .await
    .expect("Cannot create second concurrent version");

    let barrier = Arc::new(tokio::sync::Barrier::new(3));
    let first_pool = pool.clone();
    let first_barrier = Arc::clone(&barrier);
    let first_task = tokio::spawn(async move {
        first_barrier.wait().await;
        items::update_metadata(
            &first_pool,
            first_id,
            &tmdb_update("Canonical Movie", "300003"),
        )
        .await
    });
    let second_pool = pool.clone();
    let second_barrier = Arc::clone(&barrier);
    let second_task = tokio::spawn(async move {
        second_barrier.wait().await;
        items::update_metadata(
            &second_pool,
            second_id,
            &tmdb_update("Other Movie", "400004"),
        )
        .await
    });
    barrier.wait().await;

    let (first_result, second_result) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(first_task, second_task)
    })
    .await
    .expect("Concurrent source-group metadata updates timed out");
    first_result
        .expect("First concurrent task panicked")
        .expect("Cannot identify first concurrent version");
    second_result
        .expect("Second concurrent task panicked")
        .expect("Cannot identify second concurrent version");

    let target = items::get_by_id(&pool, target_id)
        .await
        .expect("Cannot load canonical target")
        .expect("Canonical target disappeared");
    let first = items::get_by_id(&pool, first_id)
        .await
        .expect("Cannot load first concurrent version")
        .expect("First concurrent version disappeared");
    let second = items::get_by_id(&pool, second_id)
        .await
        .expect("Cannot load second concurrent version")
        .expect("Second concurrent version disappeared");
    assert_eq!(first.entity_id, target.entity_id);
    assert_ne!(second.entity_id, target.entity_id);
    assert_eq!(first.name, "Canonical Movie");
    assert_eq!(second.name, "Other Movie");

    let entity_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM media_entities WHERE library_id = $1")
            .bind(library_id)
            .fetch_one(&pool)
            .await
            .expect("Cannot count media entities");
    assert_eq!(entity_count, 2);

    sqlx::query("DELETE FROM libraries WHERE id = $1")
        .bind(library_id)
        .execute(&pool)
        .await
        .expect("Cannot remove test library");
}

#[tokio::test]
#[ignore = "requires PostgreSQL (run with --include-ignored)"]
async fn concurrent_insert_metadata_delete_reset_and_count_refresh_do_not_deadlock() {
    let database_url = std::env::var("TEST_DATABASE_URL")
        .or_else(|_| std::env::var("DATABASE_URL"))
        .unwrap_or_else(|_| "postgres://linlang:password@localhost:5432/linlang_test".into());
    let pool = emby_db::pool::create_pool(&database_url, 12)
        .await
        .expect("Cannot connect to test database");
    emby_db::pool::run_migrations(&pool)
        .await
        .expect("Test database migration failed");

    let library_id = Uuid::new_v4();
    sqlx::query("INSERT INTO libraries (id, name, type) VALUES ($1, $2, 'movies')")
        .bind(library_id)
        .bind(format!("Deadlock stress {library_id}"))
        .execute(&pool)
        .await
        .expect("Cannot create test library");

    for round in 0..8usize {
        let group_a = format!("movie:stress-a-{round}");
        let group_b = format!("movie:stress-b-{round}");
        let tmdb_id = format!("9900{round}");

        let a1 = items::insert(
            &pool,
            &movie_version(
                library_id,
                "Stress Movie",
                &format!("/media/stress/{round}/a1.mkv"),
                &group_a,
            ),
        )
        .await
        .expect("Cannot insert a1");
        let a2 = items::insert(
            &pool,
            &movie_version(
                library_id,
                "Stress Movie",
                &format!("/media/stress/{round}/a2.mkv"),
                &group_a,
            ),
        )
        .await
        .expect("Cannot insert a2");
        let b1 = items::insert(
            &pool,
            &movie_version(
                library_id,
                "Stress Movie",
                &format!("/media/stress/{round}/b1.mkv"),
                &group_b,
            ),
        )
        .await
        .expect("Cannot insert b1");

        let barrier = Arc::new(tokio::sync::Barrier::new(6));

        // 1. Insert a new version into group_a while group_a is being scraped.
        let p1 = pool.clone();
        let b_1 = Arc::clone(&barrier);
        let insert_group = group_a.clone();
        let t_insert = tokio::spawn(async move {
            b_1.wait().await;
            items::insert(
                &p1,
                &movie_version(
                    library_id,
                    "Stress Movie",
                    &format!("/media/stress/{round}/a3.mkv"),
                    &insert_group,
                ),
            )
            .await
            .map(|_| ())
        });

        // 2. Scrape a1 -> overlapping TMDB ID.
        let p2 = pool.clone();
        let b_2 = Arc::clone(&barrier);
        let tmdb_a = tmdb_id.clone();
        let t_meta_a = tokio::spawn(async move {
            b_2.wait().await;
            items::update_metadata(&p2, a1, &tmdb_update("Stress Movie", &tmdb_a))
                .await
                .map(|_| ())
        });

        // 3. Concurrently scrape b1 -> SAME overlapping TMDB ID (triggers entity merge).
        let p3 = pool.clone();
        let b_3 = Arc::clone(&barrier);
        let tmdb_b = tmdb_id.clone();
        let t_meta_b = tokio::spawn(async move {
            b_3.wait().await;
            items::update_metadata(&p3, b1, &tmdb_update("Stress Movie", &tmdb_b))
                .await
                .map(|_| ())
        });

        // 4. Concurrently delete sibling a2 from group_a.
        let p4 = pool.clone();
        let b_4 = Arc::clone(&barrier);
        let t_delete = tokio::spawn(async move {
            b_4.wait().await;
            items::delete_many(&p4, &[a2]).await.map(|_| ())
        });

        // 5 & 6. Two concurrent refresh_library_item_counts calls on the same library.
        let p5 = pool.clone();
        let b_5 = Arc::clone(&barrier);
        let t_count_1 = tokio::spawn(async move {
            b_5.wait().await;
            items::refresh_library_item_counts(&p5, library_id).await
        });

        let p6 = pool.clone();
        let b_6 = Arc::clone(&barrier);
        let t_count_2 = tokio::spawn(async move {
            b_6.wait().await;
            items::refresh_library_item_counts(&p6, library_id).await
        });

        let (r1, r2, r3, r4, r5, r6) = tokio::time::timeout(Duration::from_secs(15), async {
            tokio::join!(t_insert, t_meta_a, t_meta_b, t_delete, t_count_1, t_count_2)
        })
        .await
        .expect("Concurrent lock stress round timed out");

        for (label, res) in [
            ("insert", r1),
            ("meta_a", r2),
            ("meta_b", r3),
            ("delete_a2", r4),
            ("count_1", r5),
            ("count_2", r6),
        ] {
            res.unwrap_or_else(|e| panic!("round {round} {label} panicked: {e}"))
                .unwrap_or_else(|e| panic!("round {round} {label} failed: {e}"));
        }

        // Also stress concurrent reset_provider_identity_for_version on remaining live versions.
        let b_reset = Arc::new(tokio::sync::Barrier::new(2));
        let pr1 = pool.clone();
        let br1 = Arc::clone(&b_reset);
        let tr1 = tokio::spawn(async move {
            br1.wait().await;
            items::reset_provider_identity_for_version(&pr1, a1).await
        });
        let pr2 = pool.clone();
        let br2 = Arc::clone(&b_reset);
        let tr2 = tokio::spawn(async move {
            br2.wait().await;
            items::reset_provider_identity_for_version(&pr2, b1).await
        });
        let (rr1, rr2) =
            tokio::time::timeout(Duration::from_secs(10), async { tokio::join!(tr1, tr2) })
                .await
                .expect("Concurrent provider resets timed out");
        rr1.expect("reset a1 panicked").expect("reset a1 failed");
        rr2.expect("reset b1 panicked").expect("reset b1 failed");
    }

    sqlx::query("DELETE FROM libraries WHERE id = $1")
        .bind(library_id)
        .execute(&pool)
        .await
        .expect("Cannot remove test library");
}

#[tokio::test]
#[ignore = "requires PostgreSQL (run with --include-ignored)"]
async fn manual_version_merge_validates_inside_transaction_and_reclaims_orphan_entity() {
    let database_url = std::env::var("TEST_DATABASE_URL")
        .or_else(|_| std::env::var("DATABASE_URL"))
        .unwrap_or_else(|_| "postgres://linlang:password@localhost:5432/linlang_test".into());
    let pool = emby_db::pool::create_pool(&database_url, 4)
        .await
        .expect("Cannot connect to test database");
    emby_db::pool::run_migrations(&pool)
        .await
        .expect("Test database migration failed");

    let library_id = Uuid::new_v4();
    sqlx::query("INSERT INTO libraries (id, name, type) VALUES ($1, $2, 'movies')")
        .bind(library_id)
        .bind(format!("Merge test {library_id}"))
        .execute(&pool)
        .await
        .expect("Cannot create test library");

    let first_id = items::insert(
        &pool,
        &movie_version(library_id, "Merge A", "/media/merge/a.mkv", "movie:merge-a"),
    )
    .await
    .expect("Cannot insert first movie");
    let second_id = items::insert(
        &pool,
        &movie_version(library_id, "Merge B", "/media/merge/b.mkv", "movie:merge-b"),
    )
    .await
    .expect("Cannot insert second movie");
    let second_before = items::get_by_id(&pool, second_id).await.unwrap().unwrap();

    let outcome = items::merge_versions_into_primary(&pool, first_id, &[second_id])
        .await
        .expect("Cannot merge movie versions");
    assert!(matches!(outcome, items::MergeVersionsResult::Merged(_)));

    let first_after = items::get_by_id(&pool, first_id).await.unwrap().unwrap();
    let second_after = items::get_by_id(&pool, second_id).await.unwrap().unwrap();
    assert_eq!(first_after.entity_id, second_after.entity_id);
    assert_eq!(first_after.presentation_id, second_after.presentation_id);

    let old_entity_exists: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM media_entities WHERE id = $1)")
            .bind(second_before.entity_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(!old_entity_exists);

    let missing_outcome = items::merge_versions_into_primary(&pool, first_id, &[Uuid::new_v4()])
        .await
        .expect("Missing merge should return structured outcome");
    assert!(matches!(
        missing_outcome,
        items::MergeVersionsResult::MissingItem(_)
    ));

    sqlx::query("DELETE FROM libraries WHERE id = $1")
        .bind(library_id)
        .execute(&pool)
        .await
        .expect("Cannot remove test library");
}
