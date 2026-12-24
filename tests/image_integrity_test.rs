use crate::common::{test_pool, test_pool_with_size};
use emby_db::repo::{images, libraries};
use uuid::Uuid;

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn missing_image_files_are_pruned_and_item_tags_are_repaired() {
    let pool = test_pool().await;

    let suffix = Uuid::new_v4().simple().to_string();
    let existing_path = std::env::temp_dir().join(format!("linlang-image-existing-{suffix}.jpg"));
    let missing_path = std::env::temp_dir().join(format!("linlang-image-missing-{suffix}.jpg"));
    tokio::fs::write(&existing_path, b"image")
        .await
        .expect("Cannot create test image");
    let _ = tokio::fs::remove_file(&missing_path).await;

    let library_id: i64 =
        sqlx::query_scalar("INSERT INTO libraries (name, type) VALUES ($1, 'movies') RETURNING id")
            .bind(format!("Image integrity {suffix}"))
            .fetch_one(&pool)
            .await
            .expect("Cannot create test library");
    let entity_id: i64 = sqlx::query_scalar(
        r#"INSERT INTO media_entities
           (name, type, library_id, image_tags, backdrop_image_tags)
           VALUES ('Image integrity movie', 'Movie', $1,
                   '{"Primary":"keep"}'::jsonb, '["stale"]'::jsonb)
           RETURNING id"#,
    )
    .bind(library_id)
    .fetch_one(&pool)
    .await
    .expect("Cannot create test media entity");
    let presentation_id: i64 = sqlx::query_scalar(
        "INSERT INTO media_presentations (entity_id, library_id) VALUES ($1, $2) RETURNING id",
    )
    .bind(entity_id)
    .bind(library_id)
    .fetch_one(&pool)
    .await
    .expect("Cannot create test presentation");
    let _version_id: i64 = sqlx::query_scalar(
        r#"INSERT INTO media_versions (entity_id, library_id, presentation_id, path)
           VALUES ($1, $2, $3, '/media/image-integrity.mkv')
           RETURNING id"#,
    )
    .bind(entity_id)
    .bind(library_id)
    .bind(presentation_id)
    .fetch_one(&pool)
    .await
    .expect("Cannot create test media version");
    let existing_image_id: i64 = sqlx::query_scalar(
        r#"INSERT INTO images
           (owner_id, owner_type, image_type, image_index, path, tag, size, format)
           VALUES ($1, 'Entity', 'Primary', 0, $2, 'keep', 5, 'jpg')
           RETURNING id"#,
    )
    .bind(entity_id)
    .bind(existing_path.to_string_lossy().as_ref())
    .fetch_one(&pool)
    .await
    .expect("Cannot create existing test image record");
    let missing_image_id: i64 = sqlx::query_scalar(
        r#"INSERT INTO images
           (owner_id, owner_type, image_type, image_index, path, tag, size, format)
           VALUES ($1, 'Entity', 'Backdrop', 0, $2, 'stale', 5, 'jpg')
           RETURNING id"#,
    )
    .bind(entity_id)
    .bind(missing_path.to_string_lossy().as_ref())
    .fetch_one(&pool)
    .await
    .expect("Cannot create missing test image record");

    emby_db::repo::images::prune_missing_files_for_entity(&pool, entity_id)
        .await
        .expect("Image reconciliation failed");

    let missing_exists: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM images WHERE id = $1)")
            .bind(missing_image_id)
            .fetch_one(&pool)
            .await
            .expect("Cannot query missing image");
    let existing_exists: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM images WHERE id = $1)")
            .bind(existing_image_id)
            .fetch_one(&pool)
            .await
            .expect("Cannot query existing image");
    let (image_tags, backdrop_tags): (serde_json::Value, serde_json::Value) =
        sqlx::query_as("SELECT image_tags, backdrop_image_tags FROM media_entities WHERE id = $1")
            .bind(entity_id)
            .fetch_one(&pool)
            .await
            .expect("Cannot query repaired image tags");

    assert!(!missing_exists);
    assert!(existing_exists);
    assert_eq!(image_tags, serde_json::json!({"Primary": "keep"}));
    assert_eq!(backdrop_tags, serde_json::json!([]));

    sqlx::query("DELETE FROM libraries WHERE id = $1")
        .bind(library_id)
        .execute(&pool)
        .await
        .expect("Cannot remove test library");
    tokio::fs::remove_file(existing_path)
        .await
        .expect("Cannot remove test image");
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn batch_media_deletion_reclaims_artwork_only_after_the_last_owner() {
    let pool = test_pool().await;

    let suffix = Uuid::new_v4().simple().to_string();
    let shared_path = format!("/tmp/linlang-shared-artwork-{suffix}.jpg");
    let library_id: i64 =
        sqlx::query_scalar("INSERT INTO libraries (name, type) VALUES ($1, 'movies') RETURNING id")
            .bind(format!("Shared artwork {suffix}"))
            .fetch_one(&pool)
            .await
            .expect("Cannot create test library");

    let mut version_ids = Vec::new();
    for index in 0..2 {
        let entity_id: i64 = sqlx::query_scalar(
            "INSERT INTO media_entities (name, type, library_id) VALUES ($1, 'Movie', $2) RETURNING id",
        )
        .bind(format!("Shared artwork movie {index}"))
        .bind(library_id)
        .fetch_one(&pool)
        .await
        .expect("Cannot create test media entity");
        let presentation_id: i64 = sqlx::query_scalar(
            "INSERT INTO media_presentations (entity_id, library_id) VALUES ($1, $2) RETURNING id",
        )
        .bind(entity_id)
        .bind(library_id)
        .fetch_one(&pool)
        .await
        .expect("Cannot create test presentation");
        let version_id: i64 = sqlx::query_scalar(
            r#"INSERT INTO media_versions (entity_id, library_id, presentation_id, path)
               VALUES ($1, $2, $3, $4)
               RETURNING id"#,
        )
        .bind(entity_id)
        .bind(library_id)
        .bind(presentation_id)
        .bind(format!("/media/shared-artwork-{index}.mkv"))
        .fetch_one(&pool)
        .await
        .expect("Cannot create test media version");
        sqlx::query(
            r#"INSERT INTO images
               (owner_id, owner_type, image_type, image_index, path, tag, size, format)
               VALUES ($1, 'Entity', 'Primary', 0, $2, $3, 5, 'jpg')"#,
        )
        .bind(entity_id)
        .bind(&shared_path)
        .bind(format!("shared-{index}"))
        .execute(&pool)
        .await
        .expect("Cannot create shared image record");
        version_ids.push(version_id);
    }

    let first_cleanup = emby_db::repo::items::delete_many(&pool, &version_ids[..1])
        .await
        .expect("Cannot delete first media version");
    assert!(first_cleanup.image_paths.is_empty());

    let final_cleanup = emby_db::repo::items::delete_many(&pool, &version_ids[1..])
        .await
        .expect("Cannot delete final media version");
    assert_eq!(final_cleanup.image_paths, vec![shared_path]);

    sqlx::query("DELETE FROM libraries WHERE id = $1")
        .bind(library_id)
        .execute(&pool)
        .await
        .expect("Cannot remove test library");
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn concurrent_version_deletions_do_not_leave_a_canonical_entity_orphan() {
    let pool = test_pool().await;

    let suffix = Uuid::new_v4().simple().to_string();
    let library_id: i64 =
        sqlx::query_scalar("INSERT INTO libraries (name, type) VALUES ($1, 'movies') RETURNING id")
            .bind(format!("Concurrent delete {suffix}"))
            .fetch_one(&pool)
            .await
            .expect("Cannot create test library");
    let entity_id: i64 = sqlx::query_scalar(
        "INSERT INTO media_entities (name, type, library_id) VALUES ('Concurrent movie', 'Movie', $1) RETURNING id",
    )
    .bind(library_id)
    .fetch_one(&pool)
    .await
    .expect("Cannot create test entity");
    let presentation_id: i64 = sqlx::query_scalar(
        r#"INSERT INTO media_presentations (entity_id, library_id, source_group)
           VALUES ($1, $2, 'concurrent-group')
           RETURNING id"#,
    )
    .bind(entity_id)
    .bind(library_id)
    .fetch_one(&pool)
    .await
    .expect("Cannot create test presentation");
    let mut versions = Vec::new();
    for index in 0..2 {
        let version_id: i64 = sqlx::query_scalar(
            r#"INSERT INTO media_versions
                   (entity_id, library_id, presentation_id, path, source_group)
               VALUES ($1, $2, $3, $4, 'concurrent-group')
               RETURNING id"#,
        )
        .bind(entity_id)
        .bind(library_id)
        .bind(presentation_id)
        .bind(format!("/media/concurrent-delete-{index}.mkv"))
        .fetch_one(&pool)
        .await
        .expect("Cannot create test media version");
        versions.push(version_id);
    }
    let (first_version, second_version) = (versions[0], versions[1]);

    let first_pool = pool.clone();
    let second_pool = pool.clone();
    let (first, second) = tokio::join!(
        emby_db::repo::items::delete(&first_pool, first_version),
        emby_db::repo::items::delete(&second_pool, second_version),
    );
    first.expect("Cannot delete first version");
    second.expect("Cannot delete second version");

    let entity_exists: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM media_entities WHERE id = $1)")
            .bind(entity_id)
            .fetch_one(&pool)
            .await
            .expect("Cannot verify canonical entity cleanup");
    assert!(!entity_exists);

    sqlx::query("DELETE FROM libraries WHERE id = $1")
        .bind(library_id)
        .execute(&pool)
        .await
        .expect("Cannot remove test library");
}

#[tokio::test]
#[ignore = "requires PostgreSQL (run with --include-ignored)"]
async fn parent_deletions_clean_polymorphic_images_and_concurrent_image_swaps_do_not_collide() {
    let pool = test_pool_with_size(8).await;

    // 1. Concurrent swap_owner_image_index on the same entity must not collide
    //    on i32::MIN and must keep media_entities.backdrop_image_tags synced.
    let suffix = Uuid::new_v4().simple().to_string();
    let library_id: i64 =
        sqlx::query_scalar("INSERT INTO libraries (name, type) VALUES ($1, 'movies') RETURNING id")
            .bind(format!("Image cascade {suffix}"))
            .fetch_one(&pool)
            .await
            .expect("Cannot create test library");
    let entity_id: i64 = sqlx::query_scalar(
        "INSERT INTO media_entities (name, type, library_id) VALUES ('Swap Movie', 'Movie', $1) RETURNING id",
    )
    .bind(library_id)
    .fetch_one(&pool)
    .await
    .expect("Cannot create test entity");

    for index in 0..4i32 {
        emby_db::repo::images::upsert_owner_image(
            &pool,
            "Entity",
            entity_id,
            "Backdrop",
            index,
            &format!("/cache/swap-{entity_id}-{index}.jpg"),
            &format!("tag-{index}"),
            Some(1920),
            Some(1080),
            128,
            "jpeg",
        )
        .await
        .expect("Cannot insert backdrop image");
    }

    let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(2));
    let p1 = pool.clone();
    let b1 = std::sync::Arc::clone(&barrier);
    let swap1 = tokio::spawn(async move {
        b1.wait().await;
        emby_db::repo::images::swap_owner_image_index(&p1, "Entity", entity_id, "Backdrop", 0, 1)
            .await
    });
    let p2 = pool.clone();
    let b2 = std::sync::Arc::clone(&barrier);
    let swap2 = tokio::spawn(async move {
        b2.wait().await;
        emby_db::repo::images::swap_owner_image_index(&p2, "Entity", entity_id, "Backdrop", 2, 3)
            .await
    });
    let (r1, r2) = tokio::join!(swap1, swap2);
    assert!(r1.unwrap().unwrap());
    assert!(r2.unwrap().unwrap());

    let backdrop_tags: serde_json::Value =
        sqlx::query_scalar("SELECT backdrop_image_tags FROM media_entities WHERE id = $1")
            .bind(entity_id)
            .fetch_one(&pool)
            .await
            .expect("Cannot read synced backdrop tags");
    assert_eq!(
        backdrop_tags,
        serde_json::json!(["tag-1", "tag-0", "tag-3", "tag-2"])
    );

    // 2. Deleting a library removes both 'Library' and child 'Entity' images.
    emby_db::repo::images::upsert_owner_image(
        &pool,
        "Library",
        library_id,
        "Primary",
        0,
        &format!("/cache/lib-{library_id}.jpg"),
        "lib-tag",
        Some(500),
        Some(500),
        64,
        "jpeg",
    )
    .await
    .expect("Cannot insert library image");

    let removed_lib_paths = emby_db::repo::libraries::delete(&pool, library_id)
        .await
        .expect("Cannot delete test library");
    assert_eq!(removed_lib_paths.len(), 5);
    let remaining_lib_images: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM images WHERE (owner_type = 'Library' AND owner_id = $1) OR (owner_type = 'Entity' AND owner_id = $2)",
    )
    .bind(library_id)
    .bind(entity_id)
    .fetch_one(&pool)
    .await
    .expect("Cannot count remaining library images");
    assert_eq!(remaining_lib_images, 0);

    // 3. Deleting a collection removes its polymorphic 'Collection' images.
    let collection_id = emby_db::repo::collections::insert_with_items(
        &pool,
        &format!("Test Collection {}", Uuid::new_v4()),
        None,
        &[],
        false,
    )
    .await
    .expect("Cannot create collection");
    emby_db::repo::images::upsert_owner_image(
        &pool,
        "Collection",
        collection_id,
        "Primary",
        0,
        &format!("/cache/col-{collection_id}.jpg"),
        "col-tag",
        Some(500),
        Some(750),
        64,
        "jpeg",
    )
    .await
    .expect("Cannot insert collection image");
    let removed_col_paths = emby_db::repo::collections::delete(&pool, collection_id)
        .await
        .expect("Cannot delete collection");
    assert_eq!(removed_col_paths.len(), 1);
}

async fn insert_image_test_library(pool: &sqlx::PgPool) -> i64 {
    sqlx::query_scalar("INSERT INTO libraries (name, type) VALUES ($1, 'movies') RETURNING id")
        .bind(format!("Image dimensions {}", Uuid::new_v4()))
        .fetch_one(pool)
        .await
        .expect("Cannot create test library")
}

async fn insert_image_test_version(
    pool: &sqlx::PgPool,
    library_id: i64,
    item_type: &str,
) -> (i64, i64) {
    let entity_id: i64 = sqlx::query_scalar(
        "INSERT INTO media_entities (name, type, library_id) VALUES ($1, $2, $3) RETURNING id",
    )
    .bind(format!("Image target {item_type}"))
    .bind(item_type)
    .bind(library_id)
    .fetch_one(pool)
    .await
    .expect("Cannot create test entity");
    let presentation_id: i64 = sqlx::query_scalar(
        "INSERT INTO media_presentations (entity_id, library_id) VALUES ($1, $2) RETURNING id",
    )
    .bind(entity_id)
    .bind(library_id)
    .fetch_one(pool)
    .await
    .expect("Cannot create test presentation");
    let version_id = sqlx::query_scalar(
        r#"INSERT INTO media_versions (entity_id, library_id, presentation_id, path)
           VALUES ($1, $2, $3, $4) RETURNING id"#,
    )
    .bind(entity_id)
    .bind(library_id)
    .bind(presentation_id)
    .bind(format!("/media/image-target-{entity_id}.mkv"))
    .fetch_one(pool)
    .await
    .expect("Cannot create test version");
    (entity_id, version_id)
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn media_version_image_target_joins_ownership_and_image_in_one_query() {
    let pool = test_pool().await;
    let library_id = insert_image_test_library(&pool).await;
    let (movie_id, movie_version) = insert_image_test_version(&pool, library_id, "Movie").await;
    let (season_id, season_version) = insert_image_test_version(&pool, library_id, "Season").await;
    let path = format!("/cache/image-target-{movie_id}.jpg");
    let image_id: i64 = sqlx::query_scalar(
        r#"INSERT INTO images
           (owner_id, owner_type, image_type, image_index, path, tag, width, height, size, format)
           VALUES ($1, 'Entity', 'Primary', 0, $2, 'poster', 600, 900, 128, 'jpg')
           RETURNING id"#,
    )
    .bind(movie_id)
    .bind(&path)
    .fetch_one(&pool)
    .await
    .expect("Cannot create movie poster");

    let library_ids = libraries::list_ids(&pool).await.unwrap();
    assert!(library_ids.contains(&library_id));
    let movie = images::get_media_version_image_target(&pool, movie_version, "Primary", 0)
        .await
        .unwrap()
        .expect("Missing movie target");
    assert_eq!(movie.entity_id, movie_id);
    assert_eq!(movie.library_id, library_id);
    assert_eq!(movie.item_type, "Movie");
    let image = movie.image.expect("Missing movie poster");
    assert_eq!(image.id, image_id);
    assert_eq!(image.item_id, movie_id);
    assert_eq!(image.owner_type.as_deref(), Some("Entity"));
    assert_eq!(image.image_type, "Primary");
    assert_eq!(image.image_index, 0);
    assert_eq!(image.path, path);
    assert_eq!(image.tag, "poster");
    assert_eq!((image.width, image.height), (Some(600), Some(900)));

    let season = images::get_media_version_image_target(&pool, season_version, "Primary", 0)
        .await
        .unwrap()
        .expect("Missing season target");
    assert_eq!(season.entity_id, season_id);
    assert_eq!(season.library_id, library_id);
    assert_eq!(season.item_type, "Season");
    assert!(season.image.is_none());
    assert!(
        images::get_media_version_image_target(&pool, -1, "Primary", 0)
            .await
            .unwrap()
            .is_none()
    );

    libraries::delete(&pool, library_id).await.unwrap();
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn backfill_dimensions_if_missing_updates_null_once_and_skips_concurrent_replacement() {
    let pool = test_pool().await;
    let library_id = insert_image_test_library(&pool).await;
    let path = format!("/cache/image-backfill-{library_id}.jpg");
    let image_id: i64 = sqlx::query_scalar(
        r#"INSERT INTO images
           (owner_id, owner_type, image_type, image_index, path, tag, width, height, size, format)
           VALUES ($1, 'Library', 'Primary', 0, $2, 'current', NULL, NULL, 128, 'jpg')
           RETURNING id"#,
    )
    .bind(library_id)
    .bind(&path)
    .fetch_one(&pool)
    .await
    .expect("Cannot create image with missing dimensions");
    let dimensions = || {
        sqlx::query_as::<_, (Option<i32>, Option<i32>)>(
            "SELECT width, height FROM images WHERE id = $1",
        )
        .bind(image_id)
        .fetch_one(&pool)
    };

    for (tag, expected_path, width, height) in [
        ("stale", path.as_str(), 1000, 1500),
        ("current", "/cache/replaced.jpg", 1000, 1500),
        ("current", path.as_str(), 0, 1500),
        ("current", path.as_str(), 1000, -1),
    ] {
        let updated = images::backfill_dimensions_if_missing(
            &pool,
            image_id,
            tag,
            expected_path,
            width,
            height,
        )
        .await
        .unwrap();
        assert!(!updated);
        assert_eq!(dimensions().await.unwrap(), (None, None));
    }

    assert!(
        images::backfill_dimensions_if_missing(&pool, image_id, "current", &path, 1000, 1500)
            .await
            .unwrap()
    );
    assert_eq!(dimensions().await.unwrap(), (Some(1000), Some(1500)));
    assert!(
        !images::backfill_dimensions_if_missing(&pool, image_id, "current", &path, 500, 750)
            .await
            .unwrap()
    );
    assert_eq!(dimensions().await.unwrap(), (Some(1000), Some(1500)));

    sqlx::query("UPDATE images SET height = NULL WHERE id = $1")
        .bind(image_id)
        .execute(&pool)
        .await
        .unwrap();
    assert!(
        images::backfill_dimensions_if_missing(&pool, image_id, "current", &path, 500, 750)
            .await
            .unwrap()
    );
    assert_eq!(dimensions().await.unwrap(), (Some(1000), Some(750)));

    libraries::delete(&pool, library_id).await.unwrap();
}
