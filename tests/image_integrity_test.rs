use emby_db::pool::{create_pool, run_migrations};
use uuid::Uuid;

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn missing_image_files_are_pruned_and_item_tags_are_repaired() {
    let database_url = std::env::var("TEST_DATABASE_URL")
        .or_else(|_| std::env::var("DATABASE_URL"))
        .unwrap_or_else(|_| "postgres://linlang:password@localhost:5432/linlang_test".into());
    let pool = create_pool(&database_url, 2)
        .await
        .expect("Cannot connect to test database");
    run_migrations(&pool)
        .await
        .expect("Test database migration failed");

    let library_id = Uuid::new_v4();
    let entity_id = Uuid::new_v4();
    let version_id = Uuid::new_v4();
    let presentation_id = Uuid::new_v4();
    let existing_image_id = Uuid::new_v4();
    let missing_image_id = Uuid::new_v4();
    let existing_path = std::env::temp_dir().join(format!("linlang-image-{existing_image_id}.jpg"));
    let missing_path = std::env::temp_dir().join(format!("linlang-image-{missing_image_id}.jpg"));
    tokio::fs::write(&existing_path, b"image")
        .await
        .expect("Cannot create test image");
    let _ = tokio::fs::remove_file(&missing_path).await;

    sqlx::query("INSERT INTO libraries (id, name, type) VALUES ($1, $2, 'movies')")
        .bind(library_id)
        .bind(format!("Image integrity {library_id}"))
        .execute(&pool)
        .await
        .expect("Cannot create test library");
    sqlx::query(
        r#"INSERT INTO media_entities
           (id, name, type, library_id, image_tags, backdrop_image_tags)
           VALUES ($1, 'Image integrity movie', 'Movie', $2,
                   '{"Primary":"keep"}'::jsonb, '["stale"]'::jsonb)"#,
    )
    .bind(entity_id)
    .bind(library_id)
    .execute(&pool)
    .await
    .expect("Cannot create test media entity");
    sqlx::query("INSERT INTO media_presentations (id, entity_id, library_id) VALUES ($1, $2, $3)")
        .bind(presentation_id)
        .bind(entity_id)
        .bind(library_id)
        .execute(&pool)
        .await
        .expect("Cannot create test presentation");
    sqlx::query(
        r#"INSERT INTO media_versions (id, entity_id, library_id, presentation_id, path)
           VALUES ($1, $2, $3, $4, '/media/image-integrity.mkv')"#,
    )
    .bind(version_id)
    .bind(entity_id)
    .bind(library_id)
    .bind(presentation_id)
    .execute(&pool)
    .await
    .expect("Cannot create test media version");
    sqlx::query(
        r#"INSERT INTO images
           (id, owner_id, owner_type, image_type, image_index, path, tag, size, format)
           VALUES ($1, $2, 'Entity', 'Primary', 0, $3, 'keep', 5, 'jpg'),
                  ($4, $2, 'Entity', 'Backdrop', 0, $5, 'stale', 5, 'jpg')"#,
    )
    .bind(existing_image_id)
    .bind(entity_id)
    .bind(existing_path.to_string_lossy().as_ref())
    .bind(missing_image_id)
    .bind(missing_path.to_string_lossy().as_ref())
    .execute(&pool)
    .await
    .expect("Cannot create test image records");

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
    let database_url = std::env::var("TEST_DATABASE_URL")
        .or_else(|_| std::env::var("DATABASE_URL"))
        .unwrap_or_else(|_| "postgres://linlang:password@localhost:5432/linlang_test".into());
    let pool = create_pool(&database_url, 2)
        .await
        .expect("Cannot connect to test database");
    run_migrations(&pool)
        .await
        .expect("Test database migration failed");

    let library_id = Uuid::new_v4();
    let shared_path = format!("/tmp/linlang-shared-artwork-{}.jpg", Uuid::new_v4());
    sqlx::query("INSERT INTO libraries (id, name, type) VALUES ($1, $2, 'movies')")
        .bind(library_id)
        .bind(format!("Shared artwork {library_id}"))
        .execute(&pool)
        .await
        .expect("Cannot create test library");

    let mut version_ids = Vec::new();
    for index in 0..2 {
        let entity_id = Uuid::new_v4();
        let presentation_id = Uuid::new_v4();
        let version_id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO media_entities (id, name, type, library_id) VALUES ($1, $2, 'Movie', $3)",
        )
        .bind(entity_id)
        .bind(format!("Shared artwork movie {index}"))
        .bind(library_id)
        .execute(&pool)
        .await
        .expect("Cannot create test media entity");
        sqlx::query(
            "INSERT INTO media_presentations (id, entity_id, library_id) VALUES ($1, $2, $3)",
        )
        .bind(presentation_id)
        .bind(entity_id)
        .bind(library_id)
        .execute(&pool)
        .await
        .expect("Cannot create test presentation");
        sqlx::query(
            r#"INSERT INTO media_versions (id, entity_id, library_id, presentation_id, path)
               VALUES ($1, $2, $3, $4, $5)"#,
        )
        .bind(version_id)
        .bind(entity_id)
        .bind(library_id)
        .bind(presentation_id)
        .bind(format!("/media/shared-artwork-{index}.mkv"))
        .execute(&pool)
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
    let database_url = std::env::var("TEST_DATABASE_URL")
        .or_else(|_| std::env::var("DATABASE_URL"))
        .unwrap_or_else(|_| "postgres://linlang:password@localhost:5432/linlang_test".into());
    let pool = create_pool(&database_url, 4)
        .await
        .expect("Cannot connect to test database");
    run_migrations(&pool)
        .await
        .expect("Test database migration failed");

    let library_id = Uuid::new_v4();
    let entity_id = Uuid::new_v4();
    let presentation_id = Uuid::new_v4();
    let first_version = Uuid::new_v4();
    let second_version = Uuid::new_v4();
    sqlx::query("INSERT INTO libraries (id, name, type) VALUES ($1, $2, 'movies')")
        .bind(library_id)
        .bind(format!("Concurrent delete {library_id}"))
        .execute(&pool)
        .await
        .expect("Cannot create test library");
    sqlx::query(
        "INSERT INTO media_entities (id, name, type, library_id) VALUES ($1, 'Concurrent movie', 'Movie', $2)",
    )
    .bind(entity_id)
    .bind(library_id)
    .execute(&pool)
    .await
    .expect("Cannot create test entity");
    sqlx::query(
        r#"INSERT INTO media_presentations (id, entity_id, library_id, source_group)
           VALUES ($1, $2, $3, 'concurrent-group')"#,
    )
    .bind(presentation_id)
    .bind(entity_id)
    .bind(library_id)
    .execute(&pool)
    .await
    .expect("Cannot create test presentation");
    for (index, version_id) in [first_version, second_version].into_iter().enumerate() {
        sqlx::query(
            r#"INSERT INTO media_versions
                   (id, entity_id, library_id, presentation_id, path, source_group)
               VALUES ($1, $2, $3, $4, $5, 'concurrent-group')"#,
        )
        .bind(version_id)
        .bind(entity_id)
        .bind(library_id)
        .bind(presentation_id)
        .bind(format!("/media/concurrent-delete-{index}.mkv"))
        .execute(&pool)
        .await
        .expect("Cannot create test media version");
    }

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
    let database_url = std::env::var("TEST_DATABASE_URL")
        .or_else(|_| std::env::var("DATABASE_URL"))
        .unwrap_or_else(|_| "postgres://linlang:password@localhost:5432/linlang_test".into());
    let pool = emby_db::pool::create_pool(&database_url, 8)
        .await
        .expect("Cannot connect to test database");
    emby_db::pool::run_migrations(&pool)
        .await
        .expect("Test database migration failed");

    // 1. Concurrent swap_owner_image_index on the same entity must not collide
    //    on i32::MIN and must keep media_entities.backdrop_image_tags synced.
    let library_id = Uuid::new_v4();
    let entity_id = Uuid::new_v4();
    sqlx::query("INSERT INTO libraries (id, name, type) VALUES ($1, $2, 'movies')")
        .bind(library_id)
        .bind(format!("Image cascade {library_id}"))
        .execute(&pool)
        .await
        .expect("Cannot create test library");
    sqlx::query(
        "INSERT INTO media_entities (id, name, type, library_id) VALUES ($1, 'Swap Movie', 'Movie', $2)",
    )
    .bind(entity_id)
    .bind(library_id)
    .execute(&pool)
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
