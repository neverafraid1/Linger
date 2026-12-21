//! LibraryService、VirtualFolders、Browse 端点集成测试

use crate::common::TestApp;

// ── LibraryService ────────────────────────────────────────────────────────────

/// POST /Library/Refresh — 需要管理员认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_library_refresh_requires_admin() {
    let app = TestApp::spawn().await;
    let resp = app.post("/Library/Refresh").send().await.unwrap();
    assert_eq!(resp.status(), 401);
}

/// GET /Library/MediaFolders — 需要认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_library_media_folders_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app.get("/Library/MediaFolders").send().await.unwrap();
    assert_eq!(resp.status(), 401);
}

/// GET /Library/PhysicalPaths — 需要管理员认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_library_physical_paths_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app.get("/Library/PhysicalPaths").send().await.unwrap();
    assert_eq!(resp.status(), 401);
}

/// GET /Library/SelectableMediaFolders — 需要管理员认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_library_selectable_folders_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app
        .get("/Library/SelectableMediaFolders")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

/// POST /Library/Media/Updated — Emby requires an authenticated user.
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_library_media_updated_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app
        .post("/Library/Media/Updated")
        .json(&serde_json::json!({ "Updates": [] }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

/// POST /Library/Movies/Added — 需要管理员认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_library_movies_added_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app
        .post("/Library/Movies/Added")
        .json(&serde_json::json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

/// POST /Library/Series/Added — 需要管理员认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_library_series_added_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app
        .post("/Library/Series/Added")
        .json(&serde_json::json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

// ── VirtualFolders ────────────────────────────────────────────────────────────

/// GET /Library/VirtualFolders/Query — 需要管理员认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_list_virtual_folders_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app
        .get("/Library/VirtualFolders/Query")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

/// POST /Library/VirtualFolders — 需要管理员认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_create_virtual_folder_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app
        .post("/Library/VirtualFolders")
        .json(&serde_json::json!({ "Name": "Movies", "CollectionType": "movies" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

/// POST /Library/VirtualFolders/Name — 需要管理员认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_rename_virtual_folder_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app
        .post("/Library/VirtualFolders/Name")
        .json(&serde_json::json!({ "Id": uuid::Uuid::new_v4(), "NewName": "Renamed" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

/// POST /Library/VirtualFolders/Paths — 需要管理员认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_add_virtual_folder_path_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app
        .post("/Library/VirtualFolders/Paths")
        .json(&serde_json::json!({ "Id": uuid::Uuid::new_v4(), "Path": "/media/movies" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

/// POST /Library/VirtualFolders/LibraryOptions — 需要管理员认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_update_library_options_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app
        .post("/Library/VirtualFolders/LibraryOptions")
        .json(&serde_json::json!({ "Id": uuid::Uuid::new_v4(), "LibraryOptions": {} }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

// ── Browse / TvShows ──────────────────────────────────────────────────────────

/// GET /Movies/Recommendations — 需要认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_movie_recommendations_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app.get("/Movies/Recommendations").send().await.unwrap();
    assert_eq!(resp.status(), 401);
}

/// GET /Shows/NextUp — 需要认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_shows_next_up_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app.get("/Shows/NextUp").send().await.unwrap();
    assert_eq!(resp.status(), 401);
}

/// GET /Shows/Missing — 需要认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_shows_missing_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app.get("/Shows/Missing").send().await.unwrap();
    assert_eq!(resp.status(), 401);
}

/// GET /Shows/Upcoming — 需要认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_shows_upcoming_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app.get("/Shows/Upcoming").send().await.unwrap();
    assert_eq!(resp.status(), 401);
}

/// GET /Shows/{id}/Seasons — 需要认证，无效 UUID → 401（先验证 auth）
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_shows_seasons_requires_auth() {
    let app = TestApp::spawn().await;
    let sid = uuid::Uuid::new_v4();
    let resp = app
        .get(&format!("/Shows/{sid}/Seasons"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

/// GET /Shows/{id}/Episodes — 需要认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_shows_episodes_requires_auth() {
    let app = TestApp::spawn().await;
    let sid = uuid::Uuid::new_v4();
    let resp = app
        .get(&format!("/Shows/{sid}/Episodes"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

/// GET /Users/{user_id}/Suggestions — 需要认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_user_suggestions_requires_auth() {
    let app = TestApp::spawn().await;
    let uid = uuid::Uuid::new_v4();
    let resp = app
        .get(&format!("/Users/{uid}/Suggestions"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

// ── UserViews ─────────────────────────────────────────────────────────────────

/// GET /Users/{user_id}/Views — 需要认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_user_views_requires_auth() {
    let app = TestApp::spawn().await;
    let uid = uuid::Uuid::new_v4();
    let resp = app
        .get(&format!("/Users/{uid}/Views"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

/// GET /Users/{user_id}/HomeSections — 需要认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_user_home_sections_requires_auth() {
    let app = TestApp::spawn().await;
    let uid = uuid::Uuid::new_v4();
    let resp = app
        .get(&format!("/Users/{uid}/HomeSections"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

/// GET /Users/{user_id}/Sections/{section_id}/Items — 需要认证
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_user_section_items_requires_auth() {
    let app = TestApp::spawn().await;
    let uid = uuid::Uuid::new_v4();
    let sid = uuid::Uuid::new_v4();
    let resp = app
        .get(&format!("/Users/{uid}/Sections/{sid}/Items"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn concurrent_user_and_library_jsonb_updates_preserve_all_fields() {
    let database_url = std::env::var("DATABASE_URL")
        .unwrap_or_else(|_| "postgres://linger:password@localhost:5432/linger_test".into());
    let pool = emby_db::pool::create_pool(&database_url, 8)
        .await
        .expect("Cannot connect to test database");
    emby_db::pool::run_migrations(&pool)
        .await
        .expect("Test database migration failed");
    let suffix = uuid::Uuid::new_v4().simple().to_string();

    let user_id = emby_db::repo::users::insert(
        &pool,
        &format!("jsonb-lock-{suffix}"),
        "",
        &serde_json::json!({}),
        &serde_json::json!({}),
    )
    .await
    .unwrap();

    let library_id = emby_db::repo::libraries::insert(
        &pool,
        &format!("jsonb-lib-{suffix}"),
        "movies",
        &serde_json::json!([]),
        &serde_json::json!({}),
    )
    .await
    .unwrap();

    let mut user_handles = Vec::new();
    for idx in 0..8 {
        let pool = pool.clone();
        user_handles.push(tokio::spawn(async move {
            emby_db::repo::users::update_configuration_with(&pool, user_id, move |config| {
                config
                    .as_object_mut()
                    .unwrap()
                    .insert(format!("key_{idx}"), serde_json::json!(idx));
            })
            .await
            .unwrap()
        }));
    }
    for handle in user_handles {
        assert!(handle.await.unwrap());
    }

    let user = emby_db::repo::users::get_by_id(&pool, user_id)
        .await
        .unwrap()
        .unwrap();
    let user_config = user.configuration.as_object().unwrap();
    for idx in 0..8 {
        assert_eq!(
            user_config.get(&format!("key_{idx}")),
            Some(&serde_json::json!(idx))
        );
    }

    let mut lib_handles = Vec::new();
    for idx in 0..8 {
        let pool = pool.clone();
        lib_handles.push(tokio::spawn(async move {
            emby_db::repo::libraries::update_locked_with(&pool, library_id, move |locked| {
                let mut paths = locked.paths.as_array().cloned().unwrap_or_default();
                paths.push(serde_json::json!(format!("/media/path_{idx}")));
                let mut options = locked.options.clone();
                options
                    .as_object_mut()
                    .unwrap()
                    .insert(format!("opt_{idx}"), serde_json::json!(true));
                Ok(Some((Some(serde_json::Value::Array(paths)), Some(options))))
            })
            .await
            .unwrap()
        }));
    }
    for handle in lib_handles {
        assert_eq!(handle.await.unwrap(), Some(true));
    }

    let library = emby_db::repo::libraries::get_by_id(&pool, library_id)
        .await
        .unwrap()
        .unwrap();
    let paths: std::collections::HashSet<&str> = library
        .paths
        .as_array()
        .unwrap()
        .iter()
        .filter_map(serde_json::Value::as_str)
        .collect();
    let options = library.options.as_object().unwrap();
    assert_eq!(paths.len(), 8);
    for idx in 0..8 {
        assert!(paths.contains(format!("/media/path_{idx}").as_str()));
        assert_eq!(
            options.get(&format!("opt_{idx}")),
            Some(&serde_json::json!(true))
        );
    }

    emby_db::repo::libraries::delete(&pool, library_id)
        .await
        .unwrap();
    emby_db::repo::users::delete(&pool, user_id).await.unwrap();
}
