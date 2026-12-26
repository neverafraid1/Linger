//! Integration tests for content-identity `user_data_key` decoupling
//! (playstate, collections, playlists surviving offline renames & upgrades),
//! multi-version metadata scrape deduplication & single-flight, and TV Series
//! rename identity resolution.

use crate::common::{empty_media_insert, test_pool, test_pool_with_size};
use async_trait::async_trait;
use chrono::Utc;
use emby_core::error::AppResult;
use emby_metadata::provider::{
    MediaType, MetadataProvider, MetadataResult, MetadataSearchQuery, MetadataSearchResult,
    RemoteImageResult,
};
use emby_metadata::scraper::{ScrapeOptions, ScrapeOutcome, ScrapeSource, scrape_item_full};
use serde_json::json;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use uuid::Uuid;

fn random_numeric_id(prefix: u32) -> String {
    let n = (Uuid::new_v4().as_u128() % 900_000 + 100_000) as u32;
    format!("{prefix}{n}")
}

/// Offline directory rename (`绝命毒师/...` -> `绝命毒师 (2008)/...`):
/// deleting all old files/containers and re-ingesting under the new folder must
/// automatically restore Series/Season/Episode watch progress, played state,
/// favorites, play counts, NextUp, Collections, and Playlists as soon as the
/// parent Series resolves its TMDB ID.
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn offline_tv_directory_rename_preserves_series_season_episode_state_and_curation() {
    let pool = test_pool().await;
    let suffix = Uuid::new_v4().simple().to_string();
    let tmdb_series_id = random_numeric_id(91);

    let user_id = emby_db::repo::users::insert(
        &pool,
        &format!("tv-rename-user-{suffix}"),
        "",
        &json!({ "IsAdministrator": false, "EnableAllFolders": true }),
        &json!({}),
    )
    .await
    .unwrap();
    let lib_id = emby_db::repo::libraries::insert(
        &pool,
        &format!("TV Rename Lib {suffix}"),
        "tvshows",
        &json!(["/tmp/tv-rename"]),
        &json!({}),
    )
    .await
    .unwrap();

    // 1. Initial ingestion under `/tmp/tv-rename/绝命毒师/Season 1/...`
    let mut series1 = empty_media_insert("绝命毒师".into(), "Series", lib_id);
    series1.is_folder = true;
    series1.is_synthetic = true;
    series1.path = Some(format!("/tmp/tv-rename/{suffix}/绝命毒师"));
    let series1_id = emby_db::repo::items::insert(&pool, &series1).await.unwrap();

    let mut season1 = empty_media_insert("Season 1".into(), "Season", lib_id);
    season1.is_folder = true;
    season1.is_synthetic = true;
    season1.parent_id = Some(series1_id);
    season1.series_id = Some(series1_id);
    season1.index_number = Some(1);
    let season1_id = emby_db::repo::items::insert(&pool, &season1).await.unwrap();

    let mut ep_ids = Vec::new();
    for ep_num in 1..=3 {
        let mut ep = empty_media_insert(format!("Episode {ep_num}"), "Episode", lib_id);
        ep.parent_id = Some(season1_id);
        ep.series_id = Some(series1_id);
        ep.season_id = Some(season1_id);
        ep.parent_index_number = Some(1);
        ep.index_number = Some(ep_num);
        ep.path = Some(format!(
            "/tmp/tv-rename/{suffix}/绝命毒师/Season 1/S01E0{ep_num}.mkv"
        ));
        ep.run_time_ticks = Some(30_000_000_000);
        ep_ids.push(emby_db::repo::items::insert(&pool, &ep).await.unwrap());
    }

    // Scrape Series TMDB ID -> cascades `user_data_key` to Season 1 & Episodes 1..3
    emby_db::repo::items::update_metadata(
        &pool,
        series1_id,
        &emby_db::repo::items::MediaItemUpdate {
            provider_ids: Some(json!({ "Tmdb": tmdb_series_id })),
            production_year: Some(2008),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    // Record user state across Series, Season, and Episodes + Collection & Playlist
    emby_db::repo::playstate::set_favorite(&pool, user_id, series1_id, true)
        .await
        .unwrap();
    emby_db::repo::playstate::set_favorite(&pool, user_id, season1_id, true)
        .await
        .unwrap();
    emby_db::repo::playstate::mark_played(&pool, user_id, ep_ids[0], Utc::now())
        .await
        .unwrap();
    emby_db::repo::playstate::set_favorite(&pool, user_id, ep_ids[0], true)
        .await
        .unwrap();
    emby_db::repo::playstate::record_playback_progress(
        &pool,
        user_id,
        ep_ids[1],
        15_000_000_000,
        Some(30_000_000_000),
        None,
        Utc::now(),
    )
    .await
    .unwrap();

    let col_id = emby_db::repo::collections::insert_with_items(
        &pool,
        &format!("Fav Shows {suffix}"),
        None,
        &[series1_id],
        false,
    )
    .await
    .unwrap();
    let (pl_id, _) = emby_db::repo::playlists::insert_with_items(
        &pool,
        &format!("Rewatch List {suffix}"),
        user_id,
        Some("Video"),
        &[ep_ids[0], ep_ids[1]],
    )
    .await
    .unwrap();

    // 2. Simulate offline rename: old files & synthetic containers are completely deleted!
    emby_db::repo::items::delete_many(&pool, &ep_ids)
        .await
        .unwrap();
    emby_db::repo::items::delete_orphaned_synthetic_tv_containers(&pool, lib_id, "Season", None)
        .await
        .unwrap();
    emby_db::repo::items::delete_orphaned_synthetic_tv_containers(&pool, lib_id, "Series", None)
        .await
        .unwrap();

    // While offline, resume/collection/playlist queries cleanly omit absent items (no errors).
    assert_eq!(
        emby_db::repo::playstate::count_resume_items(
            &pool,
            user_id,
            &[lib_id],
            None,
            None,
            None,
            None,
            false
        )
        .await
        .unwrap(),
        0
    );
    assert!(
        emby_db::repo::collections::get_item_ids(&pool, col_id)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        emby_db::repo::playlists::get_visible_item_count(
            &pool,
            pl_id,
            &[lib_id],
            None,
            None,
            false
        )
        .await
        .unwrap(),
        0
    );

    // 3. Re-ingest under renamed folder `/tmp/tv-rename/绝命毒师 (2008)/Season 1/...`
    let mut series2 = empty_media_insert("绝命毒师".into(), "Series", lib_id);
    series2.is_folder = true;
    series2.is_synthetic = true;
    series2.production_year = Some(2008);
    series2.path = Some(format!("/tmp/tv-rename/{suffix}/绝命毒师 (2008)"));
    let series2_id = emby_db::repo::items::insert(&pool, &series2).await.unwrap();

    let mut season2 = empty_media_insert("Season 1".into(), "Season", lib_id);
    season2.is_folder = true;
    season2.is_synthetic = true;
    season2.parent_id = Some(series2_id);
    season2.series_id = Some(series2_id);
    season2.index_number = Some(1);
    let season2_id = emby_db::repo::items::insert(&pool, &season2).await.unwrap();

    let mut ep2_ids = Vec::new();
    for ep_num in 1..=3 {
        let mut ep = empty_media_insert(format!("Episode {ep_num}"), "Episode", lib_id);
        ep.parent_id = Some(season2_id);
        ep.series_id = Some(series2_id);
        ep.season_id = Some(season2_id);
        ep.parent_index_number = Some(1);
        ep.index_number = Some(ep_num);
        ep.path = Some(format!(
            "/tmp/tv-rename/{suffix}/绝命毒师 (2008)/Season 1/S01E0{ep_num}.mkv"
        ));
        ep.run_time_ticks = Some(30_000_000_000);
        ep2_ids.push(emby_db::repo::items::insert(&pool, &ep).await.unwrap());
    }

    // Scraping ONLY the Series (before individual episodes are scraped) must
    // immediately restore Series, Season, AND Episode user state!
    emby_db::repo::items::update_metadata(
        &pool,
        series2_id,
        &emby_db::repo::items::MediaItemUpdate {
            provider_ids: Some(json!({ "Tmdb": tmdb_series_id })),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let restored_series = emby_db::repo::playstate::get(&pool, user_id, series2_id)
        .await
        .unwrap()
        .expect("Series favorite must survive offline directory rename");
    assert!(restored_series.is_favorite);

    let restored_season = emby_db::repo::playstate::get(&pool, user_id, season2_id)
        .await
        .unwrap()
        .expect("Season favorite must survive offline directory rename");
    assert!(restored_season.is_favorite);

    let restored_ep1 = emby_db::repo::playstate::get(&pool, user_id, ep2_ids[0])
        .await
        .unwrap()
        .expect("S01E01 watched & favorite state must survive offline rename");
    assert!(restored_ep1.played);
    assert!(restored_ep1.is_favorite);
    assert_eq!(restored_ep1.play_count, 1);

    let restored_ep2 = emby_db::repo::playstate::get(&pool, user_id, ep2_ids[1])
        .await
        .unwrap()
        .expect("S01E02 resume position must survive offline rename");
    assert!(!restored_ep2.played);
    assert_eq!(restored_ep2.playback_position_ticks, 15_000_000_000);

    // Continue Watching & NextUp immediately reflect restored state!
    let resume_rows = emby_db::repo::playstate::get_resume_item_page(
        &pool,
        user_id,
        &[lib_id],
        None,
        None,
        None,
        None,
        false,
        0,
        10,
    )
    .await
    .unwrap();
    assert_eq!(resume_rows.len(), 1);
    assert_eq!(resume_rows[0].id, ep2_ids[1]);

    let (next_up, _) = emby_db::repo::items::get_next_up_for_series(
        &pool,
        user_id,
        series2_id,
        &[lib_id],
        None,
        false,
        None,
        0,
        10,
        true,
    )
    .await
    .unwrap();
    assert_eq!(next_up.first().map(|r| r.id), Some(ep2_ids[1]));

    let (without_total, total) = emby_db::repo::items::get_next_up_for_series(
        &pool,
        user_id,
        series2_id,
        &[lib_id],
        None,
        false,
        None,
        0,
        10,
        false,
    )
    .await
    .unwrap();
    assert_eq!(total, 0);
    assert_eq!(without_total.first().map(|row| row.id), Some(ep2_ids[1]));

    let context = emby_db::repo::playback_reporting::get_playback_context(
        &pool,
        ep2_ids[1],
        Uuid::nil(),
        "  ",
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(context.series_id, Some(series2_id));
    assert!(!context.user_exists);
    assert!(context.user_name.is_none() && context.session_client_name.is_none());

    // Collections & Playlists automatically reconnect to the renamed versions!
    assert_eq!(
        emby_db::repo::collections::get_item_ids(&pool, col_id)
            .await
            .unwrap(),
        vec![series2_id]
    );
    let restored_pl = emby_db::repo::playlists::get_visible_items_page(
        &pool,
        pl_id,
        &[lib_id],
        None,
        None,
        false,
        0,
        10,
    )
    .await
    .unwrap();
    assert_eq!(
        restored_pl.iter().map(|r| r.item_id).collect::<Vec<_>>(),
        vec![ep2_ids[0], ep2_ids[1]]
    );

    // Cleanup
    let _ = emby_db::repo::playlists::delete(&pool, pl_id).await;
    let _ = emby_db::repo::collections::delete(&pool, col_id).await;
    let _ = emby_db::repo::libraries::delete(&pool, lib_id).await;
    let _ = emby_db::repo::users::delete(&pool, user_id).await;
}

/// Deleting a 1080p movie and adding a 4K movie (even in another library) must
/// preserve watch progress, favorite, Collection membership, and Playlist entries.
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn movie_quality_upgrade_and_cross_library_preserve_user_state_collections_and_playlists() {
    let pool = test_pool().await;
    let suffix = Uuid::new_v4().simple().to_string();
    let tmdb_id = random_numeric_id(82);

    let user_id = emby_db::repo::users::insert(
        &pool,
        &format!("upgrade-user-{suffix}"),
        "",
        &json!({ "IsAdministrator": false, "EnableAllFolders": true }),
        &json!({}),
    )
    .await
    .unwrap();
    let lib_1080 = emby_db::repo::libraries::insert(
        &pool,
        &format!("Movies 1080p {suffix}"),
        "movies",
        &json!(["/tmp/movies-1080"]),
        &json!({}),
    )
    .await
    .unwrap();
    let lib_4k = emby_db::repo::libraries::insert(
        &pool,
        &format!("Movies 4K {suffix}"),
        "movies",
        &json!(["/tmp/movies-4k"]),
        &json!({}),
    )
    .await
    .unwrap();

    let mut m_1080 = empty_media_insert("Inception".into(), "Movie", lib_1080);
    m_1080.path = Some(format!("/tmp/movies-1080/{suffix}/Inception.1080p.mkv"));
    m_1080.run_time_ticks = Some(80_000_000_000);
    m_1080.provider_ids = json!({ "Tmdb": tmdb_id });
    let id_1080 = emby_db::repo::items::insert(&pool, &m_1080).await.unwrap();

    emby_db::repo::playstate::update_from_user_data(
        &pool,
        user_id,
        id_1080,
        40_000_000_000,
        false,
        Some(2),
    )
    .await
    .unwrap();
    emby_db::repo::playstate::set_favorite(&pool, user_id, id_1080, true)
        .await
        .unwrap();

    let col_id = emby_db::repo::collections::insert_with_items(
        &pool,
        &format!("Sci-Fi Classics {suffix}"),
        None,
        &[id_1080],
        false,
    )
    .await
    .unwrap();
    let (pl_id, _) = emby_db::repo::playlists::insert_with_items(
        &pool,
        &format!("Weekend Watch {suffix}"),
        user_id,
        Some("Video"),
        &[id_1080],
    )
    .await
    .unwrap();

    // Remove the 1080p file completely (deletes entity too)
    let cleanup = emby_db::repo::items::delete(&pool, id_1080).await.unwrap();
    assert_eq!(cleanup.entity_ids.len(), 1);

    // Add 4K version in a DIFFERENT library
    let mut m_4k = empty_media_insert("Inception".into(), "Movie", lib_4k);
    m_4k.path = Some(format!("/tmp/movies-4k/{suffix}/Inception.2160p.mkv"));
    m_4k.run_time_ticks = Some(80_000_000_000);
    m_4k.provider_ids = json!({ "Tmdb": tmdb_id });
    let id_4k = emby_db::repo::items::insert(&pool, &m_4k).await.unwrap();

    let ud_4k = emby_db::repo::playstate::get(&pool, user_id, id_4k)
        .await
        .unwrap()
        .expect("4K upgrade must inherit 1080p watch state via TMDB UserDataKey");
    assert_eq!(ud_4k.playback_position_ticks, 40_000_000_000);
    assert_eq!(ud_4k.play_count, 2);
    assert!(ud_4k.is_favorite);

    assert_eq!(
        emby_db::repo::collections::get_item_ids(&pool, col_id)
            .await
            .unwrap(),
        vec![id_4k]
    );
    let query = emby_db::repo::items::ItemQuery {
        collection_id: Some(col_id),
        library_ids: Some(vec![lib_1080, lib_4k]),
        ..Default::default()
    };
    let col_query = emby_db::repo::items::query_items(&pool, &query)
        .await
        .unwrap();
    let ordered_ids = emby_db::repo::items::query_ordered_version_ids(&pool, &query)
        .await
        .unwrap();
    assert_eq!(ordered_ids, vec![id_4k]);
    assert_eq!(col_query.total_count, 1);
    assert_eq!(col_query.items[0].id, id_4k);

    let pl_rows = emby_db::repo::playlists::get_visible_items_page(
        &pool,
        pl_id,
        &[lib_1080, lib_4k],
        None,
        None,
        false,
        0,
        10,
    )
    .await
    .unwrap();
    assert_eq!(pl_rows.len(), 1);
    assert_eq!(pl_rows[0].item_id, id_4k);

    // Cleanup
    let _ = emby_db::repo::playlists::delete(&pool, pl_id).await;
    let _ = emby_db::repo::collections::delete(&pool, col_id).await;
    let _ = emby_db::repo::libraries::delete(&pool, lib_1080).await;
    let _ = emby_db::repo::libraries::delete(&pool, lib_4k).await;
    let _ = emby_db::repo::users::delete(&pool, user_id).await;
}

/// Verifies all key transition invariants:
/// 1. Watch before scrape -> promotes provisional `entity:{id}` to `movie:tmdb:{id}`
///    (including Collection & Playlist membership).
/// 2. IMDb-only history -> recovered automatically when re-ingested with TMDB+IMDb.
/// 3. Manual re-identification (Movie A -> Movie B) does NOT leak A's watch state onto B.
/// 4. Metadata reset reverts to fallback without destroying provider watch history.
/// 5. Batch `mark_played_many` / `mark_unplayed_many` deduplicate sibling versions cleanly.
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn user_data_key_lifecycle_promotion_alias_recovery_reidentify_isolation_and_reset() {
    let pool = test_pool().await;
    let suffix = Uuid::new_v4().simple().to_string();
    let tmdb_watch_first = random_numeric_id(73);
    let imdb_alias_only = format!("tt{}", random_numeric_id(73));
    let tmdb_alias_enriched = random_numeric_id(74);
    let tmdb_movie_a = random_numeric_id(75);
    let tmdb_movie_b = random_numeric_id(76);

    let user_id = emby_db::repo::users::insert(
        &pool,
        &format!("lifecycle-user-{suffix}"),
        "",
        &json!({ "IsAdministrator": false, "EnableAllFolders": true }),
        &json!({}),
    )
    .await
    .unwrap();
    let lib_id = emby_db::repo::libraries::insert(
        &pool,
        &format!("Lifecycle Lib {suffix}"),
        "movies",
        &json!(["/tmp/lifecycle"]),
        &json!({}),
    )
    .await
    .unwrap();

    // 1. Watch BEFORE scrape -> promote provisional fallback key
    let mut m1 = empty_media_insert("Unscraped Film".into(), "Movie", lib_id);
    m1.path = Some(format!("/tmp/lifecycle/{suffix}/unscraped.mkv"));
    let m1_id = emby_db::repo::items::insert(&pool, &m1).await.unwrap();
    emby_db::repo::playstate::update_from_user_data(
        &pool,
        user_id,
        m1_id,
        12_345_678,
        false,
        Some(1),
    )
    .await
    .unwrap();
    emby_db::repo::playstate::set_favorite(&pool, user_id, m1_id, true)
        .await
        .unwrap();
    let col_id = emby_db::repo::collections::insert_with_items(
        &pool,
        &format!("Pre-Scrape BoxSet {suffix}"),
        None,
        &[m1_id],
        false,
    )
    .await
    .unwrap();
    let (pl_id, _) = emby_db::repo::playlists::insert_with_items(
        &pool,
        &format!("Pre-Scrape Playlist {suffix}"),
        user_id,
        Some("Video"),
        &[m1_id],
    )
    .await
    .unwrap();

    emby_db::repo::items::update_metadata(
        &pool,
        m1_id,
        &emby_db::repo::items::MediaItemUpdate {
            provider_ids: Some(json!({ "Tmdb": tmdb_watch_first })),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let promoted = emby_db::repo::playstate::get(&pool, user_id, m1_id)
        .await
        .unwrap()
        .expect("Provisional watch state must promote to TMDB key");
    assert_eq!(promoted.data_key, format!("movie:tmdb:{tmdb_watch_first}"));
    assert_eq!(promoted.playback_position_ticks, 12_345_678);
    assert!(promoted.is_favorite);
    assert_eq!(
        emby_db::repo::collections::get_item_ids(&pool, col_id)
            .await
            .unwrap(),
        vec![m1_id]
    );
    assert_eq!(
        emby_db::repo::playlists::get_items(&pool, pl_id)
            .await
            .unwrap()[0]
            .data_key,
        format!("movie:tmdb:{tmdb_watch_first}")
    );

    // 4. Metadata reset must NOT destroy the TMDB watch record
    emby_db::repo::items::reset_metadata_fields_for_versions(&pool, &[m1_id])
        .await
        .unwrap();
    assert!(
        emby_db::repo::playstate::get(&pool, user_id, m1_id)
            .await
            .unwrap()
            .is_none(),
        "Reset item falls back to entity key until re-scraped"
    );
    emby_db::repo::items::update_metadata(
        &pool,
        m1_id,
        &emby_db::repo::items::MediaItemUpdate {
            provider_ids: Some(json!({ "Tmdb": tmdb_watch_first })),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let after_rescrape = emby_db::repo::playstate::get(&pool, user_id, m1_id)
        .await
        .unwrap()
        .expect("Re-scraping after metadata reset must reconnect watch history");
    assert_eq!(after_rescrape.playback_position_ticks, 12_345_678);
    assert!(after_rescrape.is_favorite);

    // 2. IMDb-only history recovered when new copy gains TMDB + IMDb
    let mut m_imdb = empty_media_insert("IMDb Film".into(), "Movie", lib_id);
    m_imdb.path = Some(format!("/tmp/lifecycle/{suffix}/imdb-only.mkv"));
    m_imdb.provider_ids = json!({ "Imdb": imdb_alias_only });
    let m_imdb_id = emby_db::repo::items::insert(&pool, &m_imdb).await.unwrap();
    emby_db::repo::playstate::mark_played(&pool, user_id, m_imdb_id, Utc::now())
        .await
        .unwrap();
    emby_db::repo::items::delete(&pool, m_imdb_id)
        .await
        .unwrap();

    let mut m_tmdb = empty_media_insert("IMDb Film 4K".into(), "Movie", lib_id);
    m_tmdb.path = Some(format!("/tmp/lifecycle/{suffix}/imdb-and-tmdb.mkv"));
    let m_tmdb_id = emby_db::repo::items::insert(&pool, &m_tmdb).await.unwrap();
    emby_db::repo::items::update_metadata(
        &pool,
        m_tmdb_id,
        &emby_db::repo::items::MediaItemUpdate {
            provider_ids: Some(json!({ "Tmdb": tmdb_alias_enriched, "Imdb": imdb_alias_only })),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let recovered = emby_db::repo::playstate::get(&pool, user_id, m_tmdb_id)
        .await
        .unwrap()
        .expect("IMDb-only watch record must recover into TMDB key");
    assert!(recovered.played);
    assert_eq!(
        recovered.data_key,
        format!("movie:tmdb:{tmdb_alias_enriched}")
    );

    // 3. Re-identify Movie A -> Movie B MUST NOT pollute Movie B with Movie A's history!
    let mut m_reid = empty_media_insert("Wrong Match".into(), "Movie", lib_id);
    m_reid.path = Some(format!("/tmp/lifecycle/{suffix}/reid.mkv"));
    m_reid.provider_ids = json!({ "Tmdb": tmdb_movie_a });
    let m_reid_id = emby_db::repo::items::insert(&pool, &m_reid).await.unwrap();
    emby_db::repo::playstate::mark_played(&pool, user_id, m_reid_id, Utc::now())
        .await
        .unwrap();
    emby_db::repo::playstate::set_favorite(&pool, user_id, m_reid_id, true)
        .await
        .unwrap();

    emby_db::repo::items::update_metadata(
        &pool,
        m_reid_id,
        &emby_db::repo::items::MediaItemUpdate {
            provider_ids: Some(json!({ "Tmdb": tmdb_movie_b })),
            replace_provider_ids: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(
        emby_db::repo::playstate::get(&pool, user_id, m_reid_id)
            .await
            .unwrap()
            .is_none(),
        "Movie B must NOT inherit Movie A's watch state on manual re-identification"
    );

    // Movie A's history remains intact if Movie A is later added!
    let mut m_a_real = empty_media_insert("Real Movie A".into(), "Movie", lib_id);
    m_a_real.path = Some(format!("/tmp/lifecycle/{suffix}/movie-a.mkv"));
    m_a_real.provider_ids = json!({ "Tmdb": tmdb_movie_a });
    let m_a_real_id = emby_db::repo::items::insert(&pool, &m_a_real)
        .await
        .unwrap();
    let m_a_state = emby_db::repo::playstate::get(&pool, user_id, m_a_real_id)
        .await
        .unwrap()
        .expect("Movie A's history must remain untouched");
    assert!(m_a_state.played);
    assert!(m_a_state.is_favorite);

    // 5. Batch mark_played_many / mark_unplayed_many with two versions of same entity
    let mut sib1 = empty_media_insert("Twin".into(), "Movie", lib_id);
    sib1.path = Some(format!("/tmp/lifecycle/{suffix}/twin-1080p.mkv"));
    sib1.source_group = Some(format!("twin-grp-{suffix}"));
    let sib1_id = emby_db::repo::items::insert(&pool, &sib1).await.unwrap();
    let mut sib2 = empty_media_insert("Twin".into(), "Movie", lib_id);
    sib2.path = Some(format!("/tmp/lifecycle/{suffix}/twin-4k.mkv"));
    sib2.source_group = Some(format!("twin-grp-{suffix}"));
    let sib2_id = emby_db::repo::items::insert(&pool, &sib2).await.unwrap();
    emby_db::repo::playstate::mark_played_many(&pool, user_id, &[sib1_id, sib2_id], Utc::now())
        .await
        .unwrap();
    assert!(
        emby_db::repo::playstate::get(&pool, user_id, sib2_id)
            .await
            .unwrap()
            .unwrap()
            .played
    );
    emby_db::repo::playstate::mark_unplayed_many(&pool, user_id, &[sib1_id, sib2_id])
        .await
        .unwrap();
    assert!(
        !emby_db::repo::playstate::get(&pool, user_id, sib1_id)
            .await
            .unwrap()
            .unwrap()
            .played
    );

    // Cleanup
    let _ = emby_db::repo::playlists::delete(&pool, pl_id).await;
    let _ = emby_db::repo::collections::delete(&pool, col_id).await;
    let _ = emby_db::repo::libraries::delete(&pool, lib_id).await;
    let _ = emby_db::repo::users::delete(&pool, user_id).await;
}

struct CountingMockTmdb {
    search_calls: AtomicUsize,
    metadata_calls: AtomicUsize,
    image_calls: AtomicUsize,
    poster_url: String,
    metadata_delay: Duration,
    /// Map lowercase query title -> TMDB external ID
    search_map: HashMap<String, String>,
}

impl CountingMockTmdb {
    fn snapshot(&self) -> (usize, usize, usize) {
        (
            self.search_calls.load(Ordering::SeqCst),
            self.metadata_calls.load(Ordering::SeqCst),
            self.image_calls.load(Ordering::SeqCst),
        )
    }
}

#[async_trait]
impl MetadataProvider for CountingMockTmdb {
    fn name(&self) -> &str {
        "TheMovieDb"
    }

    fn priority(&self) -> u32 {
        1
    }

    fn supports(&self, media_type: MediaType) -> bool {
        matches!(
            media_type,
            MediaType::Movie | MediaType::Series | MediaType::Season | MediaType::Episode
        )
    }

    async fn search(&self, query: &MetadataSearchQuery) -> AppResult<Vec<MetadataSearchResult>> {
        self.search_calls.fetch_add(1, Ordering::SeqCst);
        let key = query.name.trim().to_ascii_lowercase();
        let Some(ext_id) = self.search_map.get(&key).cloned() else {
            return Ok(Vec::new());
        };
        Ok(vec![MetadataSearchResult {
            provider_name: "TheMovieDb".into(),
            external_id: ext_id.clone(),
            name: query.name.clone(),
            original_name: None,
            alternate_names: Vec::new(),
            year: query.year,
            premiere_date: None,
            overview: None,
            image_url: None,
            provider_ids: HashMap::from([("Tmdb".into(), ext_id)]),
        }])
    }

    async fn get_metadata(
        &self,
        external_id: &str,
        media_type: MediaType,
        _language: Option<&str>,
    ) -> AppResult<MetadataResult> {
        self.metadata_calls.fetch_add(1, Ordering::SeqCst);
        if !self.metadata_delay.is_zero() {
            tokio::time::sleep(self.metadata_delay).await;
        }
        let mut provider_ids = HashMap::new();
        let mut season_number = None;
        let mut episode_number = None;
        if matches!(media_type, MediaType::Season | MediaType::Episode) {
            // Provider detail returns a numeric child ID and the coordinates
            // requested through the series route.
            let mut parts = external_id.split(':');
            let series = parts.next().unwrap();
            season_number = parts.next().map(|value| value.parse().unwrap());
            episode_number = parts.next().map(|value| value.parse().unwrap());
            provider_ids.insert("Tmdb".into(), external_id.replace(':', "0"));
            provider_ids.insert("TmdbSeries".into(), series.to_owned());
        } else {
            provider_ids.insert("Tmdb".into(), external_id.to_string());
        }
        Ok(MetadataResult {
            title: Some(format!("Scraped #{external_id}")),
            overview: Some(format!("Overview for {external_id}")),
            year: Some(2010),
            genres: vec!["Sci-Fi".into()],
            season_number,
            episode_number,
            provider_ids,
            ..Default::default()
        })
    }

    async fn get_images(
        &self,
        _external_id: &str,
        _media_type: MediaType,
    ) -> AppResult<Vec<RemoteImageResult>> {
        self.image_calls.fetch_add(1, Ordering::SeqCst);
        Ok(vec![RemoteImageResult {
            url: self.poster_url.clone(),
            thumbnail_url: None,
            image_type: "Primary".into(),
            width: Some(1000),
            height: Some(1500),
            language: Some("zh".into()),
            provider_name: "TheMovieDb".into(),
            rating: Some(9.0),
            vote_count: Some(10),
        }])
    }
}

async fn spawn_tiny_png_server() -> (String, tokio::task::JoinHandle<()>) {
    // Valid 1x1 transparent PNG
    const PNG_1X1: &[u8] = &[
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f,
        0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0a, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0x00,
        0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d, 0xb4, 0x00, 0x00, 0x00, 0x00, 0x49,
        0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
    ];
    let app = axum::Router::new().route(
        "/poster.png",
        axum::routing::get(|| async { ([("content-type", "image/png")], PNG_1X1) }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}/poster.png"), handle)
}

/// Proves multi-version scrape deduplication across all 6 ingestion patterns
/// using a counting MockProvider with real PostgreSQL persistence & real image
/// downloads.
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn multi_version_scrape_deduplication_and_single_flight() {
    let pool = test_pool().await;
    let suffix = Uuid::new_v4().simple().to_string();
    let cache_dir = tempfile::tempdir().unwrap();
    let media_dir = tempfile::tempdir().unwrap();
    let (poster_url, server_handle) = spawn_tiny_png_server().await;

    let tmdb_inception = random_numeric_id(61);
    let tmdb_interstellar = random_numeric_id(62);
    let tmdb_parallel = random_numeric_id(63);
    let tmdb_series = random_numeric_id(64);

    let provider = Arc::new(CountingMockTmdb {
        search_calls: AtomicUsize::new(0),
        metadata_calls: AtomicUsize::new(0),
        image_calls: AtomicUsize::new(0),
        poster_url,
        metadata_delay: Duration::from_millis(60),
        search_map: HashMap::from([
            ("inception".into(), tmdb_inception.clone()),
            ("parallel film".into(), tmdb_parallel.clone()),
        ]),
    });
    let sources = vec![ScrapeSource {
        name: "TheMovieDb",
        priority: 1,
        provider: provider.as_ref(),
    }];
    let scrape_opts = ScrapeOptions {
        read_local_metadata: true,
        reuse_existing_canonical: true,
        ..Default::default()
    };

    let movie_lib = emby_db::repo::libraries::insert(
        &pool,
        &format!("Dedup Movies {suffix}"),
        "movies",
        &json!([media_dir.path().to_string_lossy()]),
        &json!({}),
    )
    .await
    .unwrap();
    let tv_lib = emby_db::repo::libraries::insert(
        &pool,
        &format!("Dedup TV {suffix}"),
        "tvshows",
        &json!([media_dir.path().to_string_lossy()]),
        &json!({}),
    )
    .await
    .unwrap();

    // ── Case A: Same-folder Movie multi-version (V1 scrapes, V2 reuses with 0 remote calls)
    let group = format!("grp-inception-{suffix}");
    let mut v1_in = empty_media_insert("Inception".into(), "Movie", movie_lib);
    v1_in.path = Some(format!(
        "/movies/{suffix}/Inception (2010)/Inception.1080p.mkv"
    ));
    v1_in.source_group = Some(group.clone());
    let v1_id = emby_db::repo::items::insert(&pool, &v1_in).await.unwrap();

    let out1 = scrape_item_full(
        &pool,
        cache_dir.path(),
        emby_metadata::scraper::ScrapeRequest {
            item_id: v1_id,
            name: "Inception",
            year: Some(2010),
            item_type: "Movie",
            sources: &sources,
            media_path: v1_in.path.as_deref().map(Path::new),
            nfo_path: None,
            image_paths: &[],
            language: "zh-CN",
            proxy_url: None,
            options: &scrape_opts,
        },
    )
    .await
    .unwrap();
    assert!(matches!(out1, ScrapeOutcome::Updated { .. }));
    assert_eq!(provider.snapshot(), (1, 1, 1));
    let canonical_entity_id = emby_db::repo::items::get_by_id(&pool, v1_id)
        .await
        .unwrap()
        .unwrap()
        .entity_id;

    let mut v2_in = empty_media_insert("Inception".into(), "Movie", movie_lib);
    v2_in.path = Some(format!(
        "/movies/{suffix}/Inception (2010)/Inception.4K.mkv"
    ));
    v2_in.source_group = Some(group.clone());
    let v2_id = emby_db::repo::items::insert(&pool, &v2_in).await.unwrap();

    let out2 = scrape_item_full(
        &pool,
        cache_dir.path(),
        emby_metadata::scraper::ScrapeRequest {
            item_id: v2_id,
            name: "Inception",
            year: Some(2010),
            item_type: "Movie",
            sources: &sources,
            media_path: v2_in.path.as_deref().map(Path::new),
            nfo_path: None,
            image_paths: &[],
            language: "zh-CN",
            proxy_url: None,
            options: &scrape_opts,
        },
    )
    .await
    .unwrap();
    assert_eq!(out2, ScrapeOutcome::ReusedExisting);
    assert_eq!(
        provider.snapshot(),
        (1, 1, 1),
        "Same-folder new version MUST make zero remote API calls"
    );

    // ── Case B: Misplaced film in same folder with conflicting NFO splits cleanly
    let nfo_path = media_dir.path().join("Interstellar.nfo");
    tokio::fs::write(
        &nfo_path,
        format!("<movie><title>Interstellar</title><tmdbid>{tmdb_interstellar}</tmdbid></movie>"),
    )
    .await
    .unwrap();
    let mut v3_in = empty_media_insert("Interstellar".into(), "Movie", movie_lib);
    v3_in.path = Some(format!(
        "/movies/{suffix}/Inception (2010)/Interstellar.mkv"
    ));
    v3_in.source_group = Some(group.clone());
    let v3_id = emby_db::repo::items::insert(&pool, &v3_in).await.unwrap();

    let out3 = scrape_item_full(
        &pool,
        cache_dir.path(),
        emby_metadata::scraper::ScrapeRequest {
            item_id: v3_id,
            name: "Interstellar",
            year: Some(2014),
            item_type: "Movie",
            sources: &sources,
            media_path: v3_in.path.as_deref().map(Path::new),
            nfo_path: Some(&nfo_path),
            image_paths: &[],
            language: "zh-CN",
            proxy_url: None,
            options: &scrape_opts,
        },
    )
    .await
    .unwrap();
    assert!(matches!(out3, ScrapeOutcome::Updated { .. }));
    let v3_entity = emby_db::repo::items::get_by_id(&pool, v3_id)
        .await
        .unwrap()
        .unwrap()
        .entity_id;
    assert_ne!(
        v3_entity, canonical_entity_id,
        "Conflicting NFO must split misplaced film out into its own entity"
    );
    let before_case_c = provider.snapshot();

    // ── Case C: Cross-folder movie with `[tmdbid-...]` tag reuses canonical entity with 0 calls
    let mut v4_in = empty_media_insert("Inception".into(), "Movie", movie_lib);
    v4_in.path = Some(format!(
        "/movies-4k/{suffix}/Inception (2010) [tmdbid-{tmdb_inception}]/Inception.REMUX.mkv"
    ));
    let v4_id = emby_db::repo::items::insert(&pool, &v4_in).await.unwrap();

    let out4 = scrape_item_full(
        &pool,
        cache_dir.path(),
        emby_metadata::scraper::ScrapeRequest {
            item_id: v4_id,
            name: "Inception",
            year: Some(2010),
            item_type: "Movie",
            sources: &sources,
            media_path: v4_in.path.as_deref().map(Path::new),
            nfo_path: None,
            image_paths: &[],
            language: "zh-CN",
            proxy_url: None,
            options: &scrape_opts,
        },
    )
    .await
    .unwrap();
    assert_eq!(out4, ScrapeOutcome::ReusedExisting);
    assert_eq!(
        provider.snapshot(),
        before_case_c,
        "Cross-folder movie with [tmdbid-...] must make ZERO remote calls"
    );
    assert_eq!(
        emby_db::repo::items::get_by_id(&pool, v4_id)
            .await
            .unwrap()
            .unwrap()
            .entity_id,
        canonical_entity_id
    );

    // ── Case D: Cross-folder movie WITHOUT local hints runs 1 search, 0 detail, 0 images
    let mut v5_in = empty_media_insert("Inception".into(), "Movie", movie_lib);
    v5_in.path = Some(format!("/movies-other/{suffix}/Inception.2010.mkv"));
    let v5_id = emby_db::repo::items::insert(&pool, &v5_in).await.unwrap();

    let out5 = scrape_item_full(
        &pool,
        cache_dir.path(),
        emby_metadata::scraper::ScrapeRequest {
            item_id: v5_id,
            name: "Inception",
            year: Some(2010),
            item_type: "Movie",
            sources: &sources,
            media_path: v5_in.path.as_deref().map(Path::new),
            nfo_path: None,
            image_paths: &[],
            language: "zh-CN",
            proxy_url: None,
            options: &scrape_opts,
        },
    )
    .await
    .unwrap();
    assert_eq!(out5, ScrapeOutcome::ReusedExisting);
    assert_eq!(
        provider.snapshot(),
        (before_case_c.0 + 1, before_case_c.1, before_case_c.2),
        "Cross-folder movie without local hints must only run search (0 get_metadata, 0 get_images)"
    );
    assert_eq!(
        emby_db::repo::items::get_by_id(&pool, v5_id)
            .await
            .unwrap()
            .unwrap()
            .entity_id,
        canonical_entity_id
    );

    // ── Case E: TV Episode second version (even ungrouped) reuses scraped Episode with 0 calls
    let mut ser_in = empty_media_insert("Demo Show".into(), "Series", tv_lib);
    ser_in.is_folder = true;
    ser_in.is_synthetic = true;
    ser_in.provider_ids = json!({ "Tmdb": tmdb_series });
    let ser_id = emby_db::repo::items::insert(&pool, &ser_in).await.unwrap();

    let mut sea_in = empty_media_insert("Season 1".into(), "Season", tv_lib);
    sea_in.is_folder = true;
    sea_in.is_synthetic = true;
    sea_in.parent_id = Some(ser_id);
    sea_in.series_id = Some(ser_id);
    sea_in.index_number = Some(1);
    let sea_id = emby_db::repo::items::insert(&pool, &sea_in).await.unwrap();

    let mut ep1_in = empty_media_insert("S01E01".into(), "Episode", tv_lib);
    ep1_in.parent_id = Some(sea_id);
    ep1_in.series_id = Some(ser_id);
    ep1_in.season_id = Some(sea_id);
    ep1_in.parent_index_number = Some(1);
    ep1_in.index_number = Some(1);
    ep1_in.path = Some(format!("/tv/{suffix}/Show/S01/S01E01.1080p.mkv"));
    let ep1_id = emby_db::repo::items::insert(&pool, &ep1_in).await.unwrap();

    let ep1_out = scrape_item_full(
        &pool,
        cache_dir.path(),
        emby_metadata::scraper::ScrapeRequest {
            item_id: ep1_id,
            name: "S01E01",
            year: None,
            item_type: "Episode",
            sources: &sources,
            media_path: ep1_in.path.as_deref().map(Path::new),
            nfo_path: None,
            image_paths: &[],
            language: "zh-CN",
            proxy_url: None,
            options: &scrape_opts,
        },
    )
    .await
    .unwrap();
    assert!(matches!(ep1_out, ScrapeOutcome::Updated { .. }));
    let ep1_entity = emby_db::repo::items::get_by_id(&pool, ep1_id)
        .await
        .unwrap()
        .unwrap()
        .entity_id;
    let before_ep2 = provider.snapshot();

    let mut ep2_in = empty_media_insert("S01E01".into(), "Episode", tv_lib);
    ep2_in.parent_id = Some(sea_id);
    ep2_in.series_id = Some(ser_id);
    ep2_in.season_id = Some(sea_id);
    ep2_in.parent_index_number = Some(1);
    ep2_in.index_number = Some(1);
    ep2_in.path = Some(format!("/tv-4k/{suffix}/Show/S01/S01E01.2160p.mkv"));
    let ep2_id = emby_db::repo::items::insert(&pool, &ep2_in).await.unwrap();

    let ep2_out = scrape_item_full(
        &pool,
        cache_dir.path(),
        emby_metadata::scraper::ScrapeRequest {
            item_id: ep2_id,
            name: "S01E01",
            year: None,
            item_type: "Episode",
            sources: &sources,
            media_path: ep2_in.path.as_deref().map(Path::new),
            nfo_path: None,
            image_paths: &[],
            language: "zh-CN",
            proxy_url: None,
            options: &scrape_opts,
        },
    )
    .await
    .unwrap();
    assert_eq!(ep2_out, ScrapeOutcome::ReusedExisting);
    assert_eq!(
        provider.snapshot(),
        before_ep2,
        "Episode second version must reuse scraped Episode entity with ZERO remote calls"
    );
    assert_eq!(
        emby_db::repo::items::get_by_id(&pool, ep2_id)
            .await
            .unwrap()
            .unwrap()
            .entity_id,
        ep1_entity
    );

    // ── Case F: Concurrent parallel scrape of 2 brand-new cross-folder versions (Single-Flight)
    let before_parallel = provider.snapshot();
    let mut p1_in = empty_media_insert("Parallel Film".into(), "Movie", movie_lib);
    p1_in.path = Some(format!(
        "/movies-p1/{suffix}/Parallel Film (2010) [tmdbid-{tmdb_parallel}]/Parallel Film.1080p.mkv"
    ));
    let p1_id = emby_db::repo::items::insert(&pool, &p1_in).await.unwrap();

    let mut p2_in = empty_media_insert("Parallel Film".into(), "Movie", movie_lib);
    p2_in.path = Some(format!(
        "/movies-p2/{suffix}/Parallel Film (2010) [tmdbid-{tmdb_parallel}]/Parallel Film.4K.mkv"
    ));
    let p2_id = emby_db::repo::items::insert(&pool, &p2_in).await.unwrap();

    let (res_p1, res_p2) = tokio::join!(
        scrape_item_full(
            &pool,
            cache_dir.path(),
            emby_metadata::scraper::ScrapeRequest {
                item_id: p1_id,
                name: "Parallel Film",
                year: Some(2010),
                item_type: "Movie",
                sources: &sources,
                media_path: p1_in.path.as_deref().map(Path::new),
                nfo_path: None,
                image_paths: &[],
                language: "zh-CN",
                proxy_url: None,
                options: &scrape_opts,
            },
        ),
        scrape_item_full(
            &pool,
            cache_dir.path(),
            emby_metadata::scraper::ScrapeRequest {
                item_id: p2_id,
                name: "Parallel Film",
                year: Some(2010),
                item_type: "Movie",
                sources: &sources,
                media_path: p2_in.path.as_deref().map(Path::new),
                nfo_path: None,
                image_paths: &[],
                language: "zh-CN",
                proxy_url: None,
                options: &scrape_opts,
            },
        ),
    );
    let out_p1 = res_p1.unwrap();
    let out_p2 = res_p2.unwrap();
    let updated_count = [out_p1.clone(), out_p2.clone()]
        .iter()
        .filter(|o| matches!(o, ScrapeOutcome::Updated { .. }))
        .count();
    let reused_count = [out_p1, out_p2]
        .iter()
        .filter(|o| matches!(o, ScrapeOutcome::ReusedExisting))
        .count();
    assert_eq!(
        updated_count, 1,
        "Exactly one concurrent worker should scrape"
    );
    assert_eq!(
        reused_count, 1,
        "Second concurrent worker should reuse canonical entity"
    );
    assert_eq!(
        provider.snapshot(),
        (
            before_parallel.0,
            before_parallel.1 + 1,
            before_parallel.2 + 1
        ),
        "Single-flight must coalesce concurrent scrapes to 1 get_metadata and 1 get_images"
    );
    let p1_entity = emby_db::repo::items::get_by_id(&pool, p1_id)
        .await
        .unwrap()
        .unwrap()
        .entity_id;
    let p2_entity = emby_db::repo::items::get_by_id(&pool, p2_id)
        .await
        .unwrap()
        .unwrap()
        .entity_id;
    assert_eq!(p1_entity, p2_entity);

    // Cleanup
    server_handle.abort();
    let _ = emby_db::repo::libraries::delete(&pool, movie_lib).await;
    let _ = emby_db::repo::libraries::delete(&pool, tv_lib).await;
}

/// Verifies upgraded synthetic Series lookup by path, provider ID, original title,
/// and compatible year (allowing unscraped `production_year IS NULL` to absorb
/// `(2008)` while preventing distinct-year shows from colliding).
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn series_rename_lookup_reuses_existing_series_by_path_provider_and_year() {
    let pool = test_pool().await;
    let suffix = Uuid::new_v4().simple().to_string();
    let tmdb_bb = random_numeric_id(51);

    let lib_id = emby_db::repo::libraries::insert(
        &pool,
        &format!("Series Lookup Lib {suffix}"),
        "tvshows",
        &json!(["/tmp/series-lookup"]),
        &json!({}),
    )
    .await
    .unwrap();

    // 1. Unscraped Series without year (`绝命毒师`) -> matches when folder gains `(2008)`
    let mut unscraped = empty_media_insert("绝命毒师".into(), "Series", lib_id);
    unscraped.is_folder = true;
    unscraped.is_synthetic = true;
    unscraped.path = Some(format!("/tmp/series-lookup/{suffix}/绝命毒师"));
    let unscraped_id = emby_db::repo::items::insert(&pool, &unscraped)
        .await
        .unwrap();

    let found_with_year = emby_db::repo::items::find_synthetic_series_by_name_and_year(
        &pool,
        lib_id,
        "绝命毒师",
        Some(2008),
        &[],
    )
    .await
    .unwrap()
    .expect("Unscraped series with NULL year must match when folder gains (2008)");
    assert_eq!(found_with_year.id, unscraped_id);

    // Populate TMDB ID and OriginalTitle, and simulate online path rename
    emby_db::repo::items::update_metadata(
        &pool,
        unscraped_id,
        &emby_db::repo::items::MediaItemUpdate {
            original_title: Some("Breaking Bad".into()),
            production_year: Some(2008),
            provider_ids: Some(json!({ "Tmdb": tmdb_bb })),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let renamed_dir = format!("/tmp/series-lookup/{suffix}/Breaking Bad (2008) [tmdbid-{tmdb_bb}]");
    emby_db::repo::items::update_version_path(&pool, unscraped_id, &renamed_dir)
        .await
        .unwrap();

    // Match by exact folder path
    let by_path = emby_db::repo::items::find_synthetic_series_by_path(&pool, lib_id, &renamed_dir)
        .await
        .unwrap()
        .expect("Online renamed folder path must match existing Series");
    assert_eq!(by_path.id, unscraped_id);

    // Match by provider ID
    let by_provider = emby_db::repo::items::find_synthetic_series_by_provider_ids(
        &pool,
        lib_id,
        &[("tmdb".into(), tmdb_bb.clone())],
    )
    .await
    .unwrap()
    .expect("Provider ID must match existing Series");
    assert_eq!(by_provider.id, unscraped_id);

    // Match by original_title
    let by_orig = emby_db::repo::items::find_synthetic_series_by_name_and_year(
        &pool,
        lib_id,
        "Breaking Bad",
        Some(2008),
        &[],
    )
    .await
    .unwrap()
    .expect("Original title must match existing Series");
    assert_eq!(by_orig.id, unscraped_id);

    // Conflicting incoming provider ID must NOT match existing scraped Series (#4)
    let conflicting_other = random_numeric_id(52);
    let conflicting_lookup = emby_db::repo::items::find_synthetic_series_by_name_and_year(
        &pool,
        lib_id,
        "Breaking Bad",
        Some(2008),
        &[("tmdb".into(), conflicting_other)],
    )
    .await
    .unwrap();
    assert!(
        conflicting_lookup.is_none(),
        "Name fallback must exclude Series whose normalized provider ID conflicts"
    );

    // 2. Distinct-year shows (`The Office (2001)` vs `The Office (2005)`) MUST NOT collide
    let mut office_uk = empty_media_insert("The Office".into(), "Series", lib_id);
    office_uk.is_folder = true;
    office_uk.is_synthetic = true;
    office_uk.production_year = Some(2001);
    let _office_uk_id = emby_db::repo::items::insert(&pool, &office_uk)
        .await
        .unwrap();

    let office_us = emby_db::repo::items::find_synthetic_series_by_name_and_year(
        &pool,
        lib_id,
        "The Office",
        Some(2005),
        &[],
    )
    .await
    .unwrap();
    assert!(
        office_us.is_none(),
        "Distinct-year Series (2001 vs 2005) must never collide"
    );

    let _ = emby_db::repo::libraries::delete(&pool, lib_id).await;
}

/// Regression Suite 1 (#1, #9, #11, #22):
/// - Series A -> B re-identification with stale `TmdbSeries` on Episode MUST NOT
///   leak A's watch state, favorites, collection, or playlist onto B.
/// - Rewatching a previously played movie preserves newer `played=false` + position.
/// - Live cross-library IMDb alias does NOT resurrect unfavorited state on refresh.
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn series_reidentify_with_stale_tmdb_series_and_safe_merge_semantics() {
    let pool = test_pool().await;
    let suffix = Uuid::new_v4().simple().to_string();
    let series_a_tmdb = random_numeric_id(41);
    let series_b_tmdb = random_numeric_id(42);
    let movie_rewatch_tmdb = random_numeric_id(43);
    let movie_alias_tmdb = random_numeric_id(44);
    let movie_alias_imdb = format!("tt{}", random_numeric_id(44));

    let user_id = emby_db::repo::users::insert(
        &pool,
        &format!("reid-suite-user-{suffix}"),
        "",
        &json!({ "IsAdministrator": false, "EnableAllFolders": true }),
        &json!({}),
    )
    .await
    .unwrap();
    let lib_a = emby_db::repo::libraries::insert(
        &pool,
        &format!("ReID Lib A {suffix}"),
        "tvshows",
        &json!(["/tmp/reid-a"]),
        &json!({}),
    )
    .await
    .unwrap();
    let lib_b = emby_db::repo::libraries::insert(
        &pool,
        &format!("ReID Lib B {suffix}"),
        "movies",
        &json!(["/tmp/reid-b"]),
        &json!({}),
    )
    .await
    .unwrap();

    // 1. Series A fully scraped with Episode carrying `TmdbSeries = series_a_tmdb` (#1)
    let mut ser_in = empty_media_insert("Show A".into(), "Series", lib_a);
    ser_in.is_folder = true;
    ser_in.is_synthetic = true;
    let ser_id = emby_db::repo::items::insert(&pool, &ser_in).await.unwrap();
    emby_db::repo::items::update_metadata(
        &pool,
        ser_id,
        &emby_db::repo::items::MediaItemUpdate {
            provider_ids: Some(json!({ "Tmdb": series_a_tmdb })),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let mut sea_in = empty_media_insert("Season 1".into(), "Season", lib_a);
    sea_in.is_folder = true;
    sea_in.is_synthetic = true;
    sea_in.parent_id = Some(ser_id);
    sea_in.series_id = Some(ser_id);
    sea_in.index_number = Some(1);
    let sea_id = emby_db::repo::items::insert(&pool, &sea_in).await.unwrap();

    let mut ep_in = empty_media_insert("Episode 1".into(), "Episode", lib_a);
    ep_in.parent_id = Some(sea_id);
    ep_in.series_id = Some(ser_id);
    ep_in.season_id = Some(sea_id);
    ep_in.parent_index_number = Some(1);
    ep_in.index_number = Some(1);
    ep_in.path = Some(format!("/tmp/reid-a/{suffix}/Show/S01E01.mkv"));
    let ep_id = emby_db::repo::items::insert(&pool, &ep_in).await.unwrap();
    emby_db::repo::items::update_metadata(
        &pool,
        ep_id,
        &emby_db::repo::items::MediaItemUpdate {
            provider_ids: Some(json!({
                "Tmdb": format!("{series_a_tmdb}0101"),
                "TmdbSeries": series_a_tmdb,
            })),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    emby_db::repo::playstate::mark_played(&pool, user_id, ep_id, Utc::now())
        .await
        .unwrap();
    emby_db::repo::playstate::set_favorite(&pool, user_id, ep_id, true)
        .await
        .unwrap();
    let col_id = emby_db::repo::collections::insert_with_items(
        &pool,
        &format!("Show A Box {suffix}"),
        None,
        &[ep_id],
        false,
    )
    .await
    .unwrap();
    let (pl_id, _) = emby_db::repo::playlists::insert_with_items(
        &pool,
        &format!("Show A Playlist {suffix}"),
        user_id,
        Some("Video"),
        &[ep_id],
    )
    .await
    .unwrap();

    // Direct DB re-identification of Series A -> B while Episode STILL holds stale `TmdbSeries = A`!
    emby_db::repo::items::update_metadata(
        &pool,
        ser_id,
        &emby_db::repo::items::MediaItemUpdate {
            provider_ids: Some(json!({ "Tmdb": series_b_tmdb })),
            replace_provider_ids: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();

    assert!(
        emby_db::repo::playstate::get(&pool, user_id, ep_id)
            .await
            .unwrap()
            .is_none(),
        "Re-identified Series B Episode must NOT inherit Series A watch state or favorite"
    );
    assert!(
        emby_db::repo::collections::get_item_ids(&pool, col_id)
            .await
            .unwrap()
            .is_empty(),
        "Series A collection membership must NOT migrate onto Series B"
    );
    assert_eq!(
        emby_db::repo::playlists::get_visible_item_count(&pool, pl_id, &[lib_a], None, None, false)
            .await
            .unwrap(),
        0,
        "Series A playlist entry must NOT migrate onto Series B"
    );

    // Re-adding Series A proves Series A's original state remained completely intact!
    let mut ser_a_real = empty_media_insert("Real Show A".into(), "Series", lib_a);
    ser_a_real.is_folder = true;
    ser_a_real.is_synthetic = true;
    ser_a_real.provider_ids = json!({ "Tmdb": series_a_tmdb });
    let ser_a_real_id = emby_db::repo::items::insert(&pool, &ser_a_real)
        .await
        .unwrap();
    let mut ep_a_real = empty_media_insert("Episode 1".into(), "Episode", lib_a);
    ep_a_real.parent_id = Some(ser_a_real_id);
    ep_a_real.series_id = Some(ser_a_real_id);
    ep_a_real.parent_index_number = Some(1);
    ep_a_real.index_number = Some(1);
    ep_a_real.path = Some(format!("/tmp/reid-a/{suffix}/RealA/S01E01.mkv"));
    let ep_a_real_id = emby_db::repo::items::insert(&pool, &ep_a_real)
        .await
        .unwrap();
    let restored_a = emby_db::repo::playstate::get(&pool, user_id, ep_a_real_id)
        .await
        .unwrap()
        .expect("Series A watch history must stay intact after re-identifying another show");
    assert!(restored_a.played && restored_a.is_favorite);

    // 2. Rewatch preservation (#11): older `played=true` + newer `played=false, 30m` -> keeps rewatch
    let mut old_m = empty_media_insert("Rewatch Film".into(), "Movie", lib_b);
    old_m.path = Some(format!("/tmp/reid-b/{suffix}/rewatch-old.mkv"));
    old_m.provider_ids = json!({ "Tmdb": movie_rewatch_tmdb });
    let old_m_id = emby_db::repo::items::insert(&pool, &old_m).await.unwrap();
    let t_old = Utc::now() - chrono::Duration::hours(2);
    emby_db::repo::playstate::mark_played(&pool, user_id, old_m_id, t_old)
        .await
        .unwrap();
    emby_db::repo::items::delete(&pool, old_m_id).await.unwrap();

    let mut new_m = empty_media_insert("Rewatch Film 4K".into(), "Movie", lib_b);
    new_m.path = Some(format!("/tmp/reid-b/{suffix}/rewatch-4k.mkv"));
    new_m.run_time_ticks = Some(60_000_000_000);
    let new_m_id = emby_db::repo::items::insert(&pool, &new_m).await.unwrap();
    // User starts rewatching new 4K file before scrape finishes
    emby_db::repo::playstate::record_playback_progress(
        &pool,
        user_id,
        new_m_id,
        18_000_000_000,
        Some(60_000_000_000),
        None,
        Utc::now(),
    )
    .await
    .unwrap();
    // Scrape completes -> promotes provisional key into existing played TMDB key
    emby_db::repo::items::update_metadata(
        &pool,
        new_m_id,
        &emby_db::repo::items::MediaItemUpdate {
            provider_ids: Some(json!({ "Tmdb": movie_rewatch_tmdb })),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let merged_rewatch = emby_db::repo::playstate::get(&pool, user_id, new_m_id)
        .await
        .unwrap()
        .expect("Merged rewatch state must exist");
    assert!(
        !merged_rewatch.played,
        "Newer rewatch (played=false) must NOT be clobbered by older played=true"
    );
    assert_eq!(merged_rewatch.playback_position_ticks, 18_000_000_000);
    assert_eq!(merged_rewatch.play_count, 1);

    // 3. Active cross-library IMDb alias must NOT resurrect unfavorited state (#9)
    let mut imdb_live = empty_media_insert("Alias Film".into(), "Movie", lib_a);
    imdb_live.path = Some(format!("/tmp/reid-a/{suffix}/alias-imdb.mkv"));
    imdb_live.provider_ids = json!({ "Imdb": movie_alias_imdb });
    let imdb_live_id = emby_db::repo::items::insert(&pool, &imdb_live)
        .await
        .unwrap();
    emby_db::repo::playstate::set_favorite(&pool, user_id, imdb_live_id, true)
        .await
        .unwrap();

    let mut tmdb_live = empty_media_insert("Alias Film 4K".into(), "Movie", lib_b);
    tmdb_live.path = Some(format!("/tmp/reid-b/{suffix}/alias-tmdb.mkv"));
    let tmdb_live_id = emby_db::repo::items::insert(&pool, &tmdb_live)
        .await
        .unwrap();
    emby_db::repo::items::update_metadata(
        &pool,
        tmdb_live_id,
        &emby_db::repo::items::MediaItemUpdate {
            provider_ids: Some(json!({ "Tmdb": movie_alias_tmdb, "Imdb": movie_alias_imdb })),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    emby_db::repo::playstate::set_favorite(&pool, user_id, tmdb_live_id, false)
        .await
        .unwrap();
    // Refresh metadata on Lib B -> must NOT resurrect favorite from still-live Lib A IMDb key!
    emby_db::repo::items::update_metadata(
        &pool,
        tmdb_live_id,
        &emby_db::repo::items::MediaItemUpdate {
            overview: Some("Refreshed overview".into()),
            provider_ids: Some(json!({ "Tmdb": movie_alias_tmdb, "Imdb": movie_alias_imdb })),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let after_refresh = emby_db::repo::playstate::get(&pool, user_id, tmdb_live_id)
        .await
        .unwrap();
    assert!(
        after_refresh.is_none_or(|ud| !ud.is_favorite),
        "Unfavorited item must NOT have favorite resurrected from live alias key"
    );

    let _ = emby_db::repo::playlists::delete(&pool, pl_id).await;
    let _ = emby_db::repo::collections::delete(&pool, col_id).await;
    let _ = emby_db::repo::libraries::delete(&pool, lib_a).await;
    let _ = emby_db::repo::libraries::delete(&pool, lib_b).await;
    let _ = emby_db::repo::users::delete(&pool, user_id).await;
}

/// Regression Suite 2 (#12, #13, #14, #23):
/// - Dual-library same Movie/Series deduplicates Resume, count_resume_items, and global NextUp.
/// - Restricted user's `get_recently_played_item_ids_for_user` picks the visible library's copy.
/// - Series/Season episode expansion yields 1 primary version per logical Episode (no multi-version dupes).
/// - Moving a visible playlist item across an offline leading slot preserves offline slot order.
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn dual_library_dedup_visibility_season_expansion_and_offline_playlist_move() {
    let pool = test_pool().await;
    let suffix = Uuid::new_v4().simple().to_string();
    let shared_movie_tmdb = random_numeric_id(31);
    let shared_series_tmdb = random_numeric_id(32);

    let user_all = emby_db::repo::users::insert(
        &pool,
        &format!("dual-all-{suffix}"),
        "",
        &json!({ "IsAdministrator": false, "EnableAllFolders": true }),
        &json!({}),
    )
    .await
    .unwrap();
    let user_b_only = emby_db::repo::users::insert(
        &pool,
        &format!("dual-bonly-{suffix}"),
        "",
        &json!({ "IsAdministrator": false, "EnableAllFolders": false }),
        &json!({}),
    )
    .await
    .unwrap();
    let lib_a = emby_db::repo::libraries::insert(
        &pool,
        &format!("Dual 1080p {suffix}"),
        "movies",
        &json!(["/tmp/dual-a"]),
        &json!({}),
    )
    .await
    .unwrap();
    let lib_b = emby_db::repo::libraries::insert(
        &pool,
        &format!("Dual 4K {suffix}"),
        "movies",
        &json!(["/tmp/dual-b"]),
        &json!({}),
    )
    .await
    .unwrap();

    // Shared Movie in BOTH libraries
    let mut m_a = empty_media_insert("Shared Film".into(), "Movie", lib_a);
    m_a.path = Some(format!("/tmp/dual-a/{suffix}/Shared.1080p.mkv"));
    m_a.run_time_ticks = Some(80_000_000_000);
    m_a.provider_ids = json!({ "Tmdb": shared_movie_tmdb });
    let m_a_id = emby_db::repo::items::insert(&pool, &m_a).await.unwrap();

    let mut m_b = empty_media_insert("Shared Film".into(), "Movie", lib_b);
    m_b.path = Some(format!("/tmp/dual-b/{suffix}/Shared.4K.mkv"));
    m_b.run_time_ticks = Some(80_000_000_000);
    m_b.provider_ids = json!({ "Tmdb": shared_movie_tmdb });
    let m_b_id = emby_db::repo::items::insert(&pool, &m_b).await.unwrap();

    // 1. Resume deduplication across libraries (#12)
    emby_db::repo::playstate::record_playback_progress(
        &pool,
        user_all,
        m_a_id,
        20_000_000_000,
        Some(80_000_000_000),
        None,
        Utc::now(),
    )
    .await
    .unwrap();
    assert_eq!(
        emby_db::repo::playstate::count_resume_items(
            &pool,
            user_all,
            &[lib_a, lib_b],
            None,
            None,
            None,
            None,
            false
        )
        .await
        .unwrap(),
        1,
        "count_resume_items must deduplicate same work across libraries"
    );
    let resume_page = emby_db::repo::playstate::get_resume_item_page(
        &pool,
        user_all,
        &[lib_a, lib_b],
        None,
        None,
        None,
        None,
        false,
        0,
        10,
    )
    .await
    .unwrap();
    assert_eq!(
        resume_page.len(),
        1,
        "get_resume_item_page must return 1 card per logical work across libraries"
    );

    // 2. Visibility pushed inside recently played LATERAL (#23)
    emby_db::repo::playstate::mark_played(&pool, user_b_only, m_b_id, Utc::now())
        .await
        .unwrap();
    let recent_for_b = emby_db::repo::playstate::get_recently_played_item_ids_for_user(
        &pool,
        user_b_only,
        None,
        &[lib_b],
        None,
        None,
        false,
        10,
    )
    .await
    .unwrap();
    assert_eq!(
        recent_for_b,
        vec![m_b_id],
        "Restricted user must receive their accessible library's version, not get dropped by earlier hidden library"
    );

    // 3. Global NextUp deduplication across libraries (#12) + Episode expansion dedup (#13)
    let mut series_ids = Vec::new();
    let mut season_ids = Vec::new();
    let mut ep1_ids = Vec::new();
    for (idx, lib) in [lib_a, lib_b].into_iter().enumerate() {
        let mut s = empty_media_insert("Shared Show".into(), "Series", lib);
        s.is_folder = true;
        s.is_synthetic = true;
        s.provider_ids = json!({ "Tmdb": shared_series_tmdb });
        let sid = emby_db::repo::items::insert(&pool, &s).await.unwrap();
        series_ids.push(sid);

        let mut sea = empty_media_insert("Season 1".into(), "Season", lib);
        sea.is_folder = true;
        sea.is_synthetic = true;
        sea.parent_id = Some(sid);
        sea.series_id = Some(sid);
        sea.index_number = Some(1);
        let sea_id = emby_db::repo::items::insert(&pool, &sea).await.unwrap();
        season_ids.push(sea_id);

        for ep_num in 1..=2 {
            let mut ep = empty_media_insert(format!("S01E0{ep_num}"), "Episode", lib);
            ep.parent_id = Some(sea_id);
            ep.series_id = Some(sid);
            ep.season_id = Some(sea_id);
            ep.parent_index_number = Some(1);
            ep.index_number = Some(ep_num);
            ep.path = Some(format!("/tmp/dual-{idx}/{suffix}/S01E0{ep_num}.mkv"));
            let eid = emby_db::repo::items::insert(&pool, &ep).await.unwrap();
            if ep_num == 1 {
                ep1_ids.push(eid);
            }
        }
    }
    // Add a second version of Lib A's S01E01 and merge into Lib A's S01E01 entity
    let mut ep1_v2 = empty_media_insert("S01E01 4K".into(), "Episode", lib_a);
    ep1_v2.parent_id = Some(season_ids[0]);
    ep1_v2.series_id = Some(series_ids[0]);
    ep1_v2.season_id = Some(season_ids[0]);
    ep1_v2.parent_index_number = Some(1);
    ep1_v2.index_number = Some(1);
    ep1_v2.path = Some(format!("/tmp/dual-0/{suffix}/S01E01.4K.mkv"));
    let ep1_v2_id = emby_db::repo::items::insert(&pool, &ep1_v2).await.unwrap();
    emby_db::repo::items::merge_versions_into_primary(&pool, ep1_ids[0], &[ep1_v2_id])
        .await
        .unwrap();

    // Mark S01E01 watched -> global NextUp across [lib_a, lib_b] must yield 1 S01E02 (not 2)!
    emby_db::repo::playstate::mark_played(&pool, user_all, ep1_ids[0], Utc::now())
        .await
        .unwrap();
    let (next_up, next_up_total) = emby_db::repo::items::get_next_up_global(
        &pool,
        user_all,
        &[lib_a, lib_b],
        None,
        false,
        None,
        0,
        10,
    )
    .await
    .unwrap();
    assert_eq!(next_up_total, 1);
    assert_eq!(next_up.len(), 1);
    assert_eq!(next_up[0].index_number, Some(2));

    // Expanding Series/Season in Lib A must return 2 episodes (1 per logical Episode, not 3 versions!)
    let expanded_series = emby_db::repo::items::get_episode_ids_by_series(&pool, &[series_ids[0]])
        .await
        .unwrap();
    assert_eq!(
        expanded_series
            .get(&series_ids[0])
            .map(Vec::len)
            .unwrap_or(0),
        2,
        "get_episode_ids_by_series must emit 1 primary version per logical Episode"
    );
    let expanded_season = emby_db::repo::items::get_episode_ids_by_seasons(&pool, &[season_ids[0]])
        .await
        .unwrap();
    assert_eq!(
        expanded_season
            .get(&season_ids[0])
            .map(Vec::len)
            .unwrap_or(0),
        2,
        "get_episode_ids_by_seasons must emit 1 primary version per logical Episode"
    );

    let file = expanded_series[&series_ids[0]][0];
    let targets =
        emby_db::repo::items::playlist_targets(&pool, &[series_ids[0], season_ids[0], file])
            .await
            .unwrap();
    assert_eq!(
        targets[&series_ids[0]].item_ids,
        expanded_series[&series_ids[0]]
    );
    assert_eq!(
        targets[&season_ids[0]].item_ids,
        expanded_season[&season_ids[0]]
    );
    assert_eq!(targets[&file].item_ids, vec![file]);

    // 4. Playlist move across leading offline entry (#14)
    let mut off_m = empty_media_insert("Offline X".into(), "Movie", lib_a);
    off_m.path = Some(format!("/tmp/dual-a/{suffix}/offline-x.mkv"));
    off_m.provider_ids = json!({ "Tmdb": random_numeric_id(33) });
    let off_id = emby_db::repo::items::insert(&pool, &off_m).await.unwrap();

    let mut vis_a = empty_media_insert("Visible A".into(), "Movie", lib_a);
    vis_a.path = Some(format!("/tmp/dual-a/{suffix}/vis-a.mkv"));
    vis_a.provider_ids = json!({ "Tmdb": random_numeric_id(34) });
    let vis_a_id = emby_db::repo::items::insert(&pool, &vis_a).await.unwrap();

    let mut vis_b = empty_media_insert("Visible B".into(), "Movie", lib_a);
    vis_b.path = Some(format!("/tmp/dual-a/{suffix}/vis-b.mkv"));
    vis_b.provider_ids = json!({ "Tmdb": random_numeric_id(35) });
    let vis_b_id = emby_db::repo::items::insert(&pool, &vis_b).await.unwrap();

    let (pl_id, _) = emby_db::repo::playlists::insert_with_items(
        &pool,
        &format!("Offline Move {suffix}"),
        user_all,
        Some("Video"),
        &[off_id, vis_a_id, vis_b_id],
    )
    .await
    .unwrap();
    // Take Offline X offline so visible order is [Visible A, Visible B]
    emby_db::repo::items::delete(&pool, off_id).await.unwrap();
    let visible_before = emby_db::repo::playlists::get_visible_items_page(
        &pool,
        pl_id,
        &[lib_a],
        None,
        None,
        false,
        0,
        10,
    )
    .await
    .unwrap();
    assert_eq!(
        visible_before.iter().map(|r| r.item_id).collect::<Vec<_>>(),
        vec![vis_a_id, vis_b_id]
    );

    // Map visible reorder (move Visible A from visible index 0 -> visible index 1) onto persisted order
    let all_entries = emby_db::repo::playlists::get_items(&pool, pl_id)
        .await
        .unwrap();
    let visible_entry_ids: std::collections::HashSet<i64> =
        visible_before.iter().map(|r| r.entry_id).collect();
    let mut visible_slots = Vec::new();
    let mut visible_ordered = Vec::new();
    for (idx, row) in all_entries.iter().enumerate() {
        if visible_entry_ids.contains(&row.entry_id) {
            visible_slots.push(idx);
            visible_ordered.push(row.entry_id);
        }
    }
    let moving = visible_ordered.remove(0);
    visible_ordered.insert(1, moving);
    let mut full_reordered: Vec<i64> = all_entries.iter().map(|r| r.entry_id).collect();
    for (slot, entry_id) in visible_slots.into_iter().zip(visible_ordered.into_iter()) {
        full_reordered[slot] = entry_id;
    }
    emby_db::repo::playlists::reorder_entries(&pool, pl_id, &full_reordered)
        .await
        .unwrap();

    let visible_after = emby_db::repo::playlists::get_visible_items_page(
        &pool,
        pl_id,
        &[lib_a],
        None,
        None,
        false,
        0,
        10,
    )
    .await
    .unwrap();
    assert_eq!(
        visible_after.iter().map(|r| r.item_id).collect::<Vec<_>>(),
        vec![vis_b_id, vis_a_id]
    );
    let all_after = emby_db::repo::playlists::get_items(&pool, pl_id)
        .await
        .unwrap();
    assert_eq!(
        all_after[0].entry_id, all_entries[0].entry_id,
        "Offline entry must stay anchored at its original slot"
    );

    let _ = emby_db::repo::playlists::delete(&pool, pl_id).await;
    let _ = emby_db::repo::libraries::delete(&pool, lib_a).await;
    let _ = emby_db::repo::libraries::delete(&pool, lib_b).await;
    let _ = emby_db::repo::users::delete(&pool, user_all).await;
    let _ = emby_db::repo::users::delete(&pool, user_b_only).await;
}

/// Regression Suite 3 (#2, #3, #5, #19, #20a):
/// - Incoming NFO `{Tmdb: 222, Imdb: shared}` does NOT bind onto existing `{Tmdb: 111, Imdb: shared}`.
/// - `attach_version_to_existing_entity` returns `TargetChanged` without mutating DB if target reset/missing.
/// - Manual Identify (`read_local_metadata=false, replace_metadata=true`) + subsequent normal refresh
///   never reverts a movie back to an old folder `[tmdbid-111]` tag.
/// - Misplaced `Bruce.Almighty.2003.1080p.mkv` in `Evan Almighty (2007) [tmdbid-2698]/` does NOT inherit 2698.
/// - Manual normal refresh (`reuse_existing_canonical = false`) re-applies edited local NFO.
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn scraper_safety_conflict_guard_manual_identify_misplaced_movie_and_nfo_refresh() {
    let pool = test_pool().await;
    let suffix = Uuid::new_v4().simple().to_string();
    let cache_dir = tempfile::tempdir().unwrap();
    let media_dir = tempfile::tempdir().unwrap();
    let (poster_url, server_handle) = spawn_tiny_png_server().await;

    let tmdb_111 = random_numeric_id(21);
    let tmdb_222 = random_numeric_id(22);
    let tmdb_evan = random_numeric_id(23);
    let tmdb_bruce = random_numeric_id(24);
    let shared_imdb = format!("tt{}", random_numeric_id(25));

    let provider = Arc::new(CountingMockTmdb {
        search_calls: AtomicUsize::new(0),
        metadata_calls: AtomicUsize::new(0),
        image_calls: AtomicUsize::new(0),
        poster_url,
        metadata_delay: Duration::ZERO,
        search_map: HashMap::from([("bruce almighty".into(), tmdb_bruce.clone())]),
    });
    let sources = vec![ScrapeSource {
        name: "TheMovieDb",
        priority: 1,
        provider: provider.as_ref(),
    }];

    let lib_id = emby_db::repo::libraries::insert(
        &pool,
        &format!("Safety Lib {suffix}"),
        "movies",
        &json!([media_dir.path().to_string_lossy()]),
        &json!({}),
    )
    .await
    .unwrap();

    // 1. Existing complete Movie A `{Tmdb: 111, Imdb: shared}` vs incoming NFO `{Tmdb: 222, Imdb: shared}` (#2)
    let mut m_a = empty_media_insert("Movie A".into(), "Movie", lib_id);
    m_a.path = Some(format!("/movies/{suffix}/MovieA/MovieA.mkv"));
    let m_a_id = emby_db::repo::items::insert(&pool, &m_a).await.unwrap();
    let a_nfo = media_dir.path().join("MovieA.nfo");
    tokio::fs::write(
        &a_nfo,
        format!("<movie><title>Movie A</title><tmdbid>{tmdb_111}</tmdbid><imdbid>{shared_imdb}</imdbid></movie>"),
    )
    .await
    .unwrap();
    let scan_opts = ScrapeOptions {
        read_local_metadata: true,
        reuse_existing_canonical: true,
        ..Default::default()
    };
    scrape_item_full(
        &pool,
        cache_dir.path(),
        emby_metadata::scraper::ScrapeRequest {
            item_id: m_a_id,
            name: "Movie A",
            year: Some(2020),
            item_type: "Movie",
            sources: &sources,
            media_path: m_a.path.as_deref().map(Path::new),
            nfo_path: Some(&a_nfo),
            image_paths: &[],
            language: "zh-CN",
            proxy_url: None,
            options: &scan_opts,
        },
    )
    .await
    .unwrap();
    let entity_a = emby_db::repo::items::get_by_id(&pool, m_a_id)
        .await
        .unwrap()
        .unwrap()
        .entity_id;

    let mut m_b = empty_media_insert("Movie B".into(), "Movie", lib_id);
    m_b.path = Some(format!("/movies/{suffix}/MovieB/MovieB.mkv"));
    let m_b_id = emby_db::repo::items::insert(&pool, &m_b).await.unwrap();
    let b_nfo = media_dir.path().join("MovieB.nfo");
    tokio::fs::write(
        &b_nfo,
        format!("<movie><title>Movie B</title><tmdbid>{tmdb_222}</tmdbid><imdbid>{shared_imdb}</imdbid></movie>"),
    )
    .await
    .unwrap();
    let out_b = scrape_item_full(
        &pool,
        cache_dir.path(),
        emby_metadata::scraper::ScrapeRequest {
            item_id: m_b_id,
            name: "Movie B",
            year: Some(2021),
            item_type: "Movie",
            sources: &sources,
            media_path: m_b.path.as_deref().map(Path::new),
            nfo_path: Some(&b_nfo),
            image_paths: &[],
            language: "zh-CN",
            proxy_url: None,
            options: &scan_opts,
        },
    )
    .await
    .unwrap();
    assert!(matches!(out_b, ScrapeOutcome::Updated { .. }));
    let row_b = emby_db::repo::items::get_by_id(&pool, m_b_id)
        .await
        .unwrap()
        .unwrap();
    assert_ne!(
        row_b.entity_id, entity_a,
        "Conflicting Tmdb=222 with shared IMDb MUST NOT bind onto Tmdb=111"
    );
    assert_eq!(
        row_b.provider_ids.get("Tmdb").and_then(|v| v.as_str()),
        Some(tmdb_222.as_str())
    );

    // 2. Conditional attach returns TargetChanged without side effects when target missing/reset (#19)
    let mut orphan = empty_media_insert("Orphan".into(), "Movie", lib_id);
    orphan.path = Some(format!("/movies/{suffix}/Orphan.mkv"));
    let orphan_id = emby_db::repo::items::insert(&pool, &orphan).await.unwrap();
    let orphan_entity_before = emby_db::repo::items::get_by_id(&pool, orphan_id)
        .await
        .unwrap()
        .unwrap()
        .entity_id;
    let attach_missing = emby_db::repo::items::attach_version_to_existing_entity(
        &pool,
        orphan_id,
        999_999_999,
        &json!({ "Tmdb": tmdb_111 }),
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        attach_missing,
        emby_db::repo::items::AttachCanonicalOutcome::TargetChanged
    );
    let orphan_after = emby_db::repo::items::get_by_id(&pool, orphan_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(orphan_after.entity_id, orphan_entity_before);
    assert_eq!(orphan_after.provider_ids, json!({}));

    // 3. Manual Identify on folder with stale `[tmdbid-111]` + later normal refresh (#3)
    let mut manual_m = empty_media_insert("Film".into(), "Movie", lib_id);
    manual_m.path = Some(format!(
        "/movies/{suffix}/Film (2020) [tmdbid-{tmdb_111}]/Film.mkv"
    ));
    let manual_id = emby_db::repo::items::insert(&pool, &manual_m)
        .await
        .unwrap();
    // Simulate `apply_search_result`: store manual Tmdb=222, then scrape with read_local=false, replace=true
    emby_db::repo::items::update_metadata(
        &pool,
        manual_id,
        &emby_db::repo::items::MediaItemUpdate {
            provider_ids: Some(json!({ "Tmdb": tmdb_222 })),
            replace_provider_ids: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let identify_opts = ScrapeOptions {
        read_local_metadata: false,
        replace_metadata: true,
        reuse_existing_canonical: false,
        ..Default::default()
    };
    scrape_item_full(
        &pool,
        cache_dir.path(),
        emby_metadata::scraper::ScrapeRequest {
            item_id: manual_id,
            name: "Film",
            year: Some(2020),
            item_type: "Movie",
            sources: &sources,
            media_path: manual_m.path.as_deref().map(Path::new),
            nfo_path: None,
            image_paths: &[],
            language: "zh-CN",
            proxy_url: None,
            options: &identify_opts,
        },
    )
    .await
    .unwrap();
    let after_identify = emby_db::repo::items::get_by_id(&pool, manual_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        after_identify
            .provider_ids
            .get("Tmdb")
            .and_then(|v| v.as_str()),
        Some(tmdb_222.as_str()),
        "Manual Identify must NOT be reverted by folder [tmdbid-111]"
    );
    // Subsequent normal refresh (`read_local_metadata=true, replace_metadata=false`) also preserves 222!
    let normal_refresh_opts = ScrapeOptions {
        read_local_metadata: true,
        replace_metadata: false,
        reuse_existing_canonical: false,
        ..Default::default()
    };
    scrape_item_full(
        &pool,
        cache_dir.path(),
        emby_metadata::scraper::ScrapeRequest {
            item_id: manual_id,
            name: "Film",
            year: Some(2020),
            item_type: "Movie",
            sources: &sources,
            media_path: manual_m.path.as_deref().map(Path::new),
            nfo_path: None,
            image_paths: &[],
            language: "zh-CN",
            proxy_url: None,
            options: &normal_refresh_opts,
        },
    )
    .await
    .unwrap();
    let after_refresh = emby_db::repo::items::get_by_id(&pool, manual_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        after_refresh
            .provider_ids
            .get("Tmdb")
            .and_then(|v| v.as_str()),
        Some(tmdb_222.as_str()),
        "Subsequent normal refresh must preserve manually identified Tmdb=222 over folder [tmdbid-111]"
    );

    // 4. Misplaced `Bruce.Almighty.2003.1080p.mkv` in `Evan Almighty (2007) [tmdbid-...]` (#5)
    let mut evan = empty_media_insert("Evan Almighty".into(), "Movie", lib_id);
    evan.path = Some(format!(
        "/movies/{suffix}/Evan Almighty (2007) [tmdbid-{tmdb_evan}]/Evan.Almighty.2007.1080p.mkv"
    ));
    let evan_id = emby_db::repo::items::insert(&pool, &evan).await.unwrap();
    scrape_item_full(
        &pool,
        cache_dir.path(),
        emby_metadata::scraper::ScrapeRequest {
            item_id: evan_id,
            name: "Evan Almighty",
            year: Some(2007),
            item_type: "Movie",
            sources: &sources,
            media_path: evan.path.as_deref().map(Path::new),
            nfo_path: None,
            image_paths: &[],
            language: "zh-CN",
            proxy_url: None,
            options: &scan_opts,
        },
    )
    .await
    .unwrap();
    let evan_entity = emby_db::repo::items::get_by_id(&pool, evan_id)
        .await
        .unwrap()
        .unwrap()
        .entity_id;

    let mut bruce = empty_media_insert("Bruce Almighty".into(), "Movie", lib_id);
    bruce.path = Some(format!(
        "/movies/{suffix}/Evan Almighty (2007) [tmdbid-{tmdb_evan}]/Bruce.Almighty.2003.1080p.mkv"
    ));
    let bruce_id = emby_db::repo::items::insert(&pool, &bruce).await.unwrap();
    let bruce_out = scrape_item_full(
        &pool,
        cache_dir.path(),
        emby_metadata::scraper::ScrapeRequest {
            item_id: bruce_id,
            name: "Bruce Almighty",
            year: Some(2003),
            item_type: "Movie",
            sources: &sources,
            media_path: bruce.path.as_deref().map(Path::new),
            nfo_path: None,
            image_paths: &[],
            language: "zh-CN",
            proxy_url: None,
            options: &scan_opts,
        },
    )
    .await
    .unwrap();
    assert!(matches!(bruce_out, ScrapeOutcome::Updated { .. }));
    let bruce_row = emby_db::repo::items::get_by_id(&pool, bruce_id)
        .await
        .unwrap()
        .unwrap();
    assert_ne!(bruce_row.entity_id, evan_entity);
    assert_eq!(
        bruce_row.provider_ids.get("Tmdb").and_then(|v| v.as_str()),
        Some(tmdb_bruce.as_str()),
        "Misplaced Bruce Almighty must NOT inherit Evan Almighty's folder [tmdbid]"
    );

    // 5. Manual normal refresh (`reuse_existing_canonical = false`) re-applies edited NFO (#20a)
    tokio::fs::write(
        &a_nfo,
        format!("<movie><title>Edited Custom Title</title><tmdbid>{tmdb_111}</tmdbid></movie>"),
    )
    .await
    .unwrap();
    let nfo_refresh_out = scrape_item_full(
        &pool,
        cache_dir.path(),
        emby_metadata::scraper::ScrapeRequest {
            item_id: m_a_id,
            name: "Movie A",
            year: Some(2020),
            item_type: "Movie",
            sources: &sources,
            media_path: m_a.path.as_deref().map(Path::new),
            nfo_path: Some(&a_nfo),
            image_paths: &[],
            language: "zh-CN",
            proxy_url: None,
            options: &normal_refresh_opts,
        },
    )
    .await
    .unwrap();
    assert!(matches!(nfo_refresh_out, ScrapeOutcome::Updated { .. }));
    let edited_row = emby_db::repo::items::get_by_id(&pool, m_a_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        edited_row.name, "Edited Custom Title",
        "Manual normal refresh must apply edited local NFO instead of skipping as ReusedExisting"
    );

    server_handle.abort();
    let _ = emby_db::repo::libraries::delete(&pool, lib_id).await;
}

/// Regression Suite 4 (#6):
/// Renaming one version of a shared multi-version Episode from S01E01 to S01E02
/// via `update_tv_episode_structure` detaches ONLY that version onto its own
/// entity and key, leaving the sibling version on S01E01 with its watch state untouched.
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn multi_version_episode_rename_detaches_only_renamed_version() {
    let pool = test_pool().await;
    let suffix = Uuid::new_v4().simple().to_string();
    let series_tmdb = random_numeric_id(15);

    let user_id = emby_db::repo::users::insert(
        &pool,
        &format!("ep-detach-user-{suffix}"),
        "",
        &json!({ "IsAdministrator": false, "EnableAllFolders": true }),
        &json!({}),
    )
    .await
    .unwrap();
    let lib_id = emby_db::repo::libraries::insert(
        &pool,
        &format!("Ep Detach Lib {suffix}"),
        "tvshows",
        &json!(["/tmp/ep-detach"]),
        &json!({}),
    )
    .await
    .unwrap();

    let mut ser = empty_media_insert("Show".into(), "Series", lib_id);
    ser.is_folder = true;
    ser.is_synthetic = true;
    ser.provider_ids = json!({ "Tmdb": series_tmdb });
    let ser_id = emby_db::repo::items::insert(&pool, &ser).await.unwrap();

    let mut sea = empty_media_insert("Season 1".into(), "Season", lib_id);
    sea.is_folder = true;
    sea.is_synthetic = true;
    sea.parent_id = Some(ser_id);
    sea.series_id = Some(ser_id);
    sea.index_number = Some(1);
    let sea_id = emby_db::repo::items::insert(&pool, &sea).await.unwrap();

    let mut v1 = empty_media_insert("S01E01 1080p".into(), "Episode", lib_id);
    v1.parent_id = Some(sea_id);
    v1.series_id = Some(ser_id);
    v1.season_id = Some(sea_id);
    v1.parent_index_number = Some(1);
    v1.index_number = Some(1);
    v1.path = Some(format!("/tmp/ep-detach/{suffix}/S01E01.1080p.mkv"));
    let v1_id = emby_db::repo::items::insert(&pool, &v1).await.unwrap();

    let mut v2 = empty_media_insert("S01E01 2160p".into(), "Episode", lib_id);
    v2.parent_id = Some(sea_id);
    v2.series_id = Some(ser_id);
    v2.season_id = Some(sea_id);
    v2.parent_index_number = Some(1);
    v2.index_number = Some(1);
    v2.path = Some(format!("/tmp/ep-detach/{suffix}/S01E01.2160p.mkv"));
    let v2_id = emby_db::repo::items::insert(&pool, &v2).await.unwrap();

    // Share one Episode entity between v1 and v2, and mark S01E01 watched
    emby_db::repo::items::merge_versions_into_primary(&pool, v1_id, &[v2_id])
        .await
        .unwrap();
    emby_db::repo::playstate::mark_played(&pool, user_id, v1_id, Utc::now())
        .await
        .unwrap();

    // Online rename discovers v2 is actually S01E02 -> update_tv_episode_structure on v2 ONLY
    emby_db::repo::items::update_tv_episode_structure(
        &pool,
        v2_id,
        sea_id,
        ser_id,
        sea_id,
        Some(2),
        Some(1),
        &json!({ "SeriesName": "Show", "SeasonName": "Season 1" }),
    )
    .await
    .unwrap();

    let v1_after = emby_db::repo::items::get_by_id(&pool, v1_id)
        .await
        .unwrap()
        .unwrap();
    let v2_after = emby_db::repo::items::get_by_id(&pool, v2_id)
        .await
        .unwrap()
        .unwrap();
    assert_ne!(
        v1_after.entity_id, v2_after.entity_id,
        "Renaming one version to S01E02 must detach it into its own entity"
    );
    assert_eq!(v1_after.index_number, Some(1));
    assert_eq!(v2_after.index_number, Some(2));
    assert!(
        emby_db::repo::playstate::get(&pool, user_id, v1_id)
            .await
            .unwrap()
            .is_some_and(|ud| ud.played),
        "Sibling v1 must remain S01E01 with its watched state untouched"
    );
    assert!(
        emby_db::repo::playstate::get(&pool, user_id, v2_id)
            .await
            .unwrap()
            .is_none(),
        "Detached v2 now on S01E02 must NOT inherit S01E01's watched state"
    );

    let _ = emby_db::repo::libraries::delete(&pool, lib_id).await;
    let _ = emby_db::repo::users::delete(&pool, user_id).await;
}

/// Regression Suite 5 (#7, #8, #10, #16):
/// Real multi-connection PostgreSQL concurrency tests proving:
/// - #7: `collections::upsert_imported` + `items::update_metadata` never deadlock.
/// - #8: `playstate::set_favorite` + `attach_version_to_existing_entity` never loses favorites.
/// - #10: Concurrent cross-library enrichment onto the same brand-new TMDB key fuses user state.
/// - #16: Concurrent Series TMDB update + Episode insert never leaves Episode on stale key.
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn concurrent_pg_transactions_are_deadlock_free_and_race_safe() {
    let pool = test_pool_with_size(12).await;
    let suffix = Uuid::new_v4().simple().to_string();

    let user_id = emby_db::repo::users::insert(
        &pool,
        &format!("conc-user-{suffix}"),
        "",
        &json!({ "IsAdministrator": false, "EnableAllFolders": true }),
        &json!({}),
    )
    .await
    .unwrap();
    let lib_a = emby_db::repo::libraries::insert(
        &pool,
        &format!("Conc Lib A {suffix}"),
        "movies",
        &json!(["/tmp/conc-a"]),
        &json!({}),
    )
    .await
    .unwrap();
    let lib_b = emby_db::repo::libraries::insert(
        &pool,
        &format!("Conc Lib B {suffix}"),
        "movies",
        &json!(["/tmp/conc-b"]),
        &json!({}),
    )
    .await
    .unwrap();

    // ── #7: Concurrent `collections::upsert_imported` vs `items::update_metadata` (15 rounds)
    for round in 0..15 {
        let imdb_id = format!("tt{}", random_numeric_id(70 + round));
        let tmdb_id = random_numeric_id(70 + round);
        let mut m = empty_media_insert(format!("Conc Col {round}"), "Movie", lib_a);
        m.path = Some(format!("/tmp/conc-a/{suffix}/col-{round}.mkv"));
        m.provider_ids = json!({ "Imdb": imdb_id });
        let m_id = emby_db::repo::items::insert(&pool, &m).await.unwrap();

        let ext_col_id = format!("conc-col-{suffix}-{round}");
        let initial_refs = [emby_db::repo::user_data_key::ResolvedMediaRef::local(m_id)];
        let col_id = emby_db::repo::collections::upsert_imported_with_refs(
            &pool,
            "conc-test-server",
            &ext_col_id,
            &format!("Imported {round}"),
            None,
            &json!({}),
            false,
            &initial_refs,
            true,
        )
        .await
        .unwrap()
        .id();

        let updated_col_name = format!("Imported {round} Updated");
        let empty_provider_ids = json!({});
        let col_member_refs = [emby_db::repo::user_data_key::ResolvedMediaRef::local(m_id)];
        let meta_update = emby_db::repo::items::MediaItemUpdate {
            provider_ids: Some(json!({ "Tmdb": tmdb_id, "Imdb": imdb_id })),
            ..Default::default()
        };
        let (res_col, res_meta) = tokio::join!(
            emby_db::repo::collections::upsert_imported_with_refs(
                &pool,
                "conc-test-server",
                &ext_col_id,
                &updated_col_name,
                None,
                &empty_provider_ids,
                false,
                &col_member_refs,
                true,
            ),
            emby_db::repo::items::update_metadata(&pool, m_id, &meta_update),
        );
        res_col.expect("upsert_imported must not deadlock against update_metadata");
        res_meta.expect("update_metadata must not deadlock against upsert_imported");

        assert_eq!(
            emby_db::repo::collections::get_item_ids(&pool, col_id)
                .await
                .unwrap(),
            vec![m_id]
        );
        let _ = emby_db::repo::collections::delete(&pool, col_id).await;
    }

    // ── #8: Concurrent `playstate::set_favorite` vs `attach_version_to_existing_entity` (15 rounds)
    for round in 0..15 {
        let tmdb_id = random_numeric_id(80 + round);
        let mut canon = empty_media_insert(format!("Canon {round}"), "Movie", lib_a);
        canon.path = Some(format!("/tmp/conc-a/{suffix}/canon-{round}.mkv"));
        let canon_id = emby_db::repo::items::insert(&pool, &canon).await.unwrap();
        emby_db::repo::items::update_metadata(
            &pool,
            canon_id,
            &emby_db::repo::items::MediaItemUpdate {
                provider_ids: Some(json!({ "Tmdb": tmdb_id })),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let canon_entity = emby_db::repo::items::get_by_id(&pool, canon_id)
            .await
            .unwrap()
            .unwrap()
            .entity_id;

        let mut prov = empty_media_insert(format!("Prov {round}"), "Movie", lib_a);
        prov.path = Some(format!("/tmp/conc-a/{suffix}/prov-{round}.mkv"));
        let prov_id = emby_db::repo::items::insert(&pool, &prov).await.unwrap();

        let attach_provider_ids = json!({ "Tmdb": tmdb_id });
        let (res_fav, res_attach) = tokio::join!(
            emby_db::repo::playstate::set_favorite(&pool, user_id, prov_id, true),
            emby_db::repo::items::attach_version_to_existing_entity(
                &pool,
                prov_id,
                canon_entity,
                &attach_provider_ids,
                None,
            ),
        );
        res_fav.expect("set_favorite must succeed without deadlock");
        assert!(matches!(
            res_attach.expect("attach must succeed"),
            emby_db::repo::items::AttachCanonicalOutcome::Attached(_)
        ));
        let ud = emby_db::repo::playstate::get(&pool, user_id, prov_id)
            .await
            .unwrap()
            .expect("Favorite must NEVER be silently lost during provisional->canonical attach");
        assert!(ud.is_favorite);
    }

    // ── #10: Concurrent cross-library enrichment onto the same brand-new TMDB key (10 rounds)
    for round in 0..10 {
        let shared_tmdb = random_numeric_id(90 + round);
        let mut ma = empty_media_insert(format!("Cross A {round}"), "Movie", lib_a);
        ma.path = Some(format!("/tmp/conc-a/{suffix}/cross-{round}.mkv"));
        let ma_id = emby_db::repo::items::insert(&pool, &ma).await.unwrap();
        emby_db::repo::playstate::set_favorite(&pool, user_id, ma_id, true)
            .await
            .unwrap();

        let mut mb = empty_media_insert(format!("Cross B {round}"), "Movie", lib_b);
        mb.path = Some(format!("/tmp/conc-b/{suffix}/cross-{round}.mkv"));
        mb.run_time_ticks = Some(80_000_000_000);
        let mb_id = emby_db::repo::items::insert(&pool, &mb).await.unwrap();
        emby_db::repo::playstate::record_playback_progress(
            &pool,
            user_id,
            mb_id,
            12_345_000_000,
            Some(80_000_000_000),
            None,
            Utc::now() + chrono::Duration::seconds(5),
        )
        .await
        .unwrap();

        let enrich_update = emby_db::repo::items::MediaItemUpdate {
            provider_ids: Some(json!({ "Tmdb": shared_tmdb })),
            ..Default::default()
        };
        let (ra, rb) = tokio::join!(
            emby_db::repo::items::update_metadata(&pool, ma_id, &enrich_update),
            emby_db::repo::items::update_metadata(&pool, mb_id, &enrich_update),
        );
        ra.expect("Lib A enrich must succeed");
        rb.expect("Lib B enrich must succeed");

        let fused = emby_db::repo::playstate::get(&pool, user_id, ma_id)
            .await
            .unwrap()
            .expect("Fused target state must exist");
        assert!(
            fused.is_favorite,
            "Concurrent ON CONFLICT must fuse favorite from Lib A (not overwrite)"
        );
        assert_eq!(
            fused.playback_position_ticks, 12_345_000_000,
            "Concurrent ON CONFLICT must fuse playback position from Lib B (not overwrite)"
        );
    }

    // ── #16: Concurrent Series TMDB update vs new Episode insert (15 rounds)
    for round in 0..15 {
        let series_tmdb = random_numeric_id(10 + round);
        let mut ser = empty_media_insert(format!("Conc Show {round}"), "Series", lib_a);
        ser.is_folder = true;
        ser.is_synthetic = true;
        let ser_id = emby_db::repo::items::insert(&pool, &ser).await.unwrap();

        let mut sea = empty_media_insert("Season 1".into(), "Season", lib_a);
        sea.is_folder = true;
        sea.is_synthetic = true;
        sea.parent_id = Some(ser_id);
        sea.series_id = Some(ser_id);
        sea.index_number = Some(1);
        let sea_id = emby_db::repo::items::insert(&pool, &sea).await.unwrap();

        let mut ep = empty_media_insert("S01E01".into(), "Episode", lib_a);
        ep.parent_id = Some(sea_id);
        ep.series_id = Some(ser_id);
        ep.season_id = Some(sea_id);
        ep.parent_index_number = Some(1);
        ep.index_number = Some(1);
        ep.path = Some(format!("/tmp/conc-a/{suffix}/show-{round}/S01E01.mkv"));

        let series_update = emby_db::repo::items::MediaItemUpdate {
            provider_ids: Some(json!({ "Tmdb": series_tmdb })),
            ..Default::default()
        };
        let (res_series, res_ep) = tokio::join!(
            emby_db::repo::items::update_metadata(&pool, ser_id, &series_update),
            emby_db::repo::items::insert(&pool, &ep),
        );
        res_series.expect("Series metadata update must succeed");
        let ep_id = res_ep.expect("Episode insert must succeed");

        let ep_key: String = sqlx::query_scalar(
            r#"SELECT e.user_data_key
                 FROM media_versions v
                 JOIN media_entities e ON e.id = v.entity_id
                WHERE v.id = $1"#,
        )
        .bind(ep_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            ep_key,
            format!("episode:tmdb:{series_tmdb}:s1:e1"),
            "Episode inserted concurrently with parent Series TMDB update must NEVER stay on stale key"
        );
    }

    let _ = emby_db::repo::libraries::delete(&pool, lib_a).await;
    let _ = emby_db::repo::libraries::delete(&pool, lib_b).await;
    let _ = emby_db::repo::users::delete(&pool, user_id).await;
}

/// Round-2 Regression Suite A (P1-1, P1-2, P1-3, P1-4, P1-5, P1-6, P2-1, P2-3):
/// 1. Entity A with trusted IMDb state absorbed into existing TMDB Entity B -> all state visible on B.
/// 2. Manually identified Movie (`222`) in stale `[tmdbid-111]` folder re-scanned with
///    `reuse_existing_canonical = true` while complete `111` exists -> stays `222`.
/// 3. Series direct provider lookup excludes candidate with conflicting stronger provider ID.
/// 4. Manual Identify (`replace_provider_ids = true`) redirecting onto an existing LOCKED (and unlocked)
///    entity preserves target's full JSON, normalized provider bindings, metadata, and key.
/// 5. Atomic `reset_series_hierarchy_provider_identities` clears multi-presentation Episode in place
///    without splitting presentations or leaving stale provider bindings.
/// 6. Single-version scraped S01E01 renamed to S01E02 clears old E01 provider identity & returns
///    `EpisodeStructureUpdate::IdentityReset`, keeping a newly added E01 isolated.
/// 7. Two unscraped Episode entities sharing the same logical `user_data_key` collapse to 1 item
///    in `get_episode_ids_by_series` / `get_episode_ids_by_seasons` (P2-1).
/// 8. `users::insert_with_playstate_copy` preserves `playback_position_updated_at` (P2-3).
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn round2_identity_absorption_protection_series_reset_and_single_episode_rename() {
    let pool = test_pool().await;
    let suffix = Uuid::new_v4().simple().to_string();
    let cache_dir = tempfile::tempdir().unwrap();
    let media_dir = tempfile::tempdir().unwrap();
    let (poster_url, server_handle) = spawn_tiny_png_server().await;

    let user_id = emby_db::repo::users::insert(
        &pool,
        &format!("r2-ident-user-{suffix}"),
        "",
        &json!({ "IsAdministrator": false, "EnableAllFolders": true }),
        &json!({}),
    )
    .await
    .unwrap();
    let lib_movies = emby_db::repo::libraries::insert(
        &pool,
        &format!("R2 Movies {suffix}"),
        "movies",
        &json!([media_dir.path().to_string_lossy()]),
        &json!({}),
    )
    .await
    .unwrap();
    let lib_tv = emby_db::repo::libraries::insert(
        &pool,
        &format!("R2 TV {suffix}"),
        "tvshows",
        &json!([media_dir.path().to_string_lossy()]),
        &json!({}),
    )
    .await
    .unwrap();

    // ── 1. P1-1: IMDb-only Entity A (with progress, fav, collection, playlist) absorbed into TMDB Entity B
    let tmdb_absorb = random_numeric_id(301);
    let imdb_absorb = format!("tt{}", random_numeric_id(301));
    let mut ent_a = empty_media_insert("Absorb A".into(), "Movie", lib_movies);
    ent_a.path = Some(format!("/movies/{suffix}/absorb-a.mkv"));
    ent_a.run_time_ticks = Some(80_000_000_000);
    let a_id = emby_db::repo::items::insert(&pool, &ent_a).await.unwrap();
    emby_db::repo::items::update_metadata(
        &pool,
        a_id,
        &emby_db::repo::items::MediaItemUpdate {
            provider_ids: Some(json!({ "Imdb": imdb_absorb })),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    emby_db::repo::playstate::record_playback_progress(
        &pool,
        user_id,
        a_id,
        24_000_000_000,
        Some(80_000_000_000),
        None,
        Utc::now(),
    )
    .await
    .unwrap();
    emby_db::repo::playstate::set_favorite(&pool, user_id, a_id, true)
        .await
        .unwrap();
    let absorb_col = emby_db::repo::collections::insert_with_items(
        &pool,
        &format!("Absorb Col {suffix}"),
        None,
        &[a_id],
        false,
    )
    .await
    .unwrap();
    let (absorb_pl, _) = emby_db::repo::playlists::insert_with_items(
        &pool,
        &format!("Absorb Pl {suffix}"),
        user_id,
        Some("Video"),
        &[a_id],
    )
    .await
    .unwrap();

    let mut ent_b = empty_media_insert("Absorb B".into(), "Movie", lib_movies);
    ent_b.path = Some(format!("/movies/{suffix}/absorb-b.mkv"));
    let b_id = emby_db::repo::items::insert(&pool, &ent_b).await.unwrap();
    emby_db::repo::items::update_metadata(
        &pool,
        b_id,
        &emby_db::repo::items::MediaItemUpdate {
            provider_ids: Some(json!({ "Tmdb": tmdb_absorb })),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    // Enrich A with `{Tmdb, Imdb}` -> A absorbs into B; ALL IMDb state must appear on B!
    emby_db::repo::items::update_metadata(
        &pool,
        a_id,
        &emby_db::repo::items::MediaItemUpdate {
            provider_ids: Some(json!({ "Tmdb": tmdb_absorb, "Imdb": imdb_absorb })),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let ud_b = emby_db::repo::playstate::get(&pool, user_id, b_id)
        .await
        .unwrap()
        .expect("Absorbed IMDb entity state must migrate onto existing TMDB target B");
    assert_eq!(ud_b.playback_position_ticks, 24_000_000_000);
    assert!(ud_b.is_favorite);
    assert!(
        !emby_db::repo::collections::get_item_ids(&pool, absorb_col)
            .await
            .unwrap()
            .is_empty(),
        "Collection membership must survive IMDb entity absorption into TMDB target"
    );
    assert_eq!(
        emby_db::repo::playlists::get_visible_item_count(
            &pool,
            absorb_pl,
            &[lib_movies],
            None,
            None,
            false
        )
        .await
        .unwrap(),
        1,
        "Playlist entry must survive IMDb entity absorption into TMDB target"
    );

    // ── 2. P1-2: Manually identified `222` in folder `[tmdbid-111]` survives scanner reuse (`reuse_existing_canonical = true`)
    let tmdb_111 = random_numeric_id(302);
    let tmdb_222 = random_numeric_id(303);
    let provider = Arc::new(CountingMockTmdb {
        search_calls: AtomicUsize::new(0),
        metadata_calls: AtomicUsize::new(0),
        image_calls: AtomicUsize::new(0),
        poster_url,
        metadata_delay: Duration::ZERO,
        search_map: HashMap::new(),
    });
    let sources = vec![ScrapeSource {
        name: "TheMovieDb",
        priority: 1,
        provider: provider.as_ref(),
    }];
    let scan_reuse_opts = ScrapeOptions {
        read_local_metadata: true,
        reuse_existing_canonical: true,
        ..Default::default()
    };

    // Complete canonical entity for `111` already exists in the same library!
    let mut existing_111 = empty_media_insert("Real 111".into(), "Movie", lib_movies);
    existing_111.path = Some(format!(
        "/movies/{suffix}/Real 111 (2020) [tmdbid-{tmdb_111}]/Real 111.mkv"
    ));
    let id_111 = emby_db::repo::items::insert(&pool, &existing_111)
        .await
        .unwrap();
    scrape_item_full(
        &pool,
        cache_dir.path(),
        emby_metadata::scraper::ScrapeRequest {
            item_id: id_111,
            name: "Real 111",
            year: Some(2020),
            item_type: "Movie",
            sources: &sources,
            media_path: existing_111.path.as_deref().map(Path::new),
            nfo_path: None,
            image_paths: &[],
            language: "zh-CN",
            proxy_url: None,
            options: &scan_reuse_opts,
        },
    )
    .await
    .unwrap();
    let entity_111 = emby_db::repo::items::get_by_id(&pool, id_111)
        .await
        .unwrap()
        .unwrap()
        .entity_id;

    // Movie in stale `[tmdbid-111]` folder manually identified as `222` (not yet having poster, so scanner re-enqueues!)
    let mut manual_222 = empty_media_insert("Manual 222".into(), "Movie", lib_movies);
    manual_222.path = Some(format!(
        "/movies/{suffix}/Manual 222 (2020) [tmdbid-{tmdb_111}]/Manual 222.mkv"
    ));
    let id_222 = emby_db::repo::items::insert(&pool, &manual_222)
        .await
        .unwrap();
    emby_db::repo::items::update_metadata(
        &pool,
        id_222,
        &emby_db::repo::items::MediaItemUpdate {
            provider_ids: Some(json!({ "Tmdb": tmdb_222 })),
            replace_provider_ids: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();

    // Scanner re-enqueues with `reuse_existing_canonical = true`!
    scrape_item_full(
        &pool,
        cache_dir.path(),
        emby_metadata::scraper::ScrapeRequest {
            item_id: id_222,
            name: "Manual 222",
            year: Some(2020),
            item_type: "Movie",
            sources: &sources,
            media_path: manual_222.path.as_deref().map(Path::new),
            nfo_path: None,
            image_paths: &[],
            language: "zh-CN",
            proxy_url: None,
            options: &scan_reuse_opts,
        },
    )
    .await
    .unwrap();
    let row_222 = emby_db::repo::items::get_by_id(&pool, id_222)
        .await
        .unwrap()
        .unwrap();
    assert_ne!(
        row_222.entity_id, entity_111,
        "Scanner reuse Checkpoint 1a MUST NOT revert manually identified 222 back to folder [tmdbid-111]"
    );
    assert_eq!(
        row_222.provider_ids.get("Tmdb").and_then(|v| v.as_str()),
        Some(tmdb_222.as_str())
    );

    // ── 3. P1-3: Series direct provider lookup excludes conflicting stronger provider ID
    let ser_a_tmdb = random_numeric_id(304);
    let ser_b_tmdb = random_numeric_id(305);
    let ser_shared_imdb = format!("tt{}", random_numeric_id(305));
    let mut ser_a = empty_media_insert("Series Conflict A".into(), "Series", lib_tv);
    ser_a.is_folder = true;
    ser_a.is_synthetic = true;
    let ser_a_id = emby_db::repo::items::insert(&pool, &ser_a).await.unwrap();
    emby_db::repo::items::update_metadata(
        &pool,
        ser_a_id,
        &emby_db::repo::items::MediaItemUpdate {
            provider_ids: Some(json!({ "Tmdb": ser_a_tmdb, "Imdb": ser_shared_imdb })),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let wrong_match = emby_db::repo::items::find_synthetic_series_by_provider_ids(
        &pool,
        lib_tv,
        &[
            ("tmdb".into(), ser_b_tmdb),
            ("imdb".into(), ser_shared_imdb),
        ],
    )
    .await
    .unwrap();
    assert!(
        wrong_match.is_none(),
        "find_synthetic_series_by_provider_ids must NOT match Series A via shared IMDb when incoming TMDB conflicts"
    );

    // ── 4. P1-4: Manual Identify (`replace_provider_ids = true`) onto existing LOCKED & unlocked target
    let locked_tmdb = random_numeric_id(306);
    let locked_imdb = format!("tt{}", random_numeric_id(306));
    let mut locked_b = empty_media_insert("Locked Original Title".into(), "Movie", lib_movies);
    locked_b.path = Some(format!("/movies/{suffix}/locked-b.mkv"));
    let locked_b_id = emby_db::repo::items::insert(&pool, &locked_b)
        .await
        .unwrap();
    emby_db::repo::items::update_metadata(
        &pool,
        locked_b_id,
        &emby_db::repo::items::MediaItemUpdate {
            provider_ids: Some(json!({ "Tmdb": locked_tmdb, "Imdb": locked_imdb })),
            extra_data: Some(json!({ "LockData": true })),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let locked_b_entity = emby_db::repo::items::get_by_id(&pool, locked_b_id)
        .await
        .unwrap()
        .unwrap()
        .entity_id;

    let mut source_a = empty_media_insert("Source A".into(), "Movie", lib_movies);
    source_a.path = Some(format!("/movies/{suffix}/source-a.mkv"));
    let source_a_id = emby_db::repo::items::insert(&pool, &source_a)
        .await
        .unwrap();
    emby_db::repo::items::update_metadata(
        &pool,
        source_a_id,
        &emby_db::repo::items::MediaItemUpdate {
            name: Some("Attempted Overwrite".into()),
            provider_ids: Some(json!({ "Tmdb": locked_tmdb })),
            replace_provider_ids: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let locked_b_after = emby_db::repo::items::get_by_id(&pool, locked_b_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(locked_b_after.name, "Locked Original Title");
    assert_eq!(
        locked_b_after.provider_ids,
        json!({ "Tmdb": locked_tmdb, "Imdb": locked_imdb }),
        "Redirecting manual Identify onto existing LOCKED target must preserve full JSON provider_ids"
    );
    let normalized_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM media_entity_provider_ids WHERE entity_id = $1")
            .bind(locked_b_entity)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        normalized_count, 2,
        "Normalized provider bindings on locked target must remain intact"
    );

    // ── 5. P1-5 & P2-1: Multi-presentation Episode atomic Series reset + dual-entity logical dedup
    let mp_series_tmdb = random_numeric_id(307);
    let mut mp_ser = empty_media_insert("MP Show".into(), "Series", lib_tv);
    mp_ser.is_folder = true;
    mp_ser.is_synthetic = true;
    let mp_ser_id = emby_db::repo::items::insert(&pool, &mp_ser).await.unwrap();
    emby_db::repo::items::update_metadata(
        &pool,
        mp_ser_id,
        &emby_db::repo::items::MediaItemUpdate {
            provider_ids: Some(json!({ "Tmdb": mp_series_tmdb })),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let mut mp_sea = empty_media_insert("Season 1".into(), "Season", lib_tv);
    mp_sea.is_folder = true;
    mp_sea.is_synthetic = true;
    mp_sea.parent_id = Some(mp_ser_id);
    mp_sea.series_id = Some(mp_ser_id);
    mp_sea.index_number = Some(1);
    let mp_sea_id = emby_db::repo::items::insert(&pool, &mp_sea).await.unwrap();

    // Two separate unscraped Episode entities for S01E01 (P2-1 test BEFORE merging!)
    let mut ep_p1 = empty_media_insert("S01E01 1080p".into(), "Episode", lib_tv);
    ep_p1.parent_id = Some(mp_sea_id);
    ep_p1.series_id = Some(mp_ser_id);
    ep_p1.season_id = Some(mp_sea_id);
    ep_p1.parent_index_number = Some(1);
    ep_p1.index_number = Some(1);
    ep_p1.path = Some(format!("/tv/{suffix}/mp-1080p/S01E01.mkv"));
    let ep_p1_id = emby_db::repo::items::insert(&pool, &ep_p1).await.unwrap();

    let mut ep_p2 = empty_media_insert("S01E01 4K".into(), "Episode", lib_tv);
    ep_p2.parent_id = Some(mp_sea_id);
    ep_p2.series_id = Some(mp_ser_id);
    ep_p2.season_id = Some(mp_sea_id);
    ep_p2.parent_index_number = Some(1);
    ep_p2.index_number = Some(1);
    ep_p2.path = Some(format!("/tv/{suffix}/mp-4k/S01E01.mkv"));
    let ep_p2_id = emby_db::repo::items::insert(&pool, &ep_p2).await.unwrap();

    // P2-1: Even while unscraped as 2 separate entities with the same logical user_data_key,
    // Series/Season expansion returns 1 representative version!
    assert_eq!(
        emby_db::repo::items::get_episode_ids_by_series(&pool, &[mp_ser_id])
            .await
            .unwrap()
            .get(&mp_ser_id)
            .map(Vec::len)
            .unwrap_or(0),
        1,
        "Unscraped dual-entity same logical Episode must deduplicate in get_episode_ids_by_series"
    );
    assert_eq!(
        emby_db::repo::items::get_episode_ids_by_seasons(&pool, &[mp_sea_id])
            .await
            .unwrap()
            .get(&mp_sea_id)
            .map(Vec::len)
            .unwrap_or(0),
        1,
        "Unscraped dual-entity same logical Episode must deduplicate in get_episode_ids_by_seasons"
    );

    // Scrape BOTH presentations to the same Episode TMDB ID so they share 1 entity with 2 presentations!
    let ep_tmdb = format!("{mp_series_tmdb}0101");
    for vid in [ep_p1_id, ep_p2_id] {
        emby_db::repo::items::update_metadata(
            &pool,
            vid,
            &emby_db::repo::items::MediaItemUpdate {
                provider_ids: Some(json!({ "Tmdb": ep_tmdb, "TmdbSeries": mp_series_tmdb })),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    }
    let e1_before = emby_db::repo::items::get_by_id(&pool, ep_p1_id)
        .await
        .unwrap()
        .unwrap();
    let e2_before = emby_db::repo::items::get_by_id(&pool, ep_p2_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(e1_before.entity_id, e2_before.entity_id);
    assert_ne!(e1_before.presentation_id, e2_before.presentation_id);

    // P1-5: Atomic Series manual identification clears multi-presentation E01 in place WITHOUT splitting P1/P2!
    let mp_series_new_tmdb = format!("{mp_series_tmdb}9");
    let (canonical_ser_id, unlocked_reps) = emby_db::repo::items::apply_manual_identification(
        &pool,
        mp_ser_id,
        &json!({ "Tmdb": mp_series_new_tmdb }),
    )
    .await
    .unwrap()
    .expect("Unlocked Series must re-identify atomically");
    assert_eq!(canonical_ser_id, mp_ser_id);
    assert_eq!(unlocked_reps.len(), 2); // Season 1 + Episode 1
    let e1_after = emby_db::repo::items::get_by_id(&pool, ep_p1_id)
        .await
        .unwrap()
        .unwrap();
    let e2_after = emby_db::repo::items::get_by_id(&pool, ep_p2_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        e1_after.entity_id, e2_after.entity_id,
        "Multi-presentation Episode must NOT split during Series-wide Identify reset"
    );
    assert_eq!(e1_after.provider_ids, json!({}));
    assert_eq!(e2_after.provider_ids, json!({}));
    let stale_bindings: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM media_entity_provider_ids WHERE entity_id = $1")
            .bind(e1_after.entity_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        stale_bindings, 0,
        "Zero stale media_entity_provider_ids may remain on multi-presentation Episode after Series reset"
    );

    // ── 6. P1-6: Single-version scraped S01E01 renamed to S01E02 clears old E01 identity
    let single_ep_tmdb = format!("{mp_series_tmdb}9901");
    let mut single_ep = empty_media_insert("Single S01E01".into(), "Episode", lib_tv);
    single_ep.parent_id = Some(mp_sea_id);
    single_ep.series_id = Some(mp_ser_id);
    single_ep.season_id = Some(mp_sea_id);
    single_ep.parent_index_number = Some(1);
    single_ep.index_number = Some(1);
    single_ep.path = Some(format!("/tv/{suffix}/single/S01E01.mkv"));
    let single_ep_id = emby_db::repo::items::insert(&pool, &single_ep)
        .await
        .unwrap();
    emby_db::repo::items::update_metadata(
        &pool,
        single_ep_id,
        &emby_db::repo::items::MediaItemUpdate {
            provider_ids: Some(json!({ "Tmdb": single_ep_tmdb })),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let outcome = emby_db::repo::items::update_tv_episode_structure(
        &pool,
        single_ep_id,
        mp_sea_id,
        mp_ser_id,
        mp_sea_id,
        Some(2),
        Some(1),
        &json!({ "SeriesName": "MP Show", "SeasonName": "Season 1" }),
    )
    .await
    .unwrap();
    assert_eq!(
        outcome,
        emby_db::repo::items::EpisodeStructureUpdate::IdentityReset
    );
    let single_after = emby_db::repo::items::get_by_id(&pool, single_ep_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(single_after.index_number, Some(2));
    assert_eq!(
        single_after.provider_ids,
        json!({}),
        "Single-version Episode renamed from E01 to E02 must clear old E01 provider_ids"
    );
    let single_bindings: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM media_entity_provider_ids WHERE entity_id = $1")
            .bind(single_after.entity_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(single_bindings, 0);

    // ── 7. P2-3: Copying user playstate preserves `playback_position_updated_at`
    let copied_user = emby_db::repo::users::create_with_optional_playstate_copy(
        &pool,
        &format!("r2-copied-user-{suffix}"),
        "",
        &json!({ "IsAdministrator": false, "EnableAllFolders": true }),
        &json!({}),
        Some(user_id),
    )
    .await
    .unwrap()
    .id;
    let (src_ts, dst_ts): (
        Option<chrono::DateTime<Utc>>,
        Option<chrono::DateTime<Utc>>,
    ) = sqlx::query_as(
        r#"SELECT
               (SELECT playback_position_updated_at FROM user_item_data WHERE user_id = $1 AND data_key = $3),
               (SELECT playback_position_updated_at FROM user_item_data WHERE user_id = $2 AND data_key = $3)"#,
    )
    .bind(user_id)
    .bind(copied_user)
    .bind(format!("movie:tmdb:{tmdb_absorb}"))
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(src_ts.is_some());
    assert_eq!(
        src_ts, dst_ts,
        "insert_with_playstate_copy must preserve playback_position_updated_at"
    );

    server_handle.abort();
    let _ = emby_db::repo::playlists::delete(&pool, absorb_pl).await;
    let _ = emby_db::repo::collections::delete(&pool, absorb_col).await;
    let _ = emby_db::repo::libraries::delete(&pool, lib_movies).await;
    let _ = emby_db::repo::libraries::delete(&pool, lib_tv).await;
    let _ = emby_db::repo::users::delete(&pool, user_id).await;
    let _ = emby_db::repo::users::delete(&pool, copied_user).await;
}

/// Round-2 Regression Suite B (P1-7, P1-8, P1-9, P1-10a, P1-10b):
/// Deterministic barrier & multi-connection PostgreSQL concurrency tests proving:
/// - P1-7: Two libraries sharing the SAME IMDb key concurrently upgrading to TMDB migrate state EXACTLY ONCE.
/// - P1-8: Explicit transaction barrier mutating target entity from `{Tmdb: 111}` to `{Tvdb: 999}` while
///   `attach_version_to_existing_entity` waits -> returns `TargetChanged` with ZERO version move!
/// - P1-9: Multi-version Episode split (`update_tv_episode_structure`) concurrently against parent Series
///   `update_metadata` produces ZERO `40P01` deadlock!
/// - P1-10a: Cross-library `mark_played_many` (`K1 < K2`, only `K2` exists!) concurrently against
///   `update_metadata` migrating `K1` and `K2` produces ZERO deadlock!
/// - P1-10b: Concurrent `collections::add_items` & `upsert_imported` (removing member) against key migration
///   produces ZERO deadlock and ZERO resurrection of removed members!
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn round2_deterministic_barriers_and_cross_library_concurrency() {
    let pool = test_pool_with_size(16).await;
    let suffix = Uuid::new_v4().simple().to_string();

    let user_id = emby_db::repo::users::insert(
        &pool,
        &format!("r2-conc-user-{suffix}"),
        "",
        &json!({ "IsAdministrator": false, "EnableAllFolders": true }),
        &json!({}),
    )
    .await
    .unwrap();
    let lib_a = emby_db::repo::libraries::insert(
        &pool,
        &format!("R2 Conc A {suffix}"),
        "movies",
        &json!(["/tmp/r2-conc-a"]),
        &json!({}),
    )
    .await
    .unwrap();
    let lib_b = emby_db::repo::libraries::insert(
        &pool,
        &format!("R2 Conc B {suffix}"),
        "movies",
        &json!(["/tmp/r2-conc-b"]),
        &json!({}),
    )
    .await
    .unwrap();

    // ── P1-7: Two libraries sharing the SAME IMDb key concurrently upgrading to TMDB (15 rounds)
    for round in 0..15 {
        let shared_imdb = format!("tt{}", random_numeric_id(400 + round));
        let target_tmdb = random_numeric_id(400 + round);

        let mut ma = empty_media_insert(format!("Shared IMDb A {round}"), "Movie", lib_a);
        ma.path = Some(format!("/tmp/r2-conc-a/{suffix}/imdb-{round}.mkv"));
        let ma_id = emby_db::repo::items::insert(&pool, &ma).await.unwrap();
        emby_db::repo::items::update_metadata(
            &pool,
            ma_id,
            &emby_db::repo::items::MediaItemUpdate {
                provider_ids: Some(json!({ "Imdb": shared_imdb })),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let mut mb = empty_media_insert(format!("Shared IMDb B {round}"), "Movie", lib_b);
        mb.path = Some(format!("/tmp/r2-conc-b/{suffix}/imdb-{round}.mkv"));
        let mb_id = emby_db::repo::items::insert(&pool, &mb).await.unwrap();
        emby_db::repo::items::update_metadata(
            &pool,
            mb_id,
            &emby_db::repo::items::MediaItemUpdate {
                provider_ids: Some(json!({ "Imdb": shared_imdb })),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        emby_db::repo::playstate::set_favorite(&pool, user_id, ma_id, true)
            .await
            .unwrap();
        emby_db::repo::playstate::mark_played(&pool, user_id, ma_id, Utc::now())
            .await
            .unwrap();

        let upgrade = emby_db::repo::items::MediaItemUpdate {
            provider_ids: Some(json!({ "Tmdb": target_tmdb, "Imdb": shared_imdb })),
            ..Default::default()
        };
        let (ra, rb) = tokio::join!(
            emby_db::repo::items::update_metadata(&pool, ma_id, &upgrade),
            emby_db::repo::items::update_metadata(&pool, mb_id, &upgrade),
        );
        ra.expect("Lib A IMDb->TMDB upgrade must succeed");
        rb.expect("Lib B IMDb->TMDB upgrade must succeed");

        let migrated = emby_db::repo::playstate::get(&pool, user_id, ma_id)
            .await
            .unwrap()
            .expect("Shared IMDb state MUST migrate once last live reference switches to TMDB");
        assert!(migrated.played && migrated.is_favorite);
        assert_eq!(migrated.data_key, format!("movie:tmdb:{target_tmdb}"));
    }

    // ── P1-8: Explicit PostgreSQL transaction barrier mutates target `{Tmdb: 111}` -> `{Tvdb: 999}`
    // while `attach_version_to_existing_entity` is waiting on the entity lock!
    {
        let tmdb_old = random_numeric_id(420);
        let tvdb_new = random_numeric_id(421);
        let mut target = empty_media_insert("Barrier Target".into(), "Movie", lib_a);
        target.path = Some(format!("/tmp/r2-conc-a/{suffix}/barrier-target.mkv"));
        let target_id = emby_db::repo::items::insert(&pool, &target).await.unwrap();
        emby_db::repo::items::update_metadata(
            &pool,
            target_id,
            &emby_db::repo::items::MediaItemUpdate {
                provider_ids: Some(json!({ "Tmdb": tmdb_old })),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let target_entity = emby_db::repo::items::get_by_id(&pool, target_id)
            .await
            .unwrap()
            .unwrap()
            .entity_id;

        let mut incoming = empty_media_insert("Barrier Incoming".into(), "Movie", lib_a);
        incoming.path = Some(format!("/tmp/r2-conc-a/{suffix}/barrier-incoming.mkv"));
        let incoming_id = emby_db::repo::items::insert(&pool, &incoming)
            .await
            .unwrap();
        let incoming_entity_before = emby_db::repo::items::get_by_id(&pool, incoming_id)
            .await
            .unwrap()
            .unwrap()
            .entity_id;

        // Open barrier transaction locking `target_entity` (Tier 2c) BEFORE replacing its identity.
        let mut barrier_tx = pool.begin().await.unwrap();
        let barrier_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *barrier_tx)
            .await
            .unwrap();
        sqlx::query("SELECT id FROM media_entities WHERE id = $1 FOR UPDATE")
            .bind(target_entity)
            .fetch_one(&mut *barrier_tx)
            .await
            .unwrap();

        let pool_attach = pool.clone();
        let attach_handle = tokio::spawn(async move {
            emby_db::repo::items::attach_version_to_existing_entity(
                &pool_attach,
                incoming_id,
                target_entity,
                &json!({ "Tmdb": tmdb_old }),
                None,
            )
            .await
        });
        // Deterministically wait until PostgreSQL confirms the attach backend is
        // blocked on `barrier_pid` via `pg_blocking_pids(pid)`!
        wait_until_blocked_on_pid(&pool, barrier_pid).await;

        // Mutate `target_entity` inside barrier_tx from `{Tmdb: old}` to `{Tvdb: new}` and commit!
        sqlx::query("DELETE FROM media_entity_provider_ids WHERE entity_id = $1")
            .bind(target_entity)
            .execute(&mut *barrier_tx)
            .await
            .unwrap();
        sqlx::query(
            r#"INSERT INTO media_entity_provider_ids
                   (entity_id, library_id, media_type, provider, external_id)
               VALUES ($1, $2, 'Movie', 'tvdb', $3)"#,
        )
        .bind(target_entity)
        .bind(lib_a)
        .bind(&tvdb_new)
        .execute(&mut *barrier_tx)
        .await
        .unwrap();
        sqlx::query("UPDATE media_entities SET provider_ids = $2 WHERE id = $1")
            .bind(target_entity)
            .bind(json!({ "Tvdb": tvdb_new }))
            .execute(&mut *barrier_tx)
            .await
            .unwrap();
        barrier_tx.commit().await.unwrap();

        let attach_result = attach_handle.await.unwrap().unwrap();
        assert_eq!(
            attach_result,
            emby_db::repo::items::AttachCanonicalOutcome::TargetChanged,
            "Waiting attach MUST return TargetChanged after target switches to unrelated Tvdb identity"
        );
        let incoming_after = emby_db::repo::items::get_by_id(&pool, incoming_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            incoming_after.entity_id, incoming_entity_before,
            "Incoming version must NOT have moved when TargetChanged is returned"
        );
    }

    // ── P1-9: Episode split (`update_tv_episode_structure`) vs parent Series update (15 rounds)
    for round in 0..15 {
        let ser_tmdb = random_numeric_id(430 + round);
        let mut ser = empty_media_insert(format!("SplitRace Show {round}"), "Series", lib_a);
        ser.is_folder = true;
        ser.is_synthetic = true;
        let ser_id = emby_db::repo::items::insert(&pool, &ser).await.unwrap();

        let mut sea = empty_media_insert("Season 1".into(), "Season", lib_a);
        sea.is_folder = true;
        sea.is_synthetic = true;
        sea.parent_id = Some(ser_id);
        sea.series_id = Some(ser_id);
        sea.index_number = Some(1);
        let sea_id = emby_db::repo::items::insert(&pool, &sea).await.unwrap();

        let mut ep1 = empty_media_insert("S01E01 v1".into(), "Episode", lib_a);
        ep1.parent_id = Some(sea_id);
        ep1.series_id = Some(ser_id);
        ep1.season_id = Some(sea_id);
        ep1.parent_index_number = Some(1);
        ep1.index_number = Some(1);
        ep1.path = Some(format!("/tmp/r2-conc-a/{suffix}/split-{round}-v1.mkv"));
        let ep1_id = emby_db::repo::items::insert(&pool, &ep1).await.unwrap();

        let mut ep2 = empty_media_insert("S01E01 v2".into(), "Episode", lib_a);
        ep2.parent_id = Some(sea_id);
        ep2.series_id = Some(ser_id);
        ep2.season_id = Some(sea_id);
        ep2.parent_index_number = Some(1);
        ep2.index_number = Some(1);
        ep2.path = Some(format!("/tmp/r2-conc-a/{suffix}/split-{round}-v2.mkv"));
        let ep2_id = emby_db::repo::items::insert(&pool, &ep2).await.unwrap();

        emby_db::repo::items::merge_versions_into_primary(&pool, ep1_id, &[ep2_id])
            .await
            .unwrap();

        let ser_update = emby_db::repo::items::MediaItemUpdate {
            provider_ids: Some(json!({ "Tmdb": ser_tmdb })),
            ..Default::default()
        };
        let extra_patch =
            json!({ "SeriesName": format!("SplitRace Show {round}"), "SeasonName": "Season 1" });
        let (r_split, r_series) = tokio::join!(
            emby_db::repo::items::update_tv_episode_structure(
                &pool,
                ep2_id,
                sea_id,
                ser_id,
                sea_id,
                Some(2),
                Some(1),
                &extra_patch,
            ),
            emby_db::repo::items::update_metadata(&pool, ser_id, &ser_update),
        );
        r_split.expect("Episode split must NOT deadlock (40P01) against parent Series update");
        r_series.expect("Parent Series update must NOT deadlock against Episode split");
    }

    // ── P1-10a: Cross-library `mark_played_many` (K1 missing, K2 exists!) vs ONE single
    // Series transaction migrating BOTH K1 and K2 simultaneously (15 rounds)
    for round in 0..15 {
        let ser_tmdb = random_numeric_id(445 + round);
        // Lib B already has Series + E1 (K1, NO user_item_data yet) and E2 (K2, HAS user_item_data!)
        let mut ser_b = empty_media_insert(format!("BatchShow B {round}"), "Series", lib_b);
        ser_b.is_folder = true;
        ser_b.is_synthetic = true;
        let ser_b_id = emby_db::repo::items::insert(&pool, &ser_b).await.unwrap();
        emby_db::repo::items::update_metadata(
            &pool,
            ser_b_id,
            &emby_db::repo::items::MediaItemUpdate {
                provider_ids: Some(json!({ "Tmdb": ser_tmdb })),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let mut b_eps = Vec::new();
        for ep_num in 1..=2 {
            let mut ep = empty_media_insert(format!("B S01E0{ep_num}"), "Episode", lib_b);
            ep.parent_id = Some(ser_b_id);
            ep.series_id = Some(ser_b_id);
            ep.parent_index_number = Some(1);
            ep.index_number = Some(ep_num);
            ep.path = Some(format!(
                "/tmp/r2-conc-b/{suffix}/show-{round}-e{ep_num}.mkv"
            ));
            b_eps.push(emby_db::repo::items::insert(&pool, &ep).await.unwrap());
        }
        // Only K2 (`episode:tmdb:{ser_tmdb}:s1:e2`) exists in `user_item_data` (with
        // `is_favorite = false`); K1 does NOT. When Series A migrates E2's `is_favorite = true`,
        // the final assertion verifies true fusion of A's favorite into B's pre-existing row.
        emby_db::repo::playstate::update_from_user_data(
            &pool,
            user_id,
            b_eps[1],
            1_000,
            false,
            Some(1),
        )
        .await
        .unwrap();

        // Lib A has an unscraped Series with BOTH E1 and E2 having provisional user_item_data;
        // upgrading Series A to `ser_tmdb` migrates BOTH K1 and K2 inside ONE transaction!
        let mut ser_a = empty_media_insert(format!("BatchShow A {round}"), "Series", lib_a);
        ser_a.is_folder = true;
        ser_a.is_synthetic = true;
        let ser_a_id = emby_db::repo::items::insert(&pool, &ser_a).await.unwrap();
        for ep_num in 1..=2 {
            let mut ep = empty_media_insert(format!("A S01E0{ep_num}"), "Episode", lib_a);
            ep.parent_id = Some(ser_a_id);
            ep.series_id = Some(ser_a_id);
            ep.parent_index_number = Some(1);
            ep.index_number = Some(ep_num);
            ep.path = Some(format!(
                "/tmp/r2-conc-a/{suffix}/show-{round}-e{ep_num}.mkv"
            ));
            let eid = emby_db::repo::items::insert(&pool, &ep).await.unwrap();
            emby_db::repo::playstate::set_favorite(&pool, user_id, eid, true)
                .await
                .unwrap();
        }

        let upgrade_series = emby_db::repo::items::MediaItemUpdate {
            provider_ids: Some(json!({ "Tmdb": ser_tmdb })),
            ..Default::default()
        };
        let (r_batch, r_mig) = tokio::join!(
            emby_db::repo::playstate::mark_played_many(&pool, user_id, &b_eps, Utc::now()),
            emby_db::repo::items::update_metadata(&pool, ser_a_id, &upgrade_series),
        );
        r_batch.expect("Cross-library batch mark_played_many must not deadlock");
        r_mig.expect("Single-tx multi-key Series migration K1+K2 must not deadlock");

        for &ep_id in &b_eps {
            let ud = emby_db::repo::playstate::get(&pool, user_id, ep_id)
                .await
                .unwrap()
                .expect("Both K1 and K2 must have fused state");
            assert!(ud.played && ud.is_favorite);
        }
    }

    // ── P1-10b: Concurrent `collections::add_items` & `upsert_imported` vs key migration (15 rounds)
    for round in 0..15 {
        let imdb_old = format!("tt{}", random_numeric_id(460 + round));
        let tmdb_new = random_numeric_id(460 + round);
        let mut old_m = empty_media_insert(format!("ColRace Old {round}"), "Movie", lib_a);
        old_m.path = Some(format!("/tmp/r2-conc-a/{suffix}/colrace-old-{round}.mkv"));
        let old_m_id = emby_db::repo::items::insert(&pool, &old_m).await.unwrap();
        emby_db::repo::items::update_metadata(
            &pool,
            old_m_id,
            &emby_db::repo::items::MediaItemUpdate {
                provider_ids: Some(json!({ "Imdb": imdb_old })),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let mut keep_m = empty_media_insert(format!("ColRace Keep {round}"), "Movie", lib_b);
        keep_m.path = Some(format!("/tmp/r2-conc-b/{suffix}/colrace-keep-{round}.mkv"));
        let keep_m_id = emby_db::repo::items::insert(&pool, &keep_m).await.unwrap();
        emby_db::repo::items::update_metadata(
            &pool,
            keep_m_id,
            &emby_db::repo::items::MediaItemUpdate {
                provider_ids: Some(json!({ "Tmdb": random_numeric_id(480 + round) })),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let ext_id = format!("r2-colrace-{suffix}-{round}");
        let initial_refs = [
            emby_db::repo::user_data_key::ResolvedMediaRef::local(old_m_id),
            emby_db::repo::user_data_key::ResolvedMediaRef::local(keep_m_id),
        ];
        let col_id = emby_db::repo::collections::upsert_imported_with_refs(
            &pool,
            "r2-server",
            &ext_id,
            &format!("ColRace {round}"),
            None,
            &json!({}),
            false,
            &initial_refs,
            true,
        )
        .await
        .unwrap()
        .id();

        let col_name = format!("ColRace {round}");
        let empty_pids = json!({});
        let keep_only_refs = [emby_db::repo::user_data_key::ResolvedMediaRef::local(
            keep_m_id,
        )];
        let add_keep = [keep_m_id];
        let migrate_upd = emby_db::repo::items::MediaItemUpdate {
            provider_ids: Some(json!({ "Tmdb": tmdb_new, "Imdb": imdb_old })),
            ..Default::default()
        };
        let (r_imp, r_add, r_mig) = tokio::join!(
            emby_db::repo::collections::upsert_imported_with_refs(
                &pool,
                "r2-server",
                &ext_id,
                &col_name,
                None,
                &empty_pids,
                false,
                &keep_only_refs,
                true,
            ),
            emby_db::repo::collections::add_items(&pool, col_id, &add_keep),
            emby_db::repo::items::update_metadata(&pool, old_m_id, &migrate_upd),
        );
        r_imp.expect("upsert_imported must not deadlock");
        r_add.expect("add_items must not deadlock");
        r_mig.expect("key migration must not deadlock");

        let members = emby_db::repo::collections::get_item_ids(&pool, col_id)
            .await
            .unwrap();
        assert_eq!(
            members,
            vec![keep_m_id],
            "Removed old member must NEVER resurrect during concurrent upsert_imported + key migration"
        );
        let _ = emby_db::repo::collections::delete(&pool, col_id).await;
    }

    let _ = emby_db::repo::libraries::delete(&pool, lib_a).await;
    let _ = emby_db::repo::libraries::delete(&pool, lib_b).await;
    let _ = emby_db::repo::users::delete(&pool, user_id).await;
}

/// Round-2 Regression Suite C (P2-2):
/// Calls the REAL HTTP route `POST /Playlists/{id}/Items/{entryId}/Move/1` via `TestApp`
/// on `[Visible A, Offline X, Visible B]` and verifies that persisted order becomes
/// `[Visible B, Offline X, Visible A]` (hidden middle slot stays pinned!).
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn http_playlist_move_pins_middle_offline_slot() {
    let app = crate::common::TestApp::spawn().await;
    let pool = test_pool().await;
    let suffix = Uuid::new_v4().simple().to_string();

    let username = format!("pl-move-http-{suffix}");
    let user_id = emby_db::repo::users::insert(
        &pool,
        &username,
        "",
        &json!({ "IsAdministrator": true, "EnableAllFolders": true }),
        &json!({}),
    )
    .await
    .unwrap();
    let token = format!("tok-pl-move-{suffix}");
    let session_id = format!("sess-pl-move-{suffix}");
    emby_db::repo::sessions::upsert_with_access_token(
        &pool,
        &session_id,
        Some(user_id),
        "test-dev",
        Some("TestDevice"),
        Some("TestClient"),
        Some("1.0"),
        Some("1.0"),
        Some("127.0.0.1"),
        &json!({}),
        &token,
    )
    .await
    .unwrap();
    let lib_id = emby_db::repo::libraries::insert(
        &pool,
        &format!("HTTP Pl Lib {suffix}"),
        "movies",
        &json!(["/tmp/http-pl"]),
        &json!({}),
    )
    .await
    .unwrap();

    let mut ids = Vec::new();
    for (idx, label) in ["Visible A", "Offline X", "Visible B"].iter().enumerate() {
        let mut m = empty_media_insert((*label).into(), "Movie", lib_id);
        m.path = Some(format!("/tmp/http-pl/{suffix}/m-{idx}.mkv"));
        m.provider_ids = json!({ "Tmdb": random_numeric_id(500 + idx as u32) });
        ids.push(emby_db::repo::items::insert(&pool, &m).await.unwrap());
    }

    let (pl_id, _) = emby_db::repo::playlists::insert_with_items(
        &pool,
        &format!("HTTP Move Pl {suffix}"),
        user_id,
        Some("Video"),
        &ids,
    )
    .await
    .unwrap();
    let before = emby_db::repo::playlists::get_items(&pool, pl_id)
        .await
        .unwrap();
    assert_eq!(before.len(), 3);
    let (entry_a, entry_x, entry_b) = (before[0].entry_id, before[1].entry_id, before[2].entry_id);

    // Take middle entry `Offline X` offline so client sees `[Visible A, Visible B]`.
    emby_db::repo::items::delete(&pool, ids[1]).await.unwrap();

    let resp = app
        .post(&format!("/Playlists/{pl_id}/Items/{entry_a}/Move/1"))
        .header(
            "X-Emby-Authorization",
            format!(
                r#"MediaBrowser Client="Test", Device="Test", DeviceId="test-dev", Version="1.0", Token="{token}""#
            ),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 204);

    let after = emby_db::repo::playlists::get_items(&pool, pl_id)
        .await
        .unwrap();
    assert_eq!(
        after.iter().map(|r| r.entry_id).collect::<Vec<_>>(),
        vec![entry_b, entry_x, entry_a],
        "HTTP Move route must produce [Visible B, Offline X, Visible A] with middle offline slot pinned"
    );

    let _ = emby_db::repo::playlists::delete(&pool, pl_id).await;
    let _ = emby_db::repo::libraries::delete(&pool, lib_id).await;
    let _ = emby_db::repo::users::delete(&pool, user_id).await;
}

/// Deterministically poll PostgreSQL `pg_stat_activity` until at least one
/// backend is blocked on `barrier_pid` via `pg_blocking_pids(pid)`.
async fn wait_until_blocked_on_pid(pool: &sqlx::PgPool, barrier_pid: i32) {
    for _ in 0..200 {
        let blocked: bool = sqlx::query_scalar(
            r#"SELECT EXISTS (
                   SELECT 1
                     FROM pg_stat_activity
                    WHERE pid <> $1
                      AND $1 = ANY(pg_blocking_pids(pid))
               )"#,
        )
        .bind(barrier_pid)
        .fetch_one(pool)
        .await
        .unwrap();
        if blocked {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("Timed out waiting for a PostgreSQL backend to block on barrier pid {barrier_pid}");
}

/// Round-3 Regression Suite (P1-A..P1-H + locked Series remote_episode_catalog protection):
/// - P1-A: Conflicting NFO (`Tmdb=111` -> `Tmdb=222`, `replace_provider_ids=false`) absorbed into B
///   MUST NOT migrate 111's state into 222, and 111's original history stays intact.
/// - P1-B: Manual Identify (`replace_provider_ids=true`) redirecting onto an UNLOCKED existing
///   IMDb-only entity B upgrades B's OWN IMDb history to TMDB without leaking source A's state.
/// - P1-C: Safe Series absorption via `attach_version_to_existing_entity` (`write_provider_bindings=false`)
///   migrates BOTH Series AND repointed Episode coordinate keys (`episode:imdb:tt100:s1:e1` -> `episode:tmdb:200:s1:e1`).
/// - P1-D: Deterministic `pg_blocking_pids()` barrier on normal `update_metadata` proves concurrent
///   target re-identification (`111` -> `222`) triggers retry and NEVER binds A onto `222`.
/// - P1-E: Deterministic `pg_blocking_pids()` barrier on `update_tv_episode_structure` proves concurrent
///   `attach_version_to_existing_entity` adding V2 while V1 is blocked triggers retry and detaches ONLY V1.
/// - P1-F: Mixed cross-library hierarchy upgrade (`Series` cascade in Lib A + coordinate-only `Episode`
///   update in Lib B sharing `episode:tmdb_id:900`) serializes on Tier 1d and migrates cleanly.
/// - P1-G: Cross-provider source priority (`[tmdbid-111]` in path vs explicit NFO `<imdbid>tt222</imdbid>`)
///   reuses Movie B (`Imdb=tt222`), NEVER Movie A (`Tmdb=111`).
/// - P1-H: Concurrent `collections::add_items` vs `collections::upsert_tmdb_collection` on existing BoxSet
///   produces ZERO deadlock.
/// - Arch 1: Manual Identify of Series A onto LOCKED Series B preserves B's `remote_episode_catalog`.
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn round3_all_p1a_through_p1h_barriers_and_catalog_protection() {
    let pool = test_pool_with_size(16).await;
    let suffix = Uuid::new_v4().simple().to_string();
    let cache_dir = tempfile::tempdir().unwrap();
    let media_dir = tempfile::tempdir().unwrap();
    let (poster_url, server_handle) = spawn_tiny_png_server().await;

    let user_id = emby_db::repo::users::insert(
        &pool,
        &format!("r3-user-{suffix}"),
        "",
        &json!({ "IsAdministrator": false, "EnableAllFolders": true }),
        &json!({}),
    )
    .await
    .unwrap();
    let lib_a = emby_db::repo::libraries::insert(
        &pool,
        &format!("R3 Lib A {suffix}"),
        "movies",
        &json!([media_dir.path().to_string_lossy()]),
        &json!({}),
    )
    .await
    .unwrap();
    let lib_b = emby_db::repo::libraries::insert(
        &pool,
        &format!("R3 Lib B {suffix}"),
        "tvshows",
        &json!([media_dir.path().to_string_lossy()]),
        &json!({}),
    )
    .await
    .unwrap();

    // ── P1-A: Conflicting NFO (`Tmdb=111` -> `Tmdb=222`, `replace_provider_ids=false`) absorbed into B
    {
        let tmdb_111 = random_numeric_id(601);
        let tmdb_222 = random_numeric_id(602);
        let mut ma = empty_media_insert("Conflict A".into(), "Movie", lib_a);
        ma.path = Some(format!("/movies/{suffix}/p1a-a.mkv"));
        let ma_id = emby_db::repo::items::insert(&pool, &ma).await.unwrap();
        emby_db::repo::items::update_metadata(
            &pool,
            ma_id,
            &emby_db::repo::items::MediaItemUpdate {
                provider_ids: Some(json!({ "Tmdb": tmdb_111 })),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        emby_db::repo::playstate::mark_played(&pool, user_id, ma_id, Utc::now())
            .await
            .unwrap();
        emby_db::repo::playstate::set_favorite(&pool, user_id, ma_id, true)
            .await
            .unwrap();

        let mut mb = empty_media_insert("Conflict B".into(), "Movie", lib_a);
        mb.path = Some(format!("/movies/{suffix}/p1a-b.mkv"));
        let mb_id = emby_db::repo::items::insert(&pool, &mb).await.unwrap();
        emby_db::repo::items::update_metadata(
            &pool,
            mb_id,
            &emby_db::repo::items::MediaItemUpdate {
                provider_ids: Some(json!({ "Tmdb": tmdb_222 })),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        // Normal metadata refresh (`replace_provider_ids = false`) with conflicting `Tmdb=222`
        emby_db::repo::items::update_metadata(
            &pool,
            ma_id,
            &emby_db::repo::items::MediaItemUpdate {
                provider_ids: Some(json!({ "Tmdb": tmdb_222 })),
                replace_provider_ids: false,
                ..Default::default()
            },
        )
        .await
        .unwrap();

        assert!(
            emby_db::repo::playstate::get(&pool, user_id, mb_id)
                .await
                .unwrap()
                .is_none(),
            "P1-A: Conflicting source 111 absorbed into 222 MUST NOT migrate 111's state onto 222"
        );
        // Re-adding real 111 confirms 111's original history is completely intact
        let mut real_111 = empty_media_insert("Real 111".into(), "Movie", lib_a);
        real_111.path = Some(format!("/movies/{suffix}/p1a-real111.mkv"));
        real_111.provider_ids = json!({ "Tmdb": tmdb_111 });
        let real_111_id = emby_db::repo::items::insert(&pool, &real_111)
            .await
            .unwrap();
        let restored_111 = emby_db::repo::playstate::get(&pool, user_id, real_111_id)
            .await
            .unwrap()
            .expect("P1-A: Original 111 state must stay intact");
        assert!(restored_111.played && restored_111.is_favorite);
    }

    // ── P1-B: Manual Identify redirecting onto UNLOCKED IMDb-only target B upgrades B's OWN state
    {
        let imdb_b = format!("tt{}", random_numeric_id(603));
        let tmdb_b = random_numeric_id(603);
        let tmdb_a_old = random_numeric_id(604);

        let mut mb = empty_media_insert("Unlocked IMDb B".into(), "Movie", lib_a);
        mb.path = Some(format!("/movies/{suffix}/p1b-b.mkv"));
        let mb_id = emby_db::repo::items::insert(&pool, &mb).await.unwrap();
        emby_db::repo::items::update_metadata(
            &pool,
            mb_id,
            &emby_db::repo::items::MediaItemUpdate {
                provider_ids: Some(json!({ "Imdb": imdb_b })),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        emby_db::repo::playstate::set_favorite(&pool, user_id, mb_id, true)
            .await
            .unwrap();

        let mut ma = empty_media_insert("Wrong A".into(), "Movie", lib_a);
        ma.path = Some(format!("/movies/{suffix}/p1b-a.mkv"));
        let ma_id = emby_db::repo::items::insert(&pool, &ma).await.unwrap();
        emby_db::repo::items::update_metadata(
            &pool,
            ma_id,
            &emby_db::repo::items::MediaItemUpdate {
                provider_ids: Some(json!({ "Tmdb": tmdb_a_old })),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        emby_db::repo::playstate::mark_played(&pool, user_id, ma_id, Utc::now())
            .await
            .unwrap();

        // Manual Identify on A with `{Tmdb: tmdb_b, Imdb: imdb_b}` (`replace_provider_ids = true`)
        emby_db::repo::items::update_metadata(
            &pool,
            ma_id,
            &emby_db::repo::items::MediaItemUpdate {
                provider_ids: Some(json!({ "Tmdb": tmdb_b, "Imdb": imdb_b })),
                replace_provider_ids: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let ud_b = emby_db::repo::playstate::get(&pool, user_id, mb_id)
            .await
            .unwrap()
            .expect("P1-B: Unlocked target B's OWN IMDb favorite must upgrade to TMDB key");
        assert_eq!(ud_b.data_key, format!("movie:tmdb:{tmdb_b}"));
        assert!(ud_b.is_favorite);
        assert!(
            !ud_b.played,
            "P1-B: Source A's played state must NOT leak onto target B"
        );
    }

    // ── P1-C: Series A (Imdb-only, S01E01 watched) absorbed into Series B (Tmdb-only) via attach
    {
        let ser_imdb = format!("tt{}", random_numeric_id(605));
        let ser_tmdb = random_numeric_id(605);

        let mut ser_a = empty_media_insert("Series IMDb A".into(), "Series", lib_b);
        ser_a.is_folder = true;
        ser_a.is_synthetic = true;
        let ser_a_id = emby_db::repo::items::insert(&pool, &ser_a).await.unwrap();
        emby_db::repo::items::update_metadata(
            &pool,
            ser_a_id,
            &emby_db::repo::items::MediaItemUpdate {
                provider_ids: Some(json!({ "Imdb": ser_imdb })),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let mut ep_a = empty_media_insert("S01E01".into(), "Episode", lib_b);
        ep_a.parent_id = Some(ser_a_id);
        ep_a.series_id = Some(ser_a_id);
        ep_a.parent_index_number = Some(1);
        ep_a.index_number = Some(1);
        ep_a.path = Some(format!("/tv/{suffix}/p1c-a/S01E01.mkv"));
        let ep_a_id = emby_db::repo::items::insert(&pool, &ep_a).await.unwrap();
        emby_db::repo::playstate::mark_played(&pool, user_id, ep_a_id, Utc::now())
            .await
            .unwrap();
        emby_db::repo::playstate::set_favorite(&pool, user_id, ser_a_id, true)
            .await
            .unwrap();

        let mut ser_b = empty_media_insert("Series TMDB B".into(), "Series", lib_b);
        ser_b.is_folder = true;
        ser_b.is_synthetic = true;
        let ser_b_id = emby_db::repo::items::insert(&pool, &ser_b).await.unwrap();
        emby_db::repo::items::update_metadata(
            &pool,
            ser_b_id,
            &emby_db::repo::items::MediaItemUpdate {
                provider_ids: Some(json!({ "Tmdb": ser_tmdb })),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let ser_b_entity = emby_db::repo::items::get_by_id(&pool, ser_b_id)
            .await
            .unwrap()
            .unwrap()
            .entity_id;

        let res = emby_db::repo::items::attach_version_to_existing_entity(
            &pool,
            ser_a_id,
            ser_b_entity,
            &json!({ "Tmdb": ser_tmdb, "Imdb": ser_imdb }),
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            res,
            emby_db::repo::items::AttachCanonicalOutcome::Attached(ser_b_id)
        );

        let ep_ud = emby_db::repo::playstate::get(&pool, user_id, ep_a_id)
            .await
            .unwrap()
            .expect("P1-C: Repointed Episode watched state must migrate to target Series TMDB key");
        assert!(ep_ud.played);
        assert_eq!(ep_ud.data_key, format!("episode:tmdb:{ser_tmdb}:s1:e1"));
        let ser_ud = emby_db::repo::playstate::get(&pool, user_id, ser_b_id)
            .await
            .unwrap()
            .expect("P1-C: Absorbed Series favorite must migrate to target Series TMDB key");
        assert!(ser_ud.is_favorite);
    }

    // ── P1-D: Real `pg_blocking_pids()` barrier on normal `update_metadata`
    {
        let tmdb_111 = random_numeric_id(606);
        let tmdb_222 = random_numeric_id(607);
        let mut target = empty_media_insert("P1D Target".into(), "Movie", lib_a);
        target.path = Some(format!("/movies/{suffix}/p1d-target.mkv"));
        let target_id = emby_db::repo::items::insert(&pool, &target).await.unwrap();
        emby_db::repo::items::update_metadata(
            &pool,
            target_id,
            &emby_db::repo::items::MediaItemUpdate {
                provider_ids: Some(json!({ "Tmdb": tmdb_111 })),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let target_entity = emby_db::repo::items::get_by_id(&pool, target_id)
            .await
            .unwrap()
            .unwrap()
            .entity_id;

        let mut incoming = empty_media_insert("P1D Incoming".into(), "Movie", lib_a);
        incoming.path = Some(format!("/movies/{suffix}/p1d-incoming.mkv"));
        let incoming_id = emby_db::repo::items::insert(&pool, &incoming)
            .await
            .unwrap();

        let mut barrier_tx = pool.begin().await.unwrap();
        let barrier_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *barrier_tx)
            .await
            .unwrap();
        sqlx::query("SELECT id FROM media_entities WHERE id = $1 FOR UPDATE")
            .bind(target_entity)
            .fetch_one(&mut *barrier_tx)
            .await
            .unwrap();

        let pool_upd = pool.clone();
        let tmdb_111_c = tmdb_111.clone();
        let upd_handle = tokio::spawn(async move {
            emby_db::repo::items::update_metadata(
                &pool_upd,
                incoming_id,
                &emby_db::repo::items::MediaItemUpdate {
                    provider_ids: Some(json!({ "Tmdb": tmdb_111_c })),
                    ..Default::default()
                },
            )
            .await
        });
        wait_until_blocked_on_pid(&pool, barrier_pid).await;

        // Re-identify `target_entity` inside barrier_tx from 111 -> 222 and commit!
        sqlx::query("DELETE FROM media_entity_provider_ids WHERE entity_id = $1")
            .bind(target_entity)
            .execute(&mut *barrier_tx)
            .await
            .unwrap();
        sqlx::query(
            r#"INSERT INTO media_entity_provider_ids
                   (entity_id, library_id, media_type, provider, external_id)
               VALUES ($1, $2, 'Movie', 'tmdb', $3)"#,
        )
        .bind(target_entity)
        .bind(lib_a)
        .bind(&tmdb_222)
        .execute(&mut *barrier_tx)
        .await
        .unwrap();
        sqlx::query("UPDATE media_entities SET provider_ids = $2 WHERE id = $1")
            .bind(target_entity)
            .bind(json!({ "Tmdb": tmdb_222 }))
            .execute(&mut *barrier_tx)
            .await
            .unwrap();
        barrier_tx.commit().await.unwrap();

        upd_handle.await.unwrap().unwrap();
        let incoming_after = emby_db::repo::items::get_by_id(&pool, incoming_id)
            .await
            .unwrap()
            .unwrap();
        assert_ne!(
            incoming_after.entity_id, target_entity,
            "P1-D: Normal update_metadata must retry and NOT bind onto target that switched to 222"
        );
        assert_eq!(
            incoming_after
                .provider_ids
                .get("Tmdb")
                .and_then(|v| v.as_str()),
            Some(tmdb_111.as_str())
        );
    }

    // ── P1-E: Real `pg_blocking_pids()` barrier on `update_tv_episode_structure` vs concurrent attach
    {
        let ser_tmdb = random_numeric_id(608);
        let ep_tmdb = format!("{ser_tmdb}0101");
        let mut ser = empty_media_insert("P1E Show".into(), "Series", lib_b);
        ser.is_folder = true;
        ser.is_synthetic = true;
        let ser_id = emby_db::repo::items::insert(&pool, &ser).await.unwrap();
        emby_db::repo::items::update_metadata(
            &pool,
            ser_id,
            &emby_db::repo::items::MediaItemUpdate {
                provider_ids: Some(json!({ "Tmdb": ser_tmdb })),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let mut sea = empty_media_insert("Season 1".into(), "Season", lib_b);
        sea.is_folder = true;
        sea.is_synthetic = true;
        sea.parent_id = Some(ser_id);
        sea.series_id = Some(ser_id);
        sea.index_number = Some(1);
        let sea_id = emby_db::repo::items::insert(&pool, &sea).await.unwrap();

        let mut v1 = empty_media_insert("E01 v1".into(), "Episode", lib_b);
        v1.parent_id = Some(sea_id);
        v1.series_id = Some(ser_id);
        v1.season_id = Some(sea_id);
        v1.parent_index_number = Some(1);
        v1.index_number = Some(1);
        v1.path = Some(format!("/tv/{suffix}/p1e-v1.mkv"));
        let v1_id = emby_db::repo::items::insert(&pool, &v1).await.unwrap();
        emby_db::repo::items::update_metadata(
            &pool,
            v1_id,
            &emby_db::repo::items::MediaItemUpdate {
                provider_ids: Some(json!({ "Tmdb": ep_tmdb })),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let e01_entity = emby_db::repo::items::get_by_id(&pool, v1_id)
            .await
            .unwrap()
            .unwrap()
            .entity_id;

        let mut v2 = empty_media_insert("E01 v2".into(), "Episode", lib_b);
        v2.parent_id = Some(sea_id);
        v2.series_id = Some(ser_id);
        v2.season_id = Some(sea_id);
        v2.parent_index_number = Some(1);
        v2.index_number = Some(1);
        v2.path = Some(format!("/tv/{suffix}/p1e-v2.mkv"));
        let v2_id = emby_db::repo::items::insert(&pool, &v2).await.unwrap();

        // Barrier locks V1's `media_versions` row so `update_tv_episode_structure(V1 -> E02)`
        // reads `candidate_siblings = [V1]` and then blocks on V1!
        let mut barrier_tx = pool.begin().await.unwrap();
        let barrier_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *barrier_tx)
            .await
            .unwrap();
        sqlx::query("SELECT id FROM media_versions WHERE id = $1 FOR UPDATE")
            .bind(v1_id)
            .fetch_one(&mut *barrier_tx)
            .await
            .unwrap();

        let pool_struct = pool.clone();
        let struct_handle = tokio::spawn(async move {
            emby_db::repo::items::update_tv_episode_structure(
                &pool_struct,
                v1_id,
                sea_id,
                ser_id,
                sea_id,
                Some(2),
                Some(1),
                &json!({ "SeriesName": "P1E Show", "SeasonName": "Season 1" }),
            )
            .await
        });
        wait_until_blocked_on_pid(&pool, barrier_pid).await;

        // While V1 is blocked, attach V2 onto `e01_entity` (locks V2 + parents + e01_entity, NOT V1!)
        let attach_v2 = emby_db::repo::items::attach_version_to_existing_entity(
            &pool,
            v2_id,
            e01_entity,
            &json!({ "Tmdb": ep_tmdb }),
            Some((ser_id, 1, 1)),
        )
        .await
        .unwrap();
        assert_eq!(
            attach_v2,
            emby_db::repo::items::AttachCanonicalOutcome::Attached(v2_id)
        );
        barrier_tx.commit().await.unwrap();

        let outcome = struct_handle.await.unwrap().unwrap();
        assert_eq!(
            outcome,
            emby_db::repo::items::EpisodeStructureUpdate::IdentityReset
        );
        let v1_after = emby_db::repo::items::get_by_id(&pool, v1_id)
            .await
            .unwrap()
            .unwrap();
        let v2_after = emby_db::repo::items::get_by_id(&pool, v2_id)
            .await
            .unwrap()
            .unwrap();
        assert_ne!(
            v1_after.entity_id, v2_after.entity_id,
            "P1-E: Concurrent attach of V2 must cause update_tv_episode_structure to retry and detach ONLY V1"
        );
        assert_eq!(v1_after.index_number, Some(2));
        assert_eq!(v2_after.index_number, Some(1));
        assert_eq!(
            v2_after.provider_ids.get("Tmdb").and_then(|v| v.as_str()),
            Some(ep_tmdb.as_str()),
            "P1-E: V2 must remain intact on E01 with its provider identity preserved"
        );
    }

    // ── P1-F: Mixed cross-library hierarchy upgrade (`Series` cascade vs coordinate-only `Episode` update)
    for round in 0..10 {
        let ser_tmdb = random_numeric_id(620 + round);
        let standalone_ep_tmdb = random_numeric_id(640 + round);

        // Lib A: Series has NO ID yet, Episode has S01E01 + own `Tmdb = standalone_ep_tmdb`
        let mut ser_a = empty_media_insert(format!("MixShow A {round}"), "Series", lib_a);
        ser_a.is_folder = true;
        ser_a.is_synthetic = true;
        let ser_a_id = emby_db::repo::items::insert(&pool, &ser_a).await.unwrap();
        let mut ep_a = empty_media_insert("Mix E1".into(), "Episode", lib_a);
        ep_a.parent_id = Some(ser_a_id);
        ep_a.series_id = Some(ser_a_id);
        ep_a.parent_index_number = Some(1);
        ep_a.index_number = Some(1);
        ep_a.path = Some(format!("/tv-a/{suffix}/mix-{round}-e1.mkv"));
        let ep_a_id = emby_db::repo::items::insert(&pool, &ep_a).await.unwrap();
        emby_db::repo::items::update_metadata(
            &pool,
            ep_a_id,
            &emby_db::repo::items::MediaItemUpdate {
                provider_ids: Some(json!({ "Tmdb": standalone_ep_tmdb })),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        // Lib B: Series ALREADY has `Tmdb = ser_tmdb`, Episode has own `Tmdb = standalone_ep_tmdb` WITHOUT S/E
        let mut ser_b = empty_media_insert(format!("MixShow B {round}"), "Series", lib_b);
        ser_b.is_folder = true;
        ser_b.is_synthetic = true;
        let ser_b_id = emby_db::repo::items::insert(&pool, &ser_b).await.unwrap();
        emby_db::repo::items::update_metadata(
            &pool,
            ser_b_id,
            &emby_db::repo::items::MediaItemUpdate {
                provider_ids: Some(json!({ "Tmdb": ser_tmdb })),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let mut ep_b = empty_media_insert("Mix E1 NoCoords".into(), "Episode", lib_b);
        ep_b.parent_id = Some(ser_b_id);
        ep_b.series_id = Some(ser_b_id);
        ep_b.path = Some(format!("/tv-b/{suffix}/mix-{round}-e1.mkv"));
        let ep_b_id = emby_db::repo::items::insert(&pool, &ep_b).await.unwrap();
        emby_db::repo::items::update_metadata(
            &pool,
            ep_b_id,
            &emby_db::repo::items::MediaItemUpdate {
                provider_ids: Some(json!({ "Tmdb": standalone_ep_tmdb })),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        // Both currently share `episode:tmdb_id:{standalone_ep_tmdb}` with watch history!
        emby_db::repo::playstate::mark_played(&pool, user_id, ep_a_id, Utc::now())
            .await
            .unwrap();

        let ser_a_upd = emby_db::repo::items::MediaItemUpdate {
            provider_ids: Some(json!({ "Tmdb": ser_tmdb })),
            ..Default::default()
        };
        let ep_b_coord_upd = emby_db::repo::items::MediaItemUpdate {
            parent_index_number: Some(1),
            index_number: Some(1),
            ..Default::default()
        };
        let (ra, rb) = tokio::join!(
            emby_db::repo::items::update_metadata(&pool, ser_a_id, &ser_a_upd),
            emby_db::repo::items::update_metadata(&pool, ep_b_id, &ep_b_coord_upd),
        );
        ra.expect("Lib A Series cascade must succeed");
        rb.expect("Lib B Episode coordinate-only update must succeed");

        let migrated = emby_db::repo::playstate::get(&pool, user_id, ep_a_id)
            .await
            .unwrap()
            .expect("P1-F: Mixed hierarchy upgrade MUST migrate shared episode:tmdb_id state");
        assert!(migrated.played);
        assert_eq!(migrated.data_key, format!("episode:tmdb:{ser_tmdb}:s1:e1"));
    }

    // ── P1-G: Cross-provider source priority (`[tmdbid-111]` in path vs explicit NFO `<imdbid>tt222</imdbid>`)
    {
        let tmdb_a = random_numeric_id(660);
        let imdb_b = format!("tt{}", random_numeric_id(661));
        let provider = Arc::new(CountingMockTmdb {
            search_calls: AtomicUsize::new(0),
            metadata_calls: AtomicUsize::new(0),
            image_calls: AtomicUsize::new(0),
            poster_url,
            metadata_delay: Duration::ZERO,
            search_map: HashMap::new(),
        });
        let sources = vec![ScrapeSource {
            name: "TheMovieDb",
            priority: 1,
            provider: provider.as_ref(),
        }];
        let scan_opts = ScrapeOptions {
            read_local_metadata: true,
            reuse_existing_canonical: true,
            ..Default::default()
        };

        // Complete Movie A (`Tmdb = tmdb_a`, NO IMDb)
        let mut ma = empty_media_insert("Movie Path A".into(), "Movie", lib_a);
        ma.path = Some(format!(
            "/movies/{suffix}/Movie Path A (2020) [tmdbid-{tmdb_a}]/Movie Path A.mkv"
        ));
        let ma_id = emby_db::repo::items::insert(&pool, &ma).await.unwrap();
        scrape_item_full(
            &pool,
            cache_dir.path(),
            emby_metadata::scraper::ScrapeRequest {
                item_id: ma_id,
                name: "Movie Path A",
                year: Some(2020),
                item_type: "Movie",
                sources: &sources,
                media_path: ma.path.as_deref().map(Path::new),
                nfo_path: None,
                image_paths: &[],
                language: "zh-CN",
                proxy_url: None,
                options: &scan_opts,
            },
        )
        .await
        .unwrap();
        let entity_a = emby_db::repo::items::get_by_id(&pool, ma_id)
            .await
            .unwrap()
            .unwrap()
            .entity_id;

        // Complete Movie B (`Imdb = imdb_b` only, with poster & overview)
        let mut mb = empty_media_insert("Movie NFO B".into(), "Movie", lib_a);
        mb.path = Some(format!("/movies/{suffix}/Movie NFO B/Movie NFO B.mkv"));
        let mb_id = emby_db::repo::items::insert(&pool, &mb).await.unwrap();
        emby_db::repo::items::update_metadata(
            &pool,
            mb_id,
            &emby_db::repo::items::MediaItemUpdate {
                overview: Some("Complete NFO B overview".into()),
                provider_ids: Some(json!({ "Imdb": imdb_b })),
                image_tags: Some(json!({ "Primary": "tag-b" })),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let entity_b = emby_db::repo::items::get_by_id(&pool, mb_id)
            .await
            .unwrap()
            .unwrap()
            .entity_id;

        // New file has `[tmdbid-A]` in filename AND explicit NFO `<imdbid>ttB</imdbid>`
        let nfo_path = media_dir.path().join("p1g_cross_source.nfo");
        tokio::fs::write(
            &nfo_path,
            format!("<movie><title>Movie NFO B</title><imdbid>{imdb_b}</imdbid></movie>"),
        )
        .await
        .unwrap();
        let mut mc = empty_media_insert("New Copy".into(), "Movie", lib_a);
        mc.path = Some(format!("/movies/{suffix}/New Copy [tmdbid-{tmdb_a}].mkv"));
        let mc_id = emby_db::repo::items::insert(&pool, &mc).await.unwrap();
        let out_c = scrape_item_full(
            &pool,
            cache_dir.path(),
            emby_metadata::scraper::ScrapeRequest {
                item_id: mc_id,
                name: "New Copy",
                year: Some(2020),
                item_type: "Movie",
                sources: &sources,
                media_path: mc.path.as_deref().map(Path::new),
                nfo_path: Some(&nfo_path),
                image_paths: &[],
                language: "zh-CN",
                proxy_url: None,
                options: &scan_opts,
            },
        )
        .await
        .unwrap();
        assert_eq!(out_c, ScrapeOutcome::ReusedExisting);
        let entity_c = emby_db::repo::items::get_by_id(&pool, mc_id)
            .await
            .unwrap()
            .unwrap()
            .entity_id;
        assert_eq!(
            entity_c, entity_b,
            "P1-G: Explicit NFO IMDb must override passive filename [tmdbid] and bind Movie B"
        );
        assert_ne!(entity_c, entity_a);
    }

    // ── P1-H: Concurrent `collections::add_items` vs `upsert_tmdb_collection` on existing BoxSet
    {
        let col_tmdb = random_numeric_id(670);
        let mut m1 = empty_media_insert("TMDB Col M1".into(), "Movie", lib_a);
        m1.path = Some(format!("/movies/{suffix}/p1h-m1.mkv"));
        let m1_id = emby_db::repo::items::insert(&pool, &m1).await.unwrap();
        let (col_id, created) = emby_db::repo::collections::upsert_tmdb_collection(
            &pool,
            &col_tmdb,
            &format!("TMDB Box {suffix}"),
            None,
            &[m1_id],
        )
        .await
        .unwrap();
        assert!(created);

        for round in 0..15 {
            let mut m = empty_media_insert(format!("TMDB Col Race {round}"), "Movie", lib_a);
            m.path = Some(format!("/movies/{suffix}/p1h-race-{round}.mkv"));
            let mid = emby_db::repo::items::insert(&pool, &m).await.unwrap();
            let col_name = format!("TMDB Box {suffix}");
            let ids = [mid];
            let (r_add, r_up) = tokio::join!(
                emby_db::repo::collections::add_items(&pool, col_id, &ids),
                emby_db::repo::collections::upsert_tmdb_collection(
                    &pool, &col_tmdb, &col_name, None, &ids,
                ),
            );
            r_add.expect("add_items must not deadlock against upsert_tmdb_collection");
            r_up.expect("upsert_tmdb_collection must not deadlock against add_items");
        }
        let _ = emby_db::repo::collections::delete(&pool, col_id).await;
    }

    // ── Arch 1: Manual Identify of Series A onto LOCKED Series B preserves B's remote_episode_catalog
    {
        let ser_tmdb_b = random_numeric_id(680);
        let mut ser_b = empty_media_insert("Locked Catalog Series B".into(), "Series", lib_b);
        ser_b.is_folder = true;
        ser_b.is_synthetic = true;
        let ser_b_id = emby_db::repo::items::insert(&pool, &ser_b).await.unwrap();
        emby_db::repo::items::update_metadata(
            &pool,
            ser_b_id,
            &emby_db::repo::items::MediaItemUpdate {
                provider_ids: Some(json!({ "Tmdb": ser_tmdb_b })),
                extra_data: Some(json!({ "LockData": true })),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        emby_db::repo::episode_catalog::replace_series_catalog(
            &pool,
            ser_b_id,
            "TheMovieDb",
            &[emby_db::repo::episode_catalog::RemoteEpisodeCatalogEntry {
                season_number: 1,
                episode_number: 1,
                name: Some("Locked Original Pilot".into()),
                overview: Some("Original overview".into()),
                premiere_date: None,
                production_year: Some(2020),
            }],
        )
        .await
        .unwrap();

        let mut ser_a = empty_media_insert("Source Catalog Series A".into(), "Series", lib_b);
        ser_a.is_folder = true;
        ser_a.is_synthetic = true;
        let ser_a_id = emby_db::repo::items::insert(&pool, &ser_a).await.unwrap();
        emby_db::repo::episode_catalog::replace_series_catalog(
            &pool,
            ser_a_id,
            "TheMovieDb",
            &[emby_db::repo::episode_catalog::RemoteEpisodeCatalogEntry {
                season_number: 1,
                episode_number: 1,
                name: Some("Wrong Show Episode 1".into()),
                overview: Some("Stale overview".into()),
                premiere_date: None,
                production_year: Some(2015),
            }],
        )
        .await
        .unwrap();

        // Redirect Series A onto locked Series B via manual Identify (`replace_provider_ids = true`)
        emby_db::repo::items::update_metadata(
            &pool,
            ser_a_id,
            &emby_db::repo::items::MediaItemUpdate {
                provider_ids: Some(json!({ "Tmdb": ser_tmdb_b })),
                replace_provider_ids: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let catalog_b = emby_db::repo::episode_catalog::get_for_series_ids(&pool, &[ser_b_id])
            .await
            .unwrap();
        assert_eq!(catalog_b.len(), 1);
        assert_eq!(
            catalog_b[0].name.as_deref(),
            Some("Locked Original Pilot"),
            "Redirecting Series A onto LOCKED Series B must NOT overwrite B's remote_episode_catalog"
        );
    }

    server_handle.abort();
    let _ = emby_db::repo::libraries::delete(&pool, lib_a).await;
    let _ = emby_db::repo::libraries::delete(&pool, lib_b).await;
    let _ = emby_db::repo::users::delete(&pool, user_id).await;
}

/// Round-4 regression tests:
/// - P1-A + Arch-1: Partial provider input (`{Imdb: tt222}`) matching target B (`{Tmdb: 222, Imdb: tt222}`)
///   detects source A's conflicting `Tmdb=111`, blocks state migration, and blocks Series catalog pollution.
/// - P1-B: Redirecting unscraped Series A onto existing Series B does NOT leak A's E01 fallback state;
///   manual Identify of Movie A (`{Tvdb: 111, Imdb: tt111}`) onto Movie B (`{Tvdb: 222}`) upgrades B's
///   own state without leaking A's `movie:imdb:tt111` alias.
/// - P1-I: Conditional Episode attach rejects stale source coordinates after V2 moved to E02.
/// - P1-J: Atomic `apply_manual_identification` succeeds with conflicting weaker IMDb (`{Tmdb: 222, Imdb: tt999}`)
///   and returns `Ok(None)` on locked Series without touching descendants or catalog.
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_round4_identity_conflict_isolation_and_atomic_identify() {
    let pool = test_pool_with_size(16).await;
    let suffix = Uuid::new_v4().simple().to_string();
    let base: u64 = 800_000 + (u64::from(Uuid::new_v4().as_u128() as u16) % 50_000);

    let user_id = emby_db::repo::users::insert(
        &pool,
        &format!("r4-user-{suffix}"),
        "",
        &json!({ "IsAdministrator": false, "EnableAllFolders": true }),
        &json!({}),
    )
    .await
    .unwrap();
    let lib = emby_db::repo::libraries::insert(
        &pool,
        &format!("r4-lib-{suffix}"),
        "movies",
        &json!([format!("/tmp/r4-lib-{suffix}")]),
        &json!({}),
    )
    .await
    .unwrap();
    let tv_lib = emby_db::repo::libraries::insert(
        &pool,
        &format!("r4-tv-{suffix}"),
        "tvshows",
        &json!([format!("/tmp/r4-tv-{suffix}")]),
        &json!({}),
    )
    .await
    .unwrap();

    // ── 1. P1-A: Partial IMDb match detects source-vs-target TMDB conflict ────
    {
        let tmdb_a = format!("{}", base + 1);
        let tmdb_b = format!("{}", base + 2);
        let imdb_b = format!("tt{:07}", base + 2);

        let mut a = empty_media_insert("Movie A Partial".into(), "Movie", lib);
        a.path = Some(format!("/tmp/r4/{suffix}/p1a-a.mkv"));
        let a_id = emby_db::repo::items::insert(&pool, &a).await.unwrap();
        emby_db::repo::items::update_metadata(
            &pool,
            a_id,
            &emby_db::repo::items::MediaItemUpdate {
                provider_ids: Some(json!({ "Tmdb": tmdb_a })),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        emby_db::repo::playstate::mark_played(&pool, user_id, a_id, chrono::Utc::now())
            .await
            .unwrap();
        emby_db::repo::playstate::set_favorite(&pool, user_id, a_id, true)
            .await
            .unwrap();

        let mut b = empty_media_insert("Movie B Partial".into(), "Movie", lib);
        b.path = Some(format!("/tmp/r4/{suffix}/p1a-b.mkv"));
        let b_id = emby_db::repo::items::insert(&pool, &b).await.unwrap();
        emby_db::repo::items::update_metadata(
            &pool,
            b_id,
            &emby_db::repo::items::MediaItemUpdate {
                provider_ids: Some(json!({ "Tmdb": tmdb_b, "Imdb": imdb_b })),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        // Update A with ONLY `{Imdb: imdb_b}`, `replace_provider_ids = false`
        emby_db::repo::items::update_metadata(
            &pool,
            a_id,
            &emby_db::repo::items::MediaItemUpdate {
                provider_ids: Some(json!({ "Imdb": imdb_b })),
                replace_provider_ids: false,
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let b_state = emby_db::repo::playstate::get(&pool, user_id, b_id)
            .await
            .unwrap();
        assert!(
            b_state.is_none(),
            "Partial IMDb redirect must detect A's conflicting TMDB vs B's TMDB and NOT migrate A's state into B"
        );
        let a_preserved: Option<(bool, bool)> = sqlx::query_as(
            "SELECT played, is_favorite FROM user_item_data WHERE user_id = $1 AND data_key = $2",
        )
        .bind(user_id)
        .bind(format!("movie:tmdb:{tmdb_a}"))
        .fetch_optional(&pool)
        .await
        .unwrap();
        assert_eq!(a_preserved, Some((true, true)));
    }

    // ── 2. Arch-1: Conflicting Series absorbed into unlocked B preserves B's catalog ─
    {
        let tmdb_a = format!("{}", base + 11);
        let tmdb_b = format!("{}", base + 12);

        let mut ser_a = empty_media_insert("CatShow A".into(), "Series", tv_lib);
        ser_a.is_folder = true;
        ser_a.is_synthetic = true;
        let ser_a_id = emby_db::repo::items::insert(&pool, &ser_a).await.unwrap();
        emby_db::repo::items::update_metadata(
            &pool,
            ser_a_id,
            &emby_db::repo::items::MediaItemUpdate {
                provider_ids: Some(json!({ "Tmdb": tmdb_a })),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        emby_db::repo::episode_catalog::replace_series_catalog(
            &pool,
            ser_a_id,
            "TheMovieDb",
            &[emby_db::repo::episode_catalog::RemoteEpisodeCatalogEntry {
                season_number: 1,
                episode_number: 2,
                name: Some("Wrong Show Ep2".into()),
                overview: None,
                premiere_date: None,
                production_year: Some(2020),
            }],
        )
        .await
        .unwrap();

        let mut ser_b = empty_media_insert("CatShow B".into(), "Series", tv_lib);
        ser_b.is_folder = true;
        ser_b.is_synthetic = true;
        let ser_b_id = emby_db::repo::items::insert(&pool, &ser_b).await.unwrap();
        emby_db::repo::items::update_metadata(
            &pool,
            ser_b_id,
            &emby_db::repo::items::MediaItemUpdate {
                provider_ids: Some(json!({ "Tmdb": tmdb_b })),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        emby_db::repo::episode_catalog::replace_series_catalog(
            &pool,
            ser_b_id,
            "TheMovieDb",
            &[emby_db::repo::episode_catalog::RemoteEpisodeCatalogEntry {
                season_number: 1,
                episode_number: 1,
                name: Some("Correct Pilot".into()),
                overview: None,
                premiere_date: None,
                production_year: Some(2021),
            }],
        )
        .await
        .unwrap();

        emby_db::repo::items::update_metadata(
            &pool,
            ser_a_id,
            &emby_db::repo::items::MediaItemUpdate {
                provider_ids: Some(json!({ "Tmdb": tmdb_b })),
                replace_provider_ids: false,
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let catalog_b = emby_db::repo::episode_catalog::get_for_series_ids(&pool, &[ser_b_id])
            .await
            .unwrap();
        assert_eq!(
            catalog_b.len(),
            1,
            "Conflicting Series A's S01E02 catalog must NOT pollute unlocked Series B"
        );
        assert_eq!(catalog_b[0].episode_number, 1);
    }

    // ── 3. P1-B: Series descendant isolation & Movie alias isolation ─────────
    {
        let ser_tmdb_b = format!("{}", base + 21);
        let mut ser_a = empty_media_insert("Unscraped A".into(), "Series", tv_lib);
        ser_a.is_folder = true;
        ser_a.is_synthetic = true;
        let ser_a_id = emby_db::repo::items::insert(&pool, &ser_a).await.unwrap();
        let mut ep_a = empty_media_insert("Unscraped A E01".into(), "Episode", tv_lib);
        ep_a.parent_id = Some(ser_a_id);
        ep_a.series_id = Some(ser_a_id);
        ep_a.parent_index_number = Some(1);
        ep_a.index_number = Some(1);
        ep_a.path = Some(format!("/tmp/r4/{suffix}/p1b-a-e01.mkv"));
        let ep_a_id = emby_db::repo::items::insert(&pool, &ep_a).await.unwrap();
        emby_db::repo::playstate::mark_played(&pool, user_id, ep_a_id, chrono::Utc::now())
            .await
            .unwrap();

        let mut ser_b = empty_media_insert("Identified B".into(), "Series", tv_lib);
        ser_b.is_folder = true;
        ser_b.is_synthetic = true;
        let ser_b_id = emby_db::repo::items::insert(&pool, &ser_b).await.unwrap();
        emby_db::repo::items::update_metadata(
            &pool,
            ser_b_id,
            &emby_db::repo::items::MediaItemUpdate {
                provider_ids: Some(json!({ "Tmdb": ser_tmdb_b })),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        emby_db::repo::items::update_metadata(
            &pool,
            ser_a_id,
            &emby_db::repo::items::MediaItemUpdate {
                provider_ids: Some(json!({ "Tmdb": ser_tmdb_b })),
                replace_provider_ids: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let ep_after = emby_db::repo::playstate::get(&pool, user_id, ep_a_id)
            .await
            .unwrap();
        assert!(
            ep_after.is_none(),
            "Repointed Episode of manually re-identified Series A must NOT leak provisional state into Series B"
        );

        // Movie alias leak: A={Tvdb:111, Imdb:tt111} (fav), B={Tvdb:222} (played),
        // manual Identify A -> {Tmdb:333, Tvdb:222, Imdb:tt111}.
        let tvdb_a = format!("{}", base + 31);
        let imdb_a = format!("tt{:07}", base + 31);
        let tvdb_b = format!("{}", base + 32);
        let tmdb_new = format!("{}", base + 33);

        let mut ma = empty_media_insert("Alias A".into(), "Movie", lib);
        ma.path = Some(format!("/tmp/r4/{suffix}/p1b-ma.mkv"));
        let ma_id = emby_db::repo::items::insert(&pool, &ma).await.unwrap();
        emby_db::repo::items::update_metadata(
            &pool,
            ma_id,
            &emby_db::repo::items::MediaItemUpdate {
                provider_ids: Some(json!({ "Tvdb": tvdb_a, "Imdb": imdb_a })),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        emby_db::repo::playstate::set_favorite(&pool, user_id, ma_id, true)
            .await
            .unwrap();

        let mut mb = empty_media_insert("Alias B".into(), "Movie", lib);
        mb.path = Some(format!("/tmp/r4/{suffix}/p1b-mb.mkv"));
        let mb_id = emby_db::repo::items::insert(&pool, &mb).await.unwrap();
        emby_db::repo::items::update_metadata(
            &pool,
            mb_id,
            &emby_db::repo::items::MediaItemUpdate {
                provider_ids: Some(json!({ "Tvdb": tvdb_b })),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        emby_db::repo::playstate::mark_played(&pool, user_id, mb_id, chrono::Utc::now())
            .await
            .unwrap();

        emby_db::repo::items::update_metadata(
            &pool,
            ma_id,
            &emby_db::repo::items::MediaItemUpdate {
                provider_ids: Some(json!({ "Tmdb": tmdb_new, "Tvdb": tvdb_b, "Imdb": imdb_a })),
                replace_provider_ids: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let b_ud = emby_db::repo::playstate::get(&pool, user_id, mb_id)
            .await
            .unwrap()
            .expect("B's own played state must upgrade to movie:tmdb:{tmdb_new}");
        assert!(b_ud.played, "B's own played state must be preserved");
        assert!(
            !b_ud.is_favorite,
            "Deleted A's movie:imdb:{imdb_a} favorite MUST NOT leak into B via Enrich alias collection"
        );
    }

    // ── 4. P1-I: Conditional attach validates source Episode coordinates ─────
    {
        let ser_tmdb = format!("{}", base + 41);
        let ep1_tmdb = format!("{}", base + 42);
        let mut ser = empty_media_insert("Coords Show".into(), "Series", tv_lib);
        ser.is_folder = true;
        ser.is_synthetic = true;
        let ser_id = emby_db::repo::items::insert(&pool, &ser).await.unwrap();
        let mut season = empty_media_insert("Season 1".into(), "Season", tv_lib);
        season.is_folder = true;
        season.is_synthetic = true;
        season.parent_id = Some(ser_id);
        season.series_id = Some(ser_id);
        season.index_number = Some(1);
        let season_id = emby_db::repo::items::insert(&pool, &season).await.unwrap();

        let mut v1 = empty_media_insert("S01E01 1080p".into(), "Episode", tv_lib);
        v1.parent_id = Some(season_id);
        v1.series_id = Some(ser_id);
        v1.season_id = Some(season_id);
        v1.parent_index_number = Some(1);
        v1.index_number = Some(1);
        v1.path = Some(format!("/tmp/r4/{suffix}/p1i-v1.mkv"));
        let v1_id = emby_db::repo::items::insert(&pool, &v1).await.unwrap();
        emby_db::repo::items::update_metadata(
            &pool,
            v1_id,
            &emby_db::repo::items::MediaItemUpdate {
                provider_ids: Some(json!({ "Tmdb": ep1_tmdb, "TmdbSeries": ser_tmdb })),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let v1_entity_id = emby_db::repo::items::entity_id_for_version(&pool, v1_id)
            .await
            .unwrap()
            .unwrap();

        let mut v2 = empty_media_insert("S01E01 4K".into(), "Episode", tv_lib);
        v2.parent_id = Some(season_id);
        v2.series_id = Some(ser_id);
        v2.season_id = Some(season_id);
        v2.parent_index_number = Some(1);
        v2.index_number = Some(1);
        v2.path = Some(format!("/tmp/r4/{suffix}/p1i-v2.mkv"));
        let v2_id = emby_db::repo::items::insert(&pool, &v2).await.unwrap();

        // V2 concurrently moves to E02 before stale attach call arrives
        emby_db::repo::items::update_tv_episode_structure(
            &pool,
            v2_id,
            season_id,
            ser_id,
            season_id,
            Some(2),
            Some(1),
            &json!({}),
        )
        .await
        .unwrap();

        let outcome = emby_db::repo::items::attach_version_to_existing_entity(
            &pool,
            v2_id,
            v1_entity_id,
            &json!({ "Tmdb": ep1_tmdb }),
            Some((ser_id, 1, 1)),
        )
        .await
        .unwrap();
        assert_eq!(
            outcome,
            emby_db::repo::items::AttachCanonicalOutcome::TargetChanged,
            "Conditional attach MUST reject stale source coordinates after V2 moved to E02"
        );
        let v2_row = emby_db::repo::items::get_by_id(&pool, v2_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(v2_row.index_number, Some(2));
        assert_ne!(v2_row.entity_id, v1_entity_id);
    }

    // ── 5. P1-J: Atomic apply_manual_identification (weaker IMDb conflict & locked atomicity) ─
    {
        let tmdb_a = format!("{}", base + 51);
        let tmdb_b = format!("{}", base + 52);
        let imdb_b = format!("tt{:07}", base + 52);
        let imdb_wrong = format!("tt{:07}", base + 59);

        let mut ser_a = empty_media_insert("Identify A".into(), "Series", tv_lib);
        ser_a.is_folder = true;
        ser_a.is_synthetic = true;
        let ser_a_id = emby_db::repo::items::insert(&pool, &ser_a).await.unwrap();
        emby_db::repo::items::update_metadata(
            &pool,
            ser_a_id,
            &emby_db::repo::items::MediaItemUpdate {
                provider_ids: Some(json!({ "Tmdb": tmdb_a })),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let mut ep_a = empty_media_insert("Identify A E01".into(), "Episode", tv_lib);
        ep_a.parent_id = Some(ser_a_id);
        ep_a.series_id = Some(ser_a_id);
        ep_a.parent_index_number = Some(1);
        ep_a.index_number = Some(1);
        ep_a.path = Some(format!("/tmp/r4/{suffix}/p1j-a-e01.mkv"));
        let ep_a_id = emby_db::repo::items::insert(&pool, &ep_a).await.unwrap();

        let mut ser_b = empty_media_insert("Identify B".into(), "Series", tv_lib);
        ser_b.is_folder = true;
        ser_b.is_synthetic = true;
        let ser_b_id = emby_db::repo::items::insert(&pool, &ser_b).await.unwrap();
        emby_db::repo::items::update_metadata(
            &pool,
            ser_b_id,
            &emby_db::repo::items::MediaItemUpdate {
                provider_ids: Some(json!({ "Tmdb": tmdb_b, "Imdb": imdb_b })),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        // Identifying A with `{Tmdb: tmdb_b, Imdb: imdb_wrong}` must succeed by stripping weaker conflicting IMDb
        let (canonical_id, unlocked_children) = emby_db::repo::items::apply_manual_identification(
            &pool,
            ser_a_id,
            &json!({ "Tmdb": tmdb_b, "Imdb": imdb_wrong }),
        )
        .await
        .unwrap()
        .expect("Unlocked Series A must succeed");
        assert_eq!(canonical_id, ser_b_id);
        assert_eq!(unlocked_children, vec![ep_a_id]);
        let b_row = emby_db::repo::items::get_by_id(&pool, ser_b_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(b_row.provider_ids["Imdb"], json!(imdb_b));

        // Locked Series returns Ok(None) with ZERO mutations to descendants/catalog
        emby_db::repo::items::update_metadata(
            &pool,
            ser_b_id,
            &emby_db::repo::items::MediaItemUpdate {
                is_locked: Some(true),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        emby_db::repo::episode_catalog::replace_series_catalog(
            &pool,
            ser_b_id,
            "TheMovieDb",
            &[emby_db::repo::episode_catalog::RemoteEpisodeCatalogEntry {
                season_number: 1,
                episode_number: 1,
                name: Some("Locked Catalog Ep1".into()),
                overview: None,
                premiere_date: None,
                production_year: Some(2022),
            }],
        )
        .await
        .unwrap();
        let locked_res = emby_db::repo::items::apply_manual_identification(
            &pool,
            ser_b_id,
            &json!({ "Tmdb": format!("{}", base + 99) }),
        )
        .await
        .unwrap();
        assert!(locked_res.is_none());
        let cat_after = emby_db::repo::episode_catalog::get_for_series_ids(&pool, &[ser_b_id])
            .await
            .unwrap();
        assert_eq!(cat_after.len(), 1);
    }

    let _ = emby_db::repo::libraries::delete(&pool, lib).await;
    let _ = emby_db::repo::libraries::delete(&pool, tv_lib).await;
    let _ = emby_db::repo::users::delete(&pool, user_id).await;
}

/// Poll from the writer itself so the race uses exactly two connections.
/// The peer has already taken its statement snapshot when it blocks.
async fn commit_after_peer_blocks(mut writer: sqlx::Transaction<'_, sqlx::Postgres>) {
    wait_for_blocked_peer(&mut writer).await;
    writer.commit().await.unwrap();
}

async fn wait_for_blocked_peer(writer: &mut sqlx::PgConnection) {
    for _ in 0..300 {
        sqlx::query("SELECT pg_stat_clear_snapshot()")
            .execute(&mut *writer)
            .await
            .unwrap();
        let blocked: bool = sqlx::query_scalar(
            r#"SELECT EXISTS (
                   SELECT 1 FROM pg_stat_activity
                   WHERE pg_backend_pid() = ANY(pg_blocking_pids(pid))
               )"#,
        )
        .fetch_one(&mut *writer)
        .await
        .unwrap();
        if blocked {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("Peer did not block on the expected PostgreSQL row lock");
}

async fn probe_runtime(pool: &sqlx::PgPool, id: i64) -> AppResult<()> {
    emby_db::repo::items::update_media_info(
        pool,
        id,
        &json!([]),
        &json!([]),
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        Some(200),
    )
    .await
}

async fn primary_version(pool: &sqlx::PgPool, entity_id: i64) -> Option<i64> {
    sqlx::query_scalar("SELECT primary_version_id FROM media_entities WHERE id = $1")
        .bind(entity_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
#[ignore = "requires PostgreSQL 18"]
async fn sibling_metadata_updates_lock_the_primary_before_the_entity() {
    use emby_db::repo::{items, libraries};

    let pool = test_pool_with_size(2).await;
    let suffix = Uuid::new_v4();
    let lib =
        crate::common::insert_test_library(&pool, &format!("siblings-{suffix}"), "movies").await;
    let mut row = empty_media_insert("Original".into(), "Movie", lib);
    row.source_group = Some("siblings".into());
    row.path = Some(format!("/{suffix}/a.mkv"));
    let (primary, entity, _) = items::insert_with_status(&pool, &row).await.unwrap();
    row.path = Some(format!("/{suffix}/b.mkv"));
    let sibling = items::insert(&pool, &row).await.unwrap();
    assert_eq!(primary_version(&pool, entity).await, Some(primary));

    let mut barrier = pool.begin().await.unwrap();
    sqlx::query("SELECT id FROM media_entities WHERE id = $1 FOR UPDATE")
        .bind(entity)
        .fetch_one(&mut *barrier)
        .await
        .unwrap();
    let title = items::MediaItemUpdate {
        name: Some("Edited".into()),
        ..Default::default()
    };
    let description = items::MediaItemUpdate {
        overview: Some("Updated overview".into()),
        ..Default::default()
    };
    let (on_sibling, on_primary) = tokio::join!(
        items::update_metadata(&pool, sibling, &description),
        async {
            wait_for_blocked_peer(&mut barrier).await;
            // B is waiting for the entity. A must already be protected from
            // another writer until B's deferred owner FK check completes.
            let available =
                sqlx::query("SELECT id FROM media_versions WHERE id = $1 FOR UPDATE SKIP LOCKED")
                    .bind(primary)
                    .fetch_optional(&mut *barrier)
                    .await
                    .unwrap();
            assert!(available.is_none());
            barrier.commit().await.unwrap();
            items::update_metadata(&pool, primary, &title).await
        }
    );
    on_sibling.unwrap();
    on_primary.unwrap();
    let updated = items::get_by_id(&pool, sibling).await.unwrap().unwrap();
    assert_eq!(updated.entity_id, entity);
    assert_eq!(updated.name, "Edited");
    assert_eq!(updated.overview, description.overview);
    assert_eq!(primary_version(&pool, entity).await, Some(primary));
    libraries::delete(&pool, lib).await.unwrap();
}

#[tokio::test]
#[ignore = "requires PostgreSQL 18"]
async fn version_replacement_locks_library_before_concurrent_delete() {
    use emby_core::error::AppError;
    use emby_db::repo::{items, libraries};

    let pool = test_pool_with_size(2).await;
    let suffix = Uuid::new_v4();
    let lib =
        crate::common::insert_test_library(&pool, &format!("replace-{suffix}"), "movies").await;
    let mut row = empty_media_insert("Original".into(), "Movie", lib);
    row.path = Some(format!("/{suffix}/a.mkv"));
    let version = items::insert(&pool, &row).await.unwrap();
    let mut barrier = pool.begin().await.unwrap();
    sqlx::query("SELECT id FROM media_versions WHERE id = $1 FOR UPDATE")
        .bind(version)
        .fetch_one(&mut *barrier)
        .await
        .unwrap();
    row.name = "Replacement".into();
    let (replaced, deleted) = tokio::join!(
        items::replace_version_with_insert(&pool, version, &row),
        async {
            wait_for_blocked_peer(&mut barrier).await;
            // The library must already be locked even though the replacement
            // has not acquired its first version lock yet.
            let available =
                sqlx::query("SELECT id FROM libraries WHERE id = $1 FOR UPDATE SKIP LOCKED")
                    .bind(lib)
                    .fetch_optional(&mut *barrier)
                    .await
                    .unwrap();
            assert!(available.is_none());
            barrier.commit().await.unwrap();
            libraries::delete(&pool, lib).await
        }
    );
    let (replacement, _, _, cleanup) = replaced.unwrap();
    deleted.unwrap();
    assert_eq!(cleanup.version_ids, vec![version]);
    assert!(libraries::get_by_id(&pool, lib).await.unwrap().is_none());
    assert!(
        items::get_by_id(&pool, replacement)
            .await
            .unwrap()
            .is_none()
    );
    assert!(matches!(
        items::replace_version_with_insert(&pool, replacement, &row).await,
        Err(AppError::NotFound(_))
    ));
}

#[tokio::test]
#[ignore = "requires PostgreSQL 18"]
async fn primary_version_rechecks_siblings_after_concurrent_probe_and_reassignment() {
    use emby_db::repo::items;

    let pool = test_pool_with_size(2).await;
    let suffix = Uuid::new_v4();
    let lib = crate::common::insert_test_library(&pool, &format!("probe-{suffix}"), "movies").await;
    let mut row = empty_media_insert("A".into(), "Movie", lib);
    row.source_group = Some("source".into());
    row.path = Some(format!("/{suffix}/a.mkv"));
    let (first, source, _) = items::insert_with_status(&pool, &row).await.unwrap();
    row.path = Some(format!("/{suffix}/b.mkv"));
    let sibling = items::insert(&pool, &row).await.unwrap();
    row.source_group = Some("destination".into());
    row.path = Some(format!("/{suffix}/c.mkv"));
    let (third, destination, _) = items::insert_with_status(&pool, &row).await.unwrap();

    // Both probes see their own runtime. The waiter must also see the lower
    // ID's committed runtime after acquiring the entity lock.
    let mut writer = pool.begin().await.unwrap();
    sqlx::query("UPDATE media_versions SET run_time_ticks = 100 WHERE id = $1")
        .bind(first)
        .execute(&mut *writer)
        .await
        .unwrap();
    let ((), probe) = tokio::join!(
        commit_after_peer_blocks(writer),
        probe_runtime(&pool, sibling)
    );
    probe.unwrap();
    assert_eq!(primary_version(&pool, source).await, Some(first));

    // Move the winner while probing its sibling. A stale snapshot would put
    // the moved version back into the old entity's primary slot.
    let mut writer = pool.begin().await.unwrap();
    sqlx::query(
        r#"UPDATE media_versions AS moving
           SET entity_id = dest.entity_id, presentation_id = dest.presentation_id,
               source_group = dest.source_group
           FROM media_versions dest WHERE moving.id = $1 AND dest.id = $2"#,
    )
    .bind(first)
    .bind(third)
    .execute(&mut *writer)
    .await
    .unwrap();
    let ((), probe) = tokio::join!(
        commit_after_peer_blocks(writer),
        probe_runtime(&pool, sibling)
    );
    probe.unwrap();
    assert_eq!(primary_version(&pool, source).await, Some(sibling));
    assert_eq!(primary_version(&pool, destination).await, Some(first));

    let mut invalid = pool.begin().await.unwrap();
    sqlx::query("UPDATE media_entities SET primary_version_id = $2 WHERE id = $1")
        .bind(source)
        .bind(first)
        .execute(&mut *invalid)
        .await
        .unwrap();
    let error = invalid.commit().await.unwrap_err();
    assert_eq!(
        error.as_database_error().and_then(|e| e.constraint()),
        Some("media_entities_primary_version_owner_fkey")
    );
    sqlx::query("DELETE FROM media_versions WHERE id = $1")
        .bind(sibling)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(primary_version(&pool, source).await, None);
    emby_db::repo::libraries::delete(&pool, lib).await.unwrap();
}

#[tokio::test]
#[ignore = "requires PostgreSQL 18"]
async fn episode_people_round_trip_preserves_identities_roles_and_hidden_credits() {
    use emby_db::repo::{items, people};

    let app = crate::common::TestApp::spawn().await;
    let pool = test_pool().await;
    let suffix = Uuid::new_v4();
    let (user, token, _) = app
        .create_and_login_user(&pool, &format!("cast-{suffix}"), true)
        .await;
    let lib = crate::common::insert_test_library(&pool, &format!("cast-{suffix}"), "tvshows").await;
    let actor = format!("tmdb-person-{suffix}");
    let director = format!("crew-{suffix}");
    let mut row = empty_media_insert("Round trip".into(), "Episode", lib);
    row.path = Some(format!("/{suffix}/episode.mkv"));
    row.people = json!([
        {"Id":actor, "Name":"Lead", "Role":"Pilot", "Type":"Actor", "SortOrder":5,
         "ProviderIds":{"Tmdb":"213083"}},
        {"Id":director, "Name":"Crew", "Role":"Director", "Type":"Director", "SortOrder":8}
    ]);
    let (version, entity, _) = items::insert_with_status(&pool, &row).await.unwrap();
    people::materialize_item_credits(&pool, version)
        .await
        .unwrap();
    let person = people::get_by_identity(&pool, &actor)
        .await
        .unwrap()
        .unwrap();
    people::set_favorite(&pool, user, person.id, true)
        .await
        .unwrap();
    people::set_local_image(&pool, &actor, "portrait.jpg", "portrait")
        .await
        .unwrap();
    people::cache_item_person_projection(&pool, version)
        .await
        .unwrap();
    let stored = items::get_by_id(&pool, version)
        .await
        .unwrap()
        .unwrap()
        .people;

    let url = format!("/Users/{user}/Items/{version}");
    let get = app.get_auth(&url, &token).send().await.unwrap();
    assert_eq!(get.status(), 200);
    let mut dto: serde_json::Value = get.json().await.unwrap();
    assert_eq!(dto["People"].as_array().unwrap().len(), 1);
    assert_eq!(dto["People"][0]["Id"], person.id.to_string());
    assert_eq!(dto["People"][0]["Type"], "GuestStar");
    assert_eq!(dto["People"][0]["Role"], "Pilot");
    dto["Name"] = json!("Edited title");
    let post = app
        .post_auth(&format!("/Items/{version}"), &token)
        .json(&dto)
        .send()
        .await
        .unwrap();
    assert_eq!(post.status(), 204);
    let get = app.get_auth(&url, &token).send().await.unwrap();
    assert_eq!(get.status(), 200);
    let after: serde_json::Value = get.json().await.unwrap();
    assert_eq!(after["Name"], "Edited title");
    assert_eq!(after["People"], dto["People"]);
    assert_eq!(
        items::get_by_id(&pool, version)
            .await
            .unwrap()
            .unwrap()
            .people,
        stored
    );
    let credits: Vec<(String, String, String)> = sqlx::query_as(
        r#"SELECT identity_key, person_type, role FROM person_credits
           WHERE entity_id = $1 ORDER BY sort_order"#,
    )
    .bind(entity)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        credits,
        vec![
            (actor.clone(), "Actor".into(), "Pilot".into()),
            (director.clone(), "Director".into(), "Director".into()),
        ]
    );
    assert!(people::is_favorite(&pool, user, person.id).await.unwrap());
    assert!(
        people::get_by_identity(&pool, &person.id.to_string())
            .await
            .unwrap()
            .is_none()
    );
    emby_db::repo::libraries::delete(&pool, lib).await.unwrap();
    emby_db::repo::users::delete(&pool, user).await.unwrap();
    sqlx::query("DELETE FROM people WHERE identity_key = ANY($1)")
        .bind(vec![actor, director])
        .execute(&pool)
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "requires PostgreSQL 18"]
async fn migration_only_merges_aliases_from_the_locked_series() {
    use emby_db::repo::{items, users};

    let pool = test_pool_with_size(2).await;
    let suffix = Uuid::new_v4();
    let lib = crate::common::insert_test_library(&pool, &format!("keys-{suffix}"), "tvshows").await;
    let user = users::insert(&pool, &format!("keys-{suffix}"), "", &json!({}), &json!({}))
        .await
        .unwrap();
    let old_alias = format!("episode:tvdb:old-{suffix}:s1:e1");
    let new_alias = format!("episode:tvdb:new-{suffix}:s1:e1");
    let canonical = format!("episode:tmdb:new-{suffix}:s1:e1");
    sqlx::query(
        "INSERT INTO user_item_data (user_id, data_key, play_count) VALUES ($1,$2,1), ($1,$3,2)",
    )
    .bind(user)
    .bind(&old_alias)
    .bind(&new_alias)
    .execute(&pool)
    .await
    .unwrap();

    let mut show = empty_media_insert("Show".into(), "Series", lib);
    show.is_folder = true;
    show.is_synthetic = true;
    show.provider_ids = json!({"Tmdb":format!("old-{suffix}"), "Tvdb":format!("old-{suffix}")});
    let (series, entity, _) = items::insert_with_status(&pool, &show).await.unwrap();
    let mut episode = empty_media_insert("Episode".into(), "Episode", lib);
    episode.series_id = Some(series);
    episode.parent_index_number = Some(1);
    episode.index_number = Some(1);
    episode.path = Some(format!("/{suffix}/episode.mkv"));
    episode.provider_ids = json!({"Tmdb":format!("episode-{suffix}")});

    // The advisory-lock probe sees old providers, then the series FOR SHARE
    // waits for this re-identification to commit.
    let mut writer = pool.begin().await.unwrap();
    sqlx::query("UPDATE media_entities SET provider_ids = $2 WHERE id = $1")
        .bind(entity)
        .bind(json!({"Tmdb":format!("new-{suffix}"), "Tvdb":format!("new-{suffix}")}))
        .execute(&mut *writer)
        .await
        .unwrap();
    let ((), migrated) = tokio::join!(
        commit_after_peer_blocks(writer),
        items::insert_migrated_item(&pool, &episode)
    );
    let (_, episode_entity) = migrated.unwrap();
    let key: String = sqlx::query_scalar("SELECT user_data_key FROM media_entities WHERE id = $1")
        .bind(episode_entity)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(key, canonical);
    let state: Vec<(String, i32)> = sqlx::query_as(
        "SELECT data_key, play_count FROM user_item_data WHERE user_id = $1 ORDER BY play_count",
    )
    .bind(user)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(state, vec![(old_alias, 1), (canonical, 2)]);
    emby_db::repo::libraries::delete(&pool, lib).await.unwrap();
    users::delete(&pool, user).await.unwrap();
}

#[tokio::test]
#[ignore = "requires PostgreSQL 18"]
async fn scanner_skips_renamed_versions_and_replaces_paths_atomically() {
    use emby_db::repo::items;

    let pool = test_pool_with_size(2).await;
    let suffix = Uuid::new_v4();
    let lib = crate::common::insert_test_library(&pool, &format!("paths-{suffix}"), "movies").await;
    let mut row = empty_media_insert("Movie".into(), "Movie", lib);
    let initial = format!("/{suffix}/a.mkv");
    let renamed = format!("/{suffix}/renamed.mkv");
    let missing = format!("/{suffix}/gone.mkv");
    row.path = Some(initial.clone());
    row.source_group = Some("group".into());
    let (first, entity, _) = items::insert_with_status(&pool, &row).await.unwrap();
    row.path = Some(missing.clone());
    let second = items::insert(&pool, &row).await.unwrap();
    let mut writer = pool.begin().await.unwrap();
    sqlx::query("UPDATE media_versions SET path = $2 WHERE id = $1")
        .bind(first)
        .bind(&renamed)
        .execute(&mut *writer)
        .await
        .unwrap();
    let candidates = [
        (first, initial),
        (second, missing.clone()),
        (-1, "absent".into()),
    ];
    let ((), removed) = tokio::join!(
        commit_after_peer_blocks(writer),
        items::delete_many_matching_paths(&pool, &candidates)
    );
    let removed = removed.unwrap();
    assert_eq!(removed.version_ids, vec![second]);
    assert_eq!(removed.media_paths, vec![missing]);
    assert!(removed.entity_ids.is_empty());
    assert_eq!(primary_version(&pool, entity).await, Some(first));

    // A different live path collides only after the old version is deleted.
    let sibling = items::insert(&pool, &row).await.unwrap();
    assert!(
        items::replace_version_with_insert(&pool, first, &row)
            .await
            .is_err()
    );
    assert_eq!(
        items::get_by_id(&pool, first).await.unwrap().unwrap().path,
        Some(renamed.clone())
    );
    row.path = Some(renamed);
    let (replacement, owner, created, cleanup) =
        items::replace_version_with_insert(&pool, first, &row)
            .await
            .unwrap();
    assert_ne!(first, replacement);
    assert_eq!(owner, entity);
    assert!(!created);
    assert_eq!(cleanup.version_ids, vec![first]);
    assert_eq!(primary_version(&pool, entity).await, Some(sibling));
    row.source_group = None;
    let (_, new_entity, created, cleanup) =
        items::replace_version_with_insert(&pool, replacement, &row)
            .await
            .unwrap();
    assert!(created);
    assert_ne!(new_entity, owner);
    assert_eq!(cleanup.version_ids, vec![replacement]);
    emby_db::repo::libraries::delete(&pool, lib).await.unwrap();
}

#[tokio::test]
#[ignore = "requires PostgreSQL 18"]
async fn person_refresh_keeps_concurrent_portraits_and_updates_profile() {
    use emby_db::repo::people;

    let pool = test_pool_with_size(2).await;
    let key = format!("portrait-{}", Uuid::new_v4());
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO people (identity_key, name, image_url)
         VALUES ($1, 'Actor', 'old') RETURNING id",
    )
    .bind(&key)
    .fetch_one(&pool)
    .await
    .unwrap();
    let claims = people::claim_metadata_refreshes(&pool, std::slice::from_ref(&key))
        .await
        .unwrap();
    let observed = &claims[0];
    let mut writer = pool.begin().await.unwrap();
    sqlx::query(
        "UPDATE people SET image_path = 'upload', primary_image_tag = 'admin' WHERE id = $1",
    )
    .bind(id)
    .execute(&mut *writer)
    .await
    .unwrap();
    let profile = people::PersonMetadataRefresh {
        name: "Actor",
        overview: Some("Biography"),
        provider_ids: &json!({}),
        external_urls: &json!([]),
        premiere_date: Some(Utc::now()),
        production_locations: &json!([]),
        image_url: Some("remote"),
        image_path: Some("download"),
        primary_image_tag: Some("provider"),
    };
    let ((), refresh) = tokio::join!(
        commit_after_peer_blocks(writer),
        people::complete_claimed_metadata_refresh(&pool, observed, profile)
    );
    refresh.unwrap();
    let person = people::get_by_id(&pool, id).await.unwrap().unwrap();
    assert_eq!(person.image_path.as_deref(), Some("upload"));
    assert_eq!(person.primary_image_tag.as_deref(), Some("admin"));
    assert_eq!(person.image_url.as_deref(), Some("old"));
    assert_eq!(person.overview.as_deref(), Some("Biography"));
    assert!(person.premiere_date.is_some());
    assert!(person.metadata_refreshed_at.is_some());

    sqlx::query("DELETE FROM people WHERE id = $1")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "requires PostgreSQL 18"]
async fn cast_projection_retries_manual_edits_and_image_updates_return_locked_paths() {
    use emby_db::repo::people::ConditionalLocalImageUpdate::{Stale, Updated};
    use emby_db::repo::{items, people};

    let pool = test_pool_with_size(2).await;
    let suffix = Uuid::new_v4();
    let lib =
        crate::common::insert_test_library(&pool, &format!("people-{suffix}"), "movies").await;
    let key = format!("actor-{suffix}");
    let person: i64 = sqlx::query_scalar(
        "INSERT INTO people (identity_key, name) VALUES ($1, 'Actor') RETURNING id",
    )
    .bind(&key)
    .fetch_one(&pool)
    .await
    .unwrap();
    let mut row = empty_media_insert("Movie".into(), "Movie", lib);
    row.path = Some(format!("/{suffix}/cast.mkv"));
    row.people = json!([{"Name":"Actor", "Id":key, "Role":"Before", "Type":"Actor"}]);
    let (version, entity, _) = items::insert_with_status(&pool, &row).await.unwrap();
    let mut writer = pool.begin().await.unwrap();
    row.people[0]["Role"] = json!("Edited");
    sqlx::query("UPDATE media_entities SET people = $2 WHERE id = $1")
        .bind(entity)
        .bind(&row.people)
        .execute(&mut *writer)
        .await
        .unwrap();
    let ((), refresh) = tokio::join!(
        commit_after_peer_blocks(writer),
        people::cache_item_person_projection(&pool, version)
    );
    refresh.unwrap();
    let stored = items::get_by_id(&pool, version)
        .await
        .unwrap()
        .unwrap()
        .people;
    assert_eq!(stored[0]["Role"], "Edited");
    assert_eq!(stored[0]["PublicId"], person.to_string());

    assert_eq!(
        people::set_local_image_if_unchanged(&pool, &key, None, None, None, "a", "tag-a")
            .await
            .unwrap(),
        Updated(None)
    );
    let mut writer = pool.begin().await.unwrap();
    sqlx::query("UPDATE people SET image_path = 'b', primary_image_tag = 'tag-b' WHERE id = $1")
        .bind(person)
        .execute(&mut *writer)
        .await
        .unwrap();
    let ((), previous) = tokio::join!(
        commit_after_peer_blocks(writer),
        people::set_local_image_by_id(&pool, person, "c", "tag-c")
    );
    assert_eq!(previous.unwrap().as_deref(), Some("b"));
    assert_eq!(
        people::set_local_image_if_unchanged(
            &pool,
            &key,
            Some("c"),
            None,
            Some("tag-b"),
            "stale",
            "stale"
        )
        .await
        .unwrap(),
        Stale
    );
    assert_eq!(
        people::clear_local_image_by_id(&pool, person)
            .await
            .unwrap()
            .as_deref(),
        Some("c")
    );
    emby_db::repo::libraries::delete(&pool, lib).await.unwrap();
    sqlx::query("DELETE FROM people WHERE id = $1")
        .bind(person)
        .execute(&pool)
        .await
        .unwrap();
}
