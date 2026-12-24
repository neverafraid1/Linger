use emby_db::repo::{episode_catalog, items, libraries, users};
use serde_json::json;
use uuid::Uuid;

use crate::common::{TestApp, empty_media_insert, insert_test_library, test_pool, unique_tmdb_id};

#[tokio::test]
#[ignore = "requires PostgreSQL 18"]
async fn invalid_identification_preserves_series_descendants_and_catalog() {
    let app = TestApp::spawn().await;
    let pool = test_pool().await;
    let suffix = Uuid::new_v4().simple().to_string();
    let (admin, token, _) = app
        .create_and_login_user(&pool, &format!("identify-{suffix}"), true)
        .await;
    let library = insert_test_library(&pool, &format!("Catalog {suffix}"), "tvshows").await;
    let tmdb = unique_tmdb_id().to_string();
    let mut series = empty_media_insert(format!("Show {suffix}"), "Series", library);
    series.is_synthetic = true;
    series.is_folder = true;
    series.provider_ids = json!({ "Tmdb": tmdb });
    let (series_id, series_entity) = items::insert_migrated_item(&pool, &series).await.unwrap();

    let mut episode = empty_media_insert("Pilot".into(), "Episode", library);
    episode.path = Some(format!("/media/{suffix}/pilot.mkv"));
    episode.series_id = Some(series_id);
    episode.parent_id = Some(series_id);
    episode.parent_index_number = Some(1);
    episode.index_number = Some(1);
    episode.provider_ids = json!({ "Tmdb": format!("{tmdb}:1:1") });
    let (episode_id, episode_entity) = items::insert_migrated_item(&pool, &episode).await.unwrap();
    episode_catalog::replace_series_catalog(
        &pool,
        series_id,
        "Tmdb",
        &[episode_catalog::RemoteEpisodeCatalogEntry {
            season_number: 1,
            episode_number: 2,
            name: Some("Unaired".into()),
            overview: None,
            premiere_date: None,
            production_year: None,
        }],
    )
    .await
    .unwrap();

    for ids in [
        json!({ "Tmdb": "" }),
        json!({ "Tmdb": "   " }),
        json!({ "Unsupported": "123" }),
        json!({ "Tmdb": 123 }),
    ] {
        let response = app
            .post_auth(&format!("/Items/RemoteSearch/Apply/{series_id}"), &token)
            .json(&json!({ "ProviderIds": ids }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 400, "ProviderIds = {ids}");
    }

    // Resolve by the canonical bindings as well as checking the stored JSON.
    let show =
        items::find_canonical_entity_row_by_provider(&pool, library, "Series", "Tmdb", &tmdb)
            .await
            .unwrap()
            .unwrap();
    assert_eq!((show.id, show.entity_id), (series_id, series_entity));
    assert_eq!(show.provider_ids, series.provider_ids);
    let child = items::find_canonical_entity_row_by_provider(
        &pool,
        library,
        "Episode",
        "Tmdb",
        &format!("{tmdb}:1:1"),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!((child.id, child.entity_id), (episode_id, episode_entity));
    assert_eq!(child.provider_ids, episode.provider_ids);
    let catalog = episode_catalog::get_for_series_ids(&pool, &[series_id])
        .await
        .unwrap();
    assert_eq!(catalog.len(), 1);
    assert_eq!(catalog[0].provider, "Tmdb");
    assert_eq!(
        (catalog[0].season_number, catalog[0].episode_number),
        (1, 2)
    );
    assert_eq!(catalog[0].name.as_deref(), Some("Unaired"));

    libraries::delete(&pool, library).await.unwrap();
    users::delete(&pool, admin).await.unwrap();
}

#[tokio::test]
#[ignore = "requires PostgreSQL 18"]
async fn applying_series_ids_to_unnumbered_children_preserves_distinct_entities() {
    let app = TestApp::spawn().await;
    let pool = test_pool().await;
    let suffix = Uuid::new_v4().simple().to_string();
    let (admin, token, _) = app
        .create_and_login_user(&pool, &format!("numbering-{suffix}"), true)
        .await;
    let library = insert_test_library(&pool, &format!("Children {suffix}"), "tvshows").await;
    let mut series = empty_media_insert(format!("Show {suffix}"), "Series", library);
    series.is_folder = true;
    series.is_synthetic = true;
    series.provider_ids = json!({ "Tmdb": unique_tmdb_id().to_string() });
    let series_id = items::insert(&pool, &series).await.unwrap();

    let mut children = Vec::new();
    for (kind, name) in [("Episode", "A"), ("Episode", "B"), ("Season", "Unknown")] {
        let mut item = empty_media_insert(name.into(), kind, library);
        item.parent_id = Some(series_id);
        item.series_id = Some(series_id);
        item.is_folder = kind == "Season";
        item.is_synthetic = item.is_folder;
        if kind == "Episode" {
            item.path = Some(format!("/media/{suffix}/{name}.mkv"));
        }
        let (id, entity, _) = items::insert_with_status(&pool, &item).await.unwrap();
        children.push((id, entity));
    }
    assert_ne!(children[0].1, children[1].1);
    for &(id, _) in &children {
        let response = app
            .post_auth(&format!("/Items/RemoteSearch/Apply/{id}"), &token)
            .json(&json!({
                "SearchResultType": "Series",
                "ProviderIds": series.provider_ids
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 400, "child {id}");
    }
    for (id, entity) in children {
        let child = items::get_by_id(&pool, id).await.unwrap().unwrap();
        assert_eq!(child.entity_id, entity);
        assert_eq!(child.provider_ids, json!({}));
    }

    libraries::delete(&pool, library).await.unwrap();
    users::delete(&pool, admin).await.unwrap();
}
