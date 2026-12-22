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
        .unwrap_or_else(|_| "postgres://linlang:password@localhost:5432/linlang_test".into());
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

/// GET/POST /Linlang/Enhancements — 需要管理员认证，默认关闭入库探测媒体信息与远程 STRM 探测，
/// 更新后同时持久化全局并发限流与各媒体库增强开关。
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn enhancements_endpoint_persists_global_and_library_toggles() {
    let app = TestApp::spawn().await;
    let db_url = std::env::var("TEST_DATABASE_URL")
        .or_else(|_| std::env::var("DATABASE_URL"))
        .unwrap_or_else(|_| "postgres://linlang:password@localhost:5432/linlang_test".into());
    let pool = emby_db::pool::create_pool(&db_url, 4)
        .await
        .expect("Cannot connect to test database");
    emby_db::pool::run_migrations(&pool)
        .await
        .expect("Test database migration failed");

    // 1. Requires admin authentication
    let unauth = app.get("/Linlang/Enhancements").send().await.unwrap();
    assert_eq!(unauth.status(), 401);

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let username = format!("enh-admin-{suffix}");
    let user_id = emby_db::repo::users::insert(
        &pool,
        &username,
        "",
        &serde_json::json!({ "IsAdministrator": true, "EnableAllFolders": true }),
        &serde_json::json!({}),
    )
    .await
    .unwrap();

    let auth_resp = app
        .post("/Users/AuthenticateByName")
        .header(
            "X-Emby-Authorization",
            r#"MediaBrowser Client="EnhTest", Device="Test", DeviceId="enh-dev", Version="1.0""#,
        )
        .json(&serde_json::json!({ "Username": username, "Pw": "" }))
        .send()
        .await
        .unwrap();
    assert_eq!(auth_resp.status(), 200);
    let token = auth_resp.json::<serde_json::Value>().await.unwrap()["AccessToken"]
        .as_str()
        .unwrap()
        .to_string();

    let lib_name = format!("EnhTestTV-{suffix}");
    let temp_dir = std::env::temp_dir().join(format!("linlang-enh-tv-{suffix}"));
    std::fs::create_dir_all(&temp_dir).unwrap();
    let create_resp = app
        .post("/Library/VirtualFolders")
        .header("X-Emby-Token", &token)
        .json(&serde_json::json!({
            "Name": lib_name,
            "CollectionType": "tvshows",
            "Paths": [temp_dir.to_string_lossy()]
        }))
        .send()
        .await
        .unwrap();
    assert!(
        create_resp.status().is_success(),
        "POST /Library/VirtualFolders failed: {} {}",
        create_resp.status(),
        create_resp.text().await.unwrap_or_default()
    );

    let libs = emby_db::repo::libraries::get_all(&pool).await.unwrap();
    let lib_id = libs
        .into_iter()
        .find(|l| l.name == lib_name)
        .expect("created library should exist")
        .id;

    // 2. Verify safe defaults
    let get_resp = app
        .get("/Linlang/Enhancements")
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap();
    assert_eq!(get_resp.status(), 200);
    let body: serde_json::Value = get_resp.json().await.unwrap();
    assert_eq!(body["Global"]["MediaInfoConcurrency"], 2);
    assert_eq!(body["Global"]["MetadataScrapeConcurrency"], 3);
    assert_eq!(body["Global"]["MarkerDetectionConcurrency"], 1);
    assert_eq!(body["Global"]["ExtractRemoteStrmMediaInfo"], false);
    assert_eq!(body["Global"]["PreferStrmMediainfoSidecar"], true);
    assert_eq!(body["Global"]["PersistMediaInfoMode"], "off");
    assert_eq!(body["Global"]["EnableChineseSearch"], true);
    assert_eq!(body["Global"]["EnablePinyinSort"], true);
    assert_eq!(body["Global"]["EnableEpisodeCatchUp"], false);
    assert_eq!(body["Global"]["EpisodeCatchUpLookbackDays"], 14);
    assert_eq!(
        body["Global"]["EpisodeCatchUpRefreshNonChineseTitles"],
        true
    );

    let lib_entry = body["Libraries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["Id"] == lib_id.to_string())
        .expect("newly created library should appear in /Linlang/Enhancements");
    assert_eq!(lib_entry["ExtractMediaInfo"], false);
    assert_eq!(lib_entry["RefreshMetadata"], true);
    assert_eq!(lib_entry["MarkerDetection"], false);

    // 3. Update global (with out-of-range values to verify clamping) + per-library toggles
    let post_resp = app
        .post("/Linlang/Enhancements")
        .header("X-Emby-Token", &token)
        .json(&serde_json::json!({
            "Global": {
                "MediaInfoConcurrency": 99,
                "MetadataScrapeConcurrency": 0,
                "MarkerDetectionConcurrency": 8,
                "ExtractRemoteStrmMediaInfo": true,
                "RemoteStrmProbeIntervalMs": 2500,
                "PreferStrmMediainfoSidecar": false,
                "PersistMediaInfoMode": "central",
                "EnableEpisodeCatchUp": true,
                "EpisodeCatchUpLookbackDays": 999,
                "EpisodeCatchUpRefreshNonChineseTitles": false
            },
            "Libraries": [{
                "Id": lib_id,
                "ExtractMediaInfo": true,
                "RefreshMetadata": false,
                "MarkerDetection": true,
                "MarkerDetectionOnScan": true,
                "ChapterImageExtraction": true,
                "ChapterImageExtractionOnScan": false,
                "ThumbnailIntervalSeconds": 10
            }]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(post_resp.status(), 200);
    let saved: serde_json::Value = post_resp.json().await.unwrap();
    assert_eq!(saved["Global"]["MediaInfoConcurrency"], 16);
    assert_eq!(saved["Global"]["MetadataScrapeConcurrency"], 1);
    assert_eq!(saved["Global"]["MarkerDetectionConcurrency"], 4);
    assert_eq!(saved["Global"]["ExtractRemoteStrmMediaInfo"], true);
    assert_eq!(saved["Global"]["RemoteStrmProbeIntervalMs"], 2500);
    assert_eq!(saved["Global"]["PreferStrmMediainfoSidecar"], false);
    assert_eq!(saved["Global"]["PersistMediaInfoMode"], "central");
    assert_eq!(saved["Global"]["EnableEpisodeCatchUp"], true);
    assert_eq!(saved["Global"]["EpisodeCatchUpLookbackDays"], 90);
    assert_eq!(
        saved["Global"]["EpisodeCatchUpRefreshNonChineseTitles"],
        false
    );

    // Enabling catch-up attaches the managed default trigger on RefreshRecentEpisodes
    let scheduled_tasks: serde_json::Value = app
        .get("/ScheduledTasks")
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let catch_up_task = scheduled_tasks
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["Key"] == "RefreshRecentEpisodes")
        .expect("RefreshRecentEpisodes scheduled task should exist");
    assert_eq!(
        catch_up_task["Triggers"].as_array().unwrap().len(),
        1,
        "enabling catch-up should configure the managed default trigger"
    );

    // Manual trigger endpoint dispatches the task cleanly
    let trigger_resp = app
        .post("/Linlang/Enhancements/CatchUpRefresh")
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap();
    assert_eq!(trigger_resp.status(), 200);
    let trigger_body: serde_json::Value = trigger_resp.json().await.unwrap();
    assert_eq!(trigger_body["Started"], true);

    // Disabling catch-up clears the managed default trigger
    let disable_resp = app
        .post("/Linlang/Enhancements")
        .header("X-Emby-Token", &token)
        .json(&serde_json::json!({
            "Global": { "EnableEpisodeCatchUp": false }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(disable_resp.status(), 200);
    let task_after_disable = emby_db::repo::tasks::get_by_id(
        &pool,
        emby_db::repo::tasks::REFRESH_RECENT_EPISODES_TASK_ID,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(task_after_disable.triggers, serde_json::json!([]));
    let _ = emby_db::repo::tasks::finish_by_key(
        &pool,
        emby_db::repo::tasks::REFRESH_RECENT_EPISODES_TASK_KEY,
        None,
    )
    .await;

    let saved_lib = saved["Libraries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["Id"] == lib_id.to_string())
        .unwrap();
    assert_eq!(saved_lib["ExtractMediaInfo"], true);
    assert_eq!(saved_lib["RefreshMetadata"], false);
    assert_eq!(saved_lib["MarkerDetection"], true);
    assert_eq!(saved_lib["MarkerDetectionOnScan"], true);
    assert_eq!(saved_lib["ChapterImageExtraction"], true);
    assert_eq!(saved_lib["ChapterImageExtractionOnScan"], false);
    assert_eq!(saved_lib["ThumbnailIntervalSeconds"], 10);

    // 4. Verify library options JSON in DB reflects synchronized Emby fields
    let db_lib = emby_db::repo::libraries::get_by_id(&pool, lib_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        db_lib.options["LinlangExtractMediaInfoDuringLibraryScan"],
        true
    );
    assert_eq!(
        db_lib.options["LinlangRefreshMetadataDuringLibraryScan"],
        false
    );
    assert_eq!(db_lib.options["EnableMarkerDetection"], true);
    assert_eq!(
        db_lib.options["EnableMarkerDetectionDuringLibraryScan"],
        true
    );
    assert_eq!(db_lib.options["EnableChapterImageExtraction"], true);
    assert_eq!(
        db_lib.options["ExtractChapterImagesDuringLibraryScan"],
        false
    );
    assert_eq!(db_lib.options["ThumbnailImagesIntervalSeconds"], 10);

    // Clean up persisted server setting and test fixtures
    let _ = std::fs::remove_dir_all(&temp_dir);
    let _ = emby_db::repo::libraries::delete(&pool, lib_id).await;
    let _ = emby_db::repo::users::delete(&pool, user_id).await;
    let _ = emby_db::repo::settings::set(
        &pool,
        emby_core::state::ENHANCEMENTS_SETTING_KEY,
        &serde_json::to_string(&emby_core::state::EnhancementConfig::default()).unwrap(),
    )
    .await;
}

/// 中文拼音全拼/首字母（含多音字）、简繁混搜、演员拼音搜索、A–Z 首字母索引与拼音排序端到端验证。
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn chinese_pinyin_search_traditional_simplified_and_az_prefixes() {
    let app = TestApp::spawn().await;
    let db_url = std::env::var("TEST_DATABASE_URL")
        .or_else(|_| std::env::var("DATABASE_URL"))
        .unwrap_or_else(|_| "postgres://linlang:password@localhost:5432/linlang_test".into());
    let pool = emby_db::pool::create_pool(&db_url, 4)
        .await
        .expect("Cannot connect to test database");
    emby_db::pool::run_migrations(&pool)
        .await
        .expect("Test database migration failed");

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let username = format!("zh-search-{suffix}");
    let user_id = emby_db::repo::users::insert(
        &pool,
        &username,
        "",
        &serde_json::json!({ "IsAdministrator": true, "EnableAllFolders": true }),
        &serde_json::json!({}),
    )
    .await
    .unwrap();

    let auth_resp = app
        .post("/Users/AuthenticateByName")
        .header(
            "X-Emby-Authorization",
            r#"MediaBrowser Client="ZhSearchTest", Device="Test", DeviceId="zh-dev", Version="1.0""#,
        )
        .json(&serde_json::json!({ "Username": username, "Pw": "" }))
        .send()
        .await
        .unwrap();
    assert_eq!(auth_resp.status(), 200);
    let token = auth_resp.json::<serde_json::Value>().await.unwrap()["AccessToken"]
        .as_str()
        .unwrap()
        .to_string();

    let lib_id = emby_db::repo::libraries::insert(
        &pool,
        &format!("ZhMovies-{suffix}"),
        "movies",
        &serde_json::json!(["/tmp/zh-movies"]),
        &serde_json::json!({}),
    )
    .await
    .unwrap();
    let lib_pub = emby_db::repo::libraries::get_by_id(&pool, lib_id)
        .await
        .unwrap()
        .unwrap()
        .public_id;

    let now = chrono::Utc::now();
    let mut inserted_ids = Vec::new();
    for (title, path_slug, people) in [
        (
            "龙珠改",
            "lzg",
            serde_json::json!([{ "Id": format!("tmdb-person-zxc-{suffix}"), "Name": "周星驰", "Type": "Actor" }]),
        ),
        ("重庆森林", "cqsl", serde_json::json!([])),
        ("黑袍纠察队", "hpjcd", serde_json::json!([])),
        ("2001太空漫游", "2001", serde_json::json!([])),
    ] {
        let id = emby_db::repo::items::insert(
            &pool,
            &emby_db::repo::items::MediaItemInsert {
                name: title.into(),
                original_title: None,
                sort_name: Some(title.to_lowercase()),
                item_type: "Movie".into(),
                parent_id: None,
                series_id: None,
                season_id: None,
                index_number: None,
                parent_index_number: None,
                production_year: Some(2020),
                community_rating: None,
                official_rating: None,
                date_created: now,
                date_modified: Some(now),
                premiere_date: None,
                end_date: None,
                run_time_ticks: None,
                is_folder: false,
                is_synthetic: false,
                path: Some(format!("/tmp/zh-movies/{path_slug}-{suffix}.mkv")),
                library_id: lib_id,
                overview: None,
                tagline: None,
                video_codec: None,
                audio_codec: None,
                width: None,
                height: None,
                average_frame_rate: None,
                container: Some("mkv".into()),
                size: Some(1024),
                media_sources: serde_json::json!([]),
                media_streams: serde_json::json!([]),
                provider_ids: serde_json::json!({}),
                image_tags: serde_json::json!({}),
                backdrop_image_tags: serde_json::json!([]),
                people,
                genres: serde_json::json!([]),
                studios: serde_json::json!([]),
                tags: serde_json::json!([]),
                chapters: serde_json::json!([]),
                external_urls: serde_json::json!([]),
                remote_trailers: serde_json::json!([]),
                locked_fields: serde_json::json!([]),
                extra_data: serde_json::json!({}),
                source_group: None,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        emby_db::repo::people::materialize_item_credits(&pool, id)
            .await
            .unwrap();
        inserted_ids.push(id);
    }

    // 1. Pinyin initials, full pinyin, spaced pinyin, Traditional->Simplified, and polyphonic readings
    for (term, expected) in [
        ("lzg", "龙珠改"),
        ("longzhugai", "龙珠改"),
        ("long%20zhu", "龙珠改"),
        ("%E9%BE%8D%E7%8F%A0%E6%94%B9", "龙珠改"), // 龍珠改
        ("cqsl", "重庆森林"),
        ("zqsl", "重庆森林"),
        ("hpjcd", "黑袍纠察队"),
    ] {
        let resp: serde_json::Value = app
            .get(&format!(
                "/Users/{user_id}/Items?ParentId={lib_pub}&Recursive=true&IncludeItemTypes=Movie&SearchTerm={term}"
            ))
            .header("X-Emby-Token", &token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let names: Vec<&str> = resp["Items"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|item| item["Name"].as_str())
            .collect();
        assert!(
            names.contains(&expected),
            "SearchTerm={term} expected {expected}, got {names:?}"
        );
    }

    // 2. Person pinyin & Traditional Chinese search (周星驰 via zxc & 周星馳)
    for term in ["zxc", "zhouxingchi", "%E5%91%A8%E6%98%9F%E9%A6%B3"] {
        let resp: serde_json::Value = app
            .get(&format!("/Persons?UserId={user_id}&SearchTerm={term}"))
            .header("X-Emby-Token", &token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let names: Vec<&str> = resp["Items"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|item| item["Name"].as_str())
            .collect();
        assert!(
            names.contains(&"周星驰"),
            "/Persons?SearchTerm={term} expected 周星驰, got {names:?}"
        );
    }

    // 3. A–Z Prefixes + NameStartsWith + NameLessThan + SortBy=SortName pinyin order
    let prefixes: serde_json::Value = app
        .get(&format!(
            "/Items/Prefixes?ParentId={lib_pub}&IncludeItemTypes=Movie"
        ))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let prefix_names: Vec<&str> = prefixes
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["Name"].as_str())
        .collect();
    assert_eq!(prefix_names, vec!["#", "H", "L", "Z"]);

    let starts_l: serde_json::Value = app
        .get(&format!(
            "/Users/{user_id}/Items?ParentId={lib_pub}&Recursive=true&IncludeItemTypes=Movie&NameStartsWith=L"
        ))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let starts_l_names: Vec<&str> = starts_l["Items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["Name"].as_str())
        .collect();
    assert_eq!(starts_l_names, vec!["龙珠改"]);

    let starts_hash: serde_json::Value = app
        .get(&format!(
            "/Users/{user_id}/Items?ParentId={lib_pub}&Recursive=true&IncludeItemTypes=Movie&NameStartsWith=%23"
        ))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let starts_hash_names: Vec<&str> = starts_hash["Items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["Name"].as_str())
        .collect();
    assert_eq!(starts_hash_names, vec!["2001太空漫游"]);

    let sorted: serde_json::Value = app
        .get(&format!(
            "/Users/{user_id}/Items?ParentId={lib_pub}&Recursive=true&IncludeItemTypes=Movie&SortBy=SortName&SortOrder=Ascending"
        ))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let sorted_names: Vec<&str> = sorted["Items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["Name"].as_str())
        .collect();
    assert_eq!(
        sorted_names,
        vec!["2001太空漫游", "黑袍纠察队", "龙珠改", "重庆森林"]
    );

    // 4. Manual rebuild index endpoint works asynchronously
    let rebuild_resp = app
        .post("/Linlang/Enhancements/RebuildSearchIndex")
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap();
    assert_eq!(rebuild_resp.status(), 200);
    let rebuild_body: serde_json::Value = rebuild_resp.json().await.unwrap();
    assert_eq!(rebuild_body["Started"], true);

    // Clean up test fixtures
    for id in inserted_ids {
        let _ = emby_db::repo::items::delete(&pool, id).await;
    }
    let _ = emby_db::repo::libraries::delete(&pool, lib_id).await;
    let _ = emby_db::repo::users::delete(&pool, user_id).await;
}

/// Regression coverage for P0/P1 fixes:
/// 1. FullRefresh/ReplaceAllMetadata must NOT clear locked items' metadata or images.
/// 2. Chapter thumbnail extraction and intro marker detection must preserve each
///    other's persisted fields (including `ImagePath`) without polluting
///    `media_versions.extra_data` with entity-level keys.
/// 3. `update_strm_target` must update only `StrmTarget` on `media_versions`.
/// 4. Reading `/ScheduledTasks` must NOT wipe a user-configured 12h library scan trigger.
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_p0_data_safety_refresh_chapters_strm_and_task_triggers() {
    let app = TestApp::spawn().await;
    let db_url = std::env::var("TEST_DATABASE_URL")
        .or_else(|_| std::env::var("DATABASE_URL"))
        .unwrap_or_else(|_| "postgres://linlang:password@localhost:5432/linlang_test".into());
    let pool = emby_db::pool::create_pool(&db_url, 4)
        .await
        .expect("Cannot connect to test database");
    emby_db::pool::run_migrations(&pool)
        .await
        .expect("Test database migration failed");

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let username = format!("p0-safety-{suffix}");
    let user_id = emby_db::repo::users::insert(
        &pool,
        &username,
        "",
        &serde_json::json!({ "IsAdministrator": true, "EnableAllFolders": true }),
        &serde_json::json!({}),
    )
    .await
    .unwrap();
    let auth_resp = app
        .post("/Users/AuthenticateByName")
        .header(
            "X-Emby-Authorization",
            r#"MediaBrowser Client="P0SafetyTest", Device="Test", DeviceId="p0-dev", Version="1.0""#,
        )
        .json(&serde_json::json!({ "Username": username, "Pw": "" }))
        .send()
        .await
        .unwrap();
    assert_eq!(auth_resp.status(), 200);
    let token = auth_resp.json::<serde_json::Value>().await.unwrap()["AccessToken"]
        .as_str()
        .unwrap()
        .to_string();

    let lib_id = emby_db::repo::libraries::insert(
        &pool,
        &format!("P0 Safety TV {suffix}"),
        "tvshows",
        &serde_json::json!(["/tmp/p0-safety-tv"]),
        &emby_core::library_options::default_library_options("tvshows"),
    )
    .await
    .unwrap();

    // 1. Create a locked episode with existing overview, genres, and Primary image tag
    let now = chrono::Utc::now();
    let item_id = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            name: "锁定单集".into(),
            original_title: None,
            sort_name: Some("suodingdanji".into()),
            item_type: "Episode".into(),
            parent_id: None,
            series_id: None,
            season_id: None,
            index_number: Some(1),
            parent_index_number: Some(1),
            production_year: Some(2025),
            community_rating: None,
            official_rating: None,
            date_created: now,
            date_modified: Some(now),
            premiere_date: None,
            end_date: None,
            run_time_ticks: Some(25_000_000_000),
            is_folder: false,
            is_synthetic: false,
            path: Some(format!("/tmp/p0-safety-tv/Show/S01E01-{suffix}.strm")),
            library_id: lib_id,
            overview: Some("人工编写的锁定简介".into()),
            tagline: None,
            video_codec: None,
            audio_codec: None,
            width: None,
            height: None,
            average_frame_rate: None,
            container: None,
            size: None,
            media_sources: serde_json::json!([]),
            media_streams: serde_json::json!([]),
            provider_ids: serde_json::json!({}),
            image_tags: serde_json::json!({ "Primary": "locked-tag-1" }),
            backdrop_image_tags: serde_json::json!([]),
            people: serde_json::json!([]),
            genres: serde_json::json!(["科幻"]),
            studios: serde_json::json!([]),
            tags: serde_json::json!([]),
            chapters: serde_json::json!([]),
            external_urls: serde_json::json!([]),
            remote_trailers: serde_json::json!([]),
            locked_fields: serde_json::json!([]),
            extra_data: serde_json::json!({
                "LockData": true,
                "SeriesName": "原始剧名"
            }),
            source_group: None,
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let refresh_resp = app
        .post(&format!(
            "/Items/{item_id}/Refresh?MetadataRefreshMode=FullRefresh&ImageRefreshMode=FullRefresh&ReplaceAllMetadata=true&ReplaceAllImages=true"
        ))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap();
    assert_eq!(refresh_resp.status(), 204);

    // Give the spawned refresh task a moment to process and skip the locked row
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    let after_refresh = emby_db::repo::items::get_by_id(&pool, item_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        after_refresh.overview.as_deref(),
        Some("人工编写的锁定简介")
    );
    assert_eq!(after_refresh.genres, serde_json::json!(["科幻"]));
    assert_eq!(after_refresh.image_tags["Primary"], "locked-tag-1");

    // 2. Interleaved chapter images + intro markers preserve both ImagePath and skip markers
    let chapter_entries = vec![serde_json::json!({
        "StartPositionTicks": 0,
        "Name": "Chapter 1",
        "ImageTag": "ch1",
        "MarkerType": "Chapter",
        "ChapterIndex": 0,
        "ImagePath": "/cache/chapters/ch0.jpg"
    })];
    emby_db::repo::items::merge_chapter_images(&pool, item_id, &chapter_entries)
        .await
        .unwrap();
    emby_db::repo::items::merge_intro_markers(
        &pool,
        item_id,
        Some((100_000_000, 900_000_000)),
        Some(24_000_000_000),
    )
    .await
    .unwrap();

    let after_markers = emby_db::repo::items::get_by_id(&pool, item_id)
        .await
        .unwrap()
        .unwrap();
    let chapters_arr = after_markers.chapters.as_array().unwrap();
    assert_eq!(chapters_arr.len(), 4);
    assert!(
        chapters_arr
            .iter()
            .any(|c| c["ImagePath"] == "/cache/chapters/ch0.jpg"),
        "intro marker merge must preserve chapter ImagePath"
    );
    assert!(chapters_arr.iter().any(|c| c["MarkerType"] == "IntroStart"));
    assert!(
        chapters_arr
            .iter()
            .any(|c| c["MarkerType"] == "CreditsStart")
    );

    // Running chapter image extraction again must keep all skip markers
    emby_db::repo::items::merge_chapter_images(&pool, item_id, &chapter_entries)
        .await
        .unwrap();
    let after_chapters_again = emby_db::repo::items::get_by_id(&pool, item_id)
        .await
        .unwrap()
        .unwrap();
    let chapters_arr_2 = after_chapters_again.chapters.as_array().unwrap();
    assert_eq!(chapters_arr_2.len(), 4);
    assert!(
        chapters_arr_2
            .iter()
            .any(|c| c["MarkerType"] == "IntroStart")
    );
    assert!(
        chapters_arr_2
            .iter()
            .any(|c| c["MarkerType"] == "CreditsStart")
    );

    // 3. update_strm_target + merge_intro_markers write typed columns and NEVER pollute extra_data
    emby_db::repo::items::update_strm_target(
        &pool,
        item_id,
        "https://cdn.example.invalid/stream.mkv",
        |_| serde_json::json!([]),
    )
    .await
    .unwrap();
    let (version_extra, strm_target, intro_start_ticks): (
        serde_json::Value,
        Option<String>,
        Option<i64>,
    ) = sqlx::query_as(
        "SELECT extra_data, strm_target, intro_start_ticks FROM media_versions WHERE id = $1",
    )
    .bind(item_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        strm_target.as_deref(),
        Some("https://cdn.example.invalid/stream.mkv")
    );
    assert_eq!(intro_start_ticks, Some(100_000_000));
    assert!(
        version_extra.get("StrmTarget").is_none(),
        "StrmTarget should live in typed media_versions.strm_target, not extra_data"
    );
    assert!(
        version_extra.get("IntroStartTicks").is_none(),
        "IntroStartTicks should live in typed media_versions.intro_start_ticks, not extra_data"
    );
    assert!(
        version_extra.get("LockData").is_none(),
        "version extra_data must not be polluted with entity-level LockData"
    );
    assert!(
        version_extra.get("SeriesName").is_none(),
        "version extra_data must not be polluted with entity-level SeriesName"
    );

    // 4. User-configured 12h library scan trigger survives GET /ScheduledTasks
    let refresh_task =
        emby_db::repo::tasks::get_by_key(&pool, emby_db::repo::tasks::REFRESH_LIBRARY_TASK_KEY)
            .await
            .unwrap()
            .expect("RefreshLibrary task should exist");
    let custom_triggers = serde_json::json!([{
        "Type": "IntervalTrigger",
        "IntervalTicks": 432_000_000_000i64
    }]);
    emby_db::repo::tasks::set_triggers(&pool, &refresh_task.id, custom_triggers.clone())
        .await
        .unwrap();
    let tasks_resp: serde_json::Value = app
        .get("/ScheduledTasks")
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let listed = tasks_resp
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["Key"] == emby_db::repo::tasks::REFRESH_LIBRARY_TASK_KEY)
        .unwrap();
    assert_eq!(listed["Triggers"], custom_triggers);

    // Reset trigger & clean up
    emby_db::repo::tasks::set_triggers(&pool, &refresh_task.id, serde_json::json!([]))
        .await
        .unwrap();
    let _ = emby_db::repo::items::delete(&pool, item_id).await;
    let _ = emby_db::repo::libraries::delete(&pool, lib_id).await;
    let _ = emby_db::repo::users::delete(&pool, user_id).await;
}

/// Regression coverage for Round 2 (`xhigh` review) fixes:
/// 1. `linlang_normalized_text_array` (migration 007) works on `/Shows/NextUp` and `Tags` filter.
/// 2. `invalidate_media_info_for_version` clears `average_frame_rate` & technical fields cleanly.
/// 3. `update_tv_episode_structure` preserves `LockData` and never copies `StrmTarget` to `media_entities`.
/// 4. `POST /Videos/MergeVersions` succeeds for two ungrouped (`source_group IS NULL`) versions.
/// 5. BoxSet queries honor `SearchTerm` (including Chinese pinyin via GIN index).
/// 6. `POST /Linlang/Enhancements` writes partial patches without baking default `PreferredMetadataLanguage`.
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_xhigh_review_regressions() {
    let app = TestApp::spawn().await;
    let db_url = std::env::var("TEST_DATABASE_URL")
        .or_else(|_| std::env::var("DATABASE_URL"))
        .unwrap_or_else(|_| "postgres://linlang:password@localhost:5432/linlang_test".into());
    let pool = emby_db::pool::create_pool(&db_url, 4)
        .await
        .expect("Cannot connect to test database");
    emby_db::pool::run_migrations(&pool)
        .await
        .expect("Test database migration failed");

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let username = format!("xhigh-reg-{suffix}");
    let user_id = emby_db::repo::users::insert(
        &pool,
        &username,
        "",
        &serde_json::json!({ "IsAdministrator": true, "EnableAllFolders": true }),
        &serde_json::json!({}),
    )
    .await
    .unwrap();
    let auth_resp = app
        .post("/Users/AuthenticateByName")
        .header(
            "X-Emby-Authorization",
            r#"MediaBrowser Client="XHighRegTest", Device="Test", DeviceId="xhigh-dev", Version="1.0""#,
        )
        .json(&serde_json::json!({ "Username": username, "Pw": "" }))
        .send()
        .await
        .unwrap();
    assert_eq!(auth_resp.status(), 200);
    let token = auth_resp.json::<serde_json::Value>().await.unwrap()["AccessToken"]
        .as_str()
        .unwrap()
        .to_string();

    // Create TV and Movie libraries (with empty options {} to verify partial patch preservation)
    let tv_lib_id = emby_db::repo::libraries::insert(
        &pool,
        &format!("XHigh TV {suffix}"),
        "tvshows",
        &serde_json::json!(["/tmp/xhigh-tv"]),
        &serde_json::json!({}),
    )
    .await
    .unwrap();
    let tv_lib_pub = emby_db::repo::libraries::get_by_id(&pool, tv_lib_id)
        .await
        .unwrap()
        .unwrap()
        .public_id;
    let movie_lib_id = emby_db::repo::libraries::insert(
        &pool,
        &format!("XHigh Movies {suffix}"),
        "movies",
        &serde_json::json!(["/tmp/xhigh-movies"]),
        &serde_json::json!({}),
    )
    .await
    .unwrap();

    let now = chrono::Utc::now();

    // 1. Series -> Season -> Episode 1 (tagged) + Episode 2 for NextUp & Tags query
    let series_id = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            name: format!("回归测试剧 {suffix}"),
            sort_name: Some("huiguiceshiju".into()),
            item_type: "Series".into(),
            library_id: tv_lib_id,
            date_created: now,
            is_folder: true,
            is_synthetic: true,
            media_sources: serde_json::json!([]),
            media_streams: serde_json::json!([]),
            provider_ids: serde_json::json!({}),
            image_tags: serde_json::json!({}),
            backdrop_image_tags: serde_json::json!([]),
            people: serde_json::json!([]),
            genres: serde_json::json!([]),
            studios: serde_json::json!([]),
            tags: serde_json::json!([]),
            chapters: serde_json::json!([]),
            external_urls: serde_json::json!([]),
            remote_trailers: serde_json::json!([]),
            locked_fields: serde_json::json!([]),
            extra_data: serde_json::json!({}),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let series_pub = emby_db::repo::items::get_by_id(&pool, series_id)
        .await
        .unwrap()
        .unwrap()
        .public_id;

    let season_id = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            name: "Season 1".into(),
            sort_name: Some("season 1".into()),
            item_type: "Season".into(),
            library_id: tv_lib_id,
            parent_id: Some(series_id),
            series_id: Some(series_id),
            index_number: Some(1),
            date_created: now,
            is_folder: true,
            is_synthetic: true,
            media_sources: serde_json::json!([]),
            media_streams: serde_json::json!([]),
            provider_ids: serde_json::json!({}),
            image_tags: serde_json::json!({}),
            backdrop_image_tags: serde_json::json!([]),
            people: serde_json::json!([]),
            genres: serde_json::json!([]),
            studios: serde_json::json!([]),
            tags: serde_json::json!([]),
            chapters: serde_json::json!([]),
            external_urls: serde_json::json!([]),
            remote_trailers: serde_json::json!([]),
            locked_fields: serde_json::json!([]),
            extra_data: serde_json::json!({ "SeriesName": format!("回归测试剧 {suffix}") }),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let ep1_id = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            name: "第 1 集".into(),
            sort_name: Some("di 1 ji".into()),
            item_type: "Episode".into(),
            library_id: tv_lib_id,
            parent_id: Some(season_id),
            series_id: Some(series_id),
            season_id: Some(season_id),
            index_number: Some(1),
            parent_index_number: Some(1),
            date_created: now,
            path: Some(format!("/tmp/xhigh-tv/Show/S01E01-{suffix}.strm")),
            media_sources: serde_json::json!([]),
            media_streams: serde_json::json!([]),
            provider_ids: serde_json::json!({}),
            image_tags: serde_json::json!({}),
            backdrop_image_tags: serde_json::json!([]),
            people: serde_json::json!([]),
            genres: serde_json::json!([]),
            studios: serde_json::json!([]),
            tags: serde_json::json!(["科幻", "精选"]),
            chapters: serde_json::json!([]),
            external_urls: serde_json::json!([]),
            remote_trailers: serde_json::json!([]),
            locked_fields: serde_json::json!([]),
            extra_data: serde_json::json!({ "LockData": true }),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let ep1_pub = emby_db::repo::items::get_by_id(&pool, ep1_id)
        .await
        .unwrap()
        .unwrap()
        .public_id;

    let ep2_id = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            name: "第 2 集".into(),
            sort_name: Some("di 2 ji".into()),
            item_type: "Episode".into(),
            library_id: tv_lib_id,
            parent_id: Some(season_id),
            series_id: Some(series_id),
            season_id: Some(season_id),
            index_number: Some(2),
            parent_index_number: Some(1),
            date_created: now,
            path: Some(format!("/tmp/xhigh-tv/Show/S01E02-{suffix}.strm")),
            media_sources: serde_json::json!([]),
            media_streams: serde_json::json!([]),
            provider_ids: serde_json::json!({}),
            image_tags: serde_json::json!({}),
            backdrop_image_tags: serde_json::json!([]),
            people: serde_json::json!([]),
            genres: serde_json::json!([]),
            studios: serde_json::json!([]),
            tags: serde_json::json!([]),
            chapters: serde_json::json!([]),
            external_urls: serde_json::json!([]),
            remote_trailers: serde_json::json!([]),
            locked_fields: serde_json::json!([]),
            extra_data: serde_json::json!({}),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let ep2_pub = emby_db::repo::items::get_by_id(&pool, ep2_id)
        .await
        .unwrap()
        .unwrap()
        .public_id;

    // Mark Ep 1 as played and query NextUp + Tags filter (both exercise linlang_normalized_text_array)
    let mark_played = app
        .post(&format!("/Users/{user_id}/PlayedItems/{ep1_pub}"))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap();
    assert_eq!(mark_played.status(), 200);

    let next_up_resp = app
        .get(&format!(
            "/Shows/NextUp?UserId={user_id}&SeriesId={series_pub}"
        ))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        next_up_resp.status(),
        200,
        "NextUp must succeed after migration 007"
    );
    let next_up_body: serde_json::Value = next_up_resp.json().await.unwrap();
    assert_eq!(next_up_body["Items"][0]["Id"], ep2_pub.to_string());

    let tag_resp = app
        .get(&format!(
            "/Users/{user_id}/Items?ParentId={tv_lib_pub}&Recursive=true&IncludeItemTypes=Episode&Tags=%E7%A7%91%E5%B9%BB"
        ))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        tag_resp.status(),
        200,
        "Tags query must succeed after migration 007"
    );
    let tag_body: serde_json::Value = tag_resp.json().await.unwrap();
    assert_eq!(tag_body["TotalRecordCount"], 1);
    assert_eq!(tag_body["Items"][0]["Id"], ep1_pub.to_string());

    // 2. update_tv_episode_structure preserves LockData & never copies StrmTarget to media_entities
    emby_db::repo::items::update_strm_target(
        &pool,
        ep1_id,
        "https://cdn.example.invalid/ep1.mkv",
        |_| serde_json::json!([]),
    )
    .await
    .unwrap();
    emby_db::repo::items::update_tv_episode_structure(
        &pool,
        ep1_id,
        season_id,
        series_id,
        season_id,
        Some(1),
        Some(1),
        &serde_json::json!({ "SeriesName": "更新后的剧名", "SeasonName": "Season 1" }),
    )
    .await
    .unwrap();
    let (entity_extra, entity_is_locked): (serde_json::Value, bool) = sqlx::query_as(
        "SELECT e.extra_data, e.is_locked FROM media_entities e JOIN media_versions v ON v.entity_id = e.id WHERE v.id = $1",
    )
    .bind(ep1_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    let (version_extra, version_strm_target): (serde_json::Value, Option<String>) =
        sqlx::query_as("SELECT extra_data, strm_target FROM media_versions WHERE id = $1")
            .bind(ep1_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(entity_is_locked);
    assert!(
        entity_extra.get("LockData").is_none(),
        "LockData should live in typed media_entities.is_locked, not extra_data"
    );
    assert_eq!(entity_extra["SeriesName"], "更新后的剧名");
    assert!(
        entity_extra.get("StrmTarget").is_none(),
        "StrmTarget must never leak onto media_entities.extra_data"
    );
    assert_eq!(
        version_strm_target.as_deref(),
        Some("https://cdn.example.invalid/ep1.mkv")
    );
    assert!(
        version_extra.get("StrmTarget").is_none(),
        "StrmTarget should live in typed media_versions.strm_target, not extra_data"
    );

    // 3. invalidate_media_info_for_version clears average_frame_rate + streams cleanly
    let movie1_id = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            name: format!("测试影片A {suffix}"),
            sort_name: Some("ceshiyingpian a".into()),
            item_type: "Movie".into(),
            library_id: movie_lib_id,
            date_created: now,
            path: Some(format!("/tmp/xhigh-movies/movie-a-1080p-{suffix}.mkv")),
            video_codec: Some("hevc".into()),
            audio_codec: Some("aac".into()),
            width: Some(1920),
            height: Some(1080),
            average_frame_rate: Some(23.976),
            container: Some("mkv".into()),
            size: Some(4096),
            run_time_ticks: Some(72_000_000_000),
            media_sources: serde_json::json!([{"Id": "s1"}]),
            media_streams: serde_json::json!([{"Type": "Video", "Codec": "hevc"}]),
            provider_ids: serde_json::json!({}),
            image_tags: serde_json::json!({}),
            backdrop_image_tags: serde_json::json!([]),
            people: serde_json::json!([]),
            genres: serde_json::json!([]),
            studios: serde_json::json!([]),
            tags: serde_json::json!([]),
            chapters: serde_json::json!([]),
            external_urls: serde_json::json!([]),
            remote_trailers: serde_json::json!([]),
            locked_fields: serde_json::json!([]),
            extra_data: serde_json::json!({}),
            source_group: None,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let movie1_pub = emby_db::repo::items::get_by_id(&pool, movie1_id)
        .await
        .unwrap()
        .unwrap()
        .public_id;

    emby_db::repo::items::invalidate_media_info_for_version(&pool, movie1_id)
        .await
        .unwrap();
    let invalidated = emby_db::repo::items::get_by_id(&pool, movie1_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(invalidated.media_streams, serde_json::json!([]));
    assert!(invalidated.video_codec.is_none());
    assert!(invalidated.average_frame_rate.is_none());
    assert!(invalidated.size.is_none());

    // 4. Manual MergeVersions on two ungrouped (source_group IS NULL) movies
    let movie2_id = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            name: format!("测试影片A 4K {suffix}"),
            sort_name: Some("ceshiyingpian a 4k".into()),
            item_type: "Movie".into(),
            library_id: movie_lib_id,
            date_created: now,
            path: Some(format!("/tmp/xhigh-movies/movie-a-4k-{suffix}.mkv")),
            container: Some("mkv".into()),
            size: Some(8192),
            media_sources: serde_json::json!([]),
            media_streams: serde_json::json!([]),
            provider_ids: serde_json::json!({}),
            image_tags: serde_json::json!({}),
            backdrop_image_tags: serde_json::json!([]),
            people: serde_json::json!([]),
            genres: serde_json::json!([]),
            studios: serde_json::json!([]),
            tags: serde_json::json!([]),
            chapters: serde_json::json!([]),
            external_urls: serde_json::json!([]),
            remote_trailers: serde_json::json!([]),
            locked_fields: serde_json::json!([]),
            extra_data: serde_json::json!({}),
            source_group: None,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let movie2_pub = emby_db::repo::items::get_by_id(&pool, movie2_id)
        .await
        .unwrap()
        .unwrap()
        .public_id;

    let merge_resp = app
        .post(&format!(
            "/Videos/MergeVersions?Ids={movie1_pub},{movie2_pub}"
        ))
        .header("X-Emby-Token", &token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        merge_resp.status(),
        204,
        "Merging two ungrouped versions must succeed without violating singleton presentation unique constraint"
    );
    let merged_rows: Vec<(uuid::Uuid, Option<String>)> = sqlx::query_as(
        "SELECT presentation_id, source_group FROM media_versions WHERE id = ANY($1) ORDER BY id",
    )
    .bind(&vec![movie1_id, movie2_id])
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(merged_rows.len(), 2);
    assert_eq!(merged_rows[0].0, merged_rows[1].0);
    assert!(
        merged_rows[0]
            .1
            .as_deref()
            .is_some_and(|g| g.starts_with("manual:")),
        "Merged ungrouped versions should receive a deterministic manual source_group"
    );
    assert_eq!(merged_rows[0].1, merged_rows[1].1);

    // 5. BoxSet SearchTerm filtering (pinyin + Chinese substring)
    let col1_name = format!("复仇者联盟合集 {suffix}");
    let col2_name = format!("黑客帝国合集 {suffix}");
    let col1_id =
        emby_db::repo::collections::insert_with_items(&pool, &col1_name, None, &[movie1_id], false)
            .await
            .unwrap();
    let col2_id =
        emby_db::repo::collections::insert_with_items(&pool, &col2_name, None, &[movie2_id], false)
            .await
            .unwrap();

    for term in [
        format!("fczlm"),
        format!("%E5%A4%8D%E4%BB%87%E8%80%85"), // 复仇者
    ] {
        let resp = app
            .get(&format!(
                "/Users/{user_id}/Items?Recursive=true&IncludeItemTypes=BoxSet&SearchTerm={term}"
            ))
            .header("X-Emby-Token", &token)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body: serde_json::Value = resp.json().await.unwrap();
        let names: Vec<&str> = body["Items"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|item| item["Name"].as_str())
            .collect();
        assert!(
            names.contains(&col1_name.as_str()),
            "BoxSet SearchTerm={term} must match {col1_name}, got {names:?}"
        );
        assert!(
            !names.contains(&col2_name.as_str()),
            "BoxSet SearchTerm={term} must NOT match {col2_name}, got {names:?}"
        );
    }

    // 6. POST /Linlang/Enhancements preserves inherited library defaults without baking PreferredMetadataLanguage
    let patch_resp = app
        .post("/Linlang/Enhancements")
        .header("X-Emby-Token", &token)
        .json(&serde_json::json!({
            "Libraries": [{
                "Id": movie_lib_id.to_string(),
                "ExtractMediaInfo": true
            }]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(patch_resp.status(), 200);
    let raw_lib = emby_db::repo::libraries::get_by_id(&pool, movie_lib_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        raw_lib.options["LinlangExtractMediaInfoDuringLibraryScan"],
        true
    );
    assert!(
        raw_lib.options.get("PreferredMetadataLanguage").is_none(),
        "Patching an enhancement toggle must not bake default PreferredMetadataLanguage into libraries.options"
    );

    // Cleanup
    let _ = emby_db::repo::collections::delete(&pool, col1_id).await;
    let _ = emby_db::repo::collections::delete(&pool, col2_id).await;
    for id in [ep1_id, ep2_id, season_id, series_id, movie1_id, movie2_id] {
        let _ = emby_db::repo::items::delete(&pool, id).await;
    }
    let _ = emby_db::repo::libraries::delete(&pool, tv_lib_id).await;
    let _ = emby_db::repo::libraries::delete(&pool, movie_lib_id).await;
    let _ = emby_db::repo::users::delete(&pool, user_id).await;
}

/// Regression coverage for Stage 1–3 architectural consolidation fixes:
/// 1. Migration 008 typed columns (`is_locked`, `strm_target`, `tmdb_collection_id`,
///    `intro_start_ticks`, `intro_end_ticks`), JSON `null` clearing in `POST /Items/{id}`,
///    singleton external ID edit preserving `images`, and `POST /Items/Metadata/Reset`
///    clearing `media_entity_provider_ids`.
/// 2. Global `/Shows/NextUp` (without `SeriesId`), `IncludeNextUpInResume: false`,
///    Series `mark_played` / `mark_unplayed` cascade, and Series `UserData.Played` + `IsPlayed` filter.
/// 3. Playstate reliability: progress-only clients (no `/Sessions/Playing`) persist progress,
///    populate `last_played_date`, clear `hide_from_resume`, and stale progress batches cannot
///    overwrite `mark_played`.
/// 4. Tag access policy enforcement on `/Users/{id}/Items/Resume`, `/Items/{id}/Similar`, and `/Genres`.
/// 5. `POST /Items/{id}/Subtitles` JSON+Base64 upload, `PlaybackInfo` `TranscodingUrl` generation,
///    and HLS `master.m3u8` query parameter forwarding.
#[tokio::test]
#[ignore = "需要 PostgreSQL（运行时加 --include-ignored）"]
async fn test_stage4_consolidation_regressions() {
    let app = TestApp::spawn().await;
    let db_url = std::env::var("TEST_DATABASE_URL")
        .or_else(|_| std::env::var("DATABASE_URL"))
        .unwrap_or_else(|_| "postgres://linlang:password@localhost:5432/linlang_test".into());
    let pool = emby_db::pool::create_pool(&db_url, 4)
        .await
        .expect("Cannot connect to test database");
    emby_db::pool::run_migrations(&pool)
        .await
        .expect("Test database migration failed");

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let admin_name = format!("stage4-admin-{suffix}");
    let restricted_name = format!("stage4-restricted-{suffix}");
    let admin_id = emby_db::repo::users::insert(
        &pool,
        &admin_name,
        "",
        &serde_json::json!({ "IsAdministrator": true, "EnableAllFolders": true }),
        &serde_json::json!({}),
    )
    .await
    .unwrap();
    let restricted_id = emby_db::repo::users::insert(
        &pool,
        &restricted_name,
        "",
        &serde_json::json!({
            "IsAdministrator": false,
            "EnableAllFolders": true,
            "BlockedTags": ["Stage4Secret"],
            "TagBlockingModeInclusive": false
        }),
        &serde_json::json!({}),
    )
    .await
    .unwrap();

    let auth_admin = app
        .post("/Users/AuthenticateByName")
        .header(
            "X-Emby-Authorization",
            r#"MediaBrowser Client="Stage4Test", Device="Test", DeviceId="stage4-admin-dev", Version="1.0""#,
        )
        .json(&serde_json::json!({ "Username": admin_name, "Pw": "" }))
        .send()
        .await
        .unwrap();
    assert_eq!(auth_admin.status(), 200);
    let admin_token = auth_admin.json::<serde_json::Value>().await.unwrap()["AccessToken"]
        .as_str()
        .unwrap()
        .to_string();

    let auth_restricted = app
        .post("/Users/AuthenticateByName")
        .header(
            "X-Emby-Authorization",
            r#"MediaBrowser Client="Stage4Test", Device="Test", DeviceId="stage4-rest-dev", Version="1.0""#,
        )
        .json(&serde_json::json!({ "Username": restricted_name, "Pw": "" }))
        .send()
        .await
        .unwrap();
    assert_eq!(auth_restricted.status(), 200);
    let restricted_token =
        auth_restricted.json::<serde_json::Value>().await.unwrap()["AccessToken"]
            .as_str()
            .unwrap()
            .to_string();

    let movie_lib_id = emby_db::repo::libraries::insert(
        &pool,
        &format!("Stage4 Movies {suffix}"),
        "movies",
        &serde_json::json!(["/tmp"]),
        &serde_json::json!({}),
    )
    .await
    .unwrap();
    let tv_lib_id = emby_db::repo::libraries::insert(
        &pool,
        &format!("Stage4 TV {suffix}"),
        "tvshows",
        &serde_json::json!(["/tmp/stage4-tv"]),
        &serde_json::json!({}),
    )
    .await
    .unwrap();
    let tv_lib_pub = emby_db::repo::libraries::get_by_id(&pool, tv_lib_id)
        .await
        .unwrap()
        .unwrap()
        .public_id;

    let now = chrono::Utc::now();
    let dummy_media_path = format!("/tmp/linlang-stage4-movie-{suffix}.mp4");
    tokio::fs::write(&dummy_media_path, b"dummy-mp4-bytes")
        .await
        .unwrap();

    // ── 1. Migration 008 typed columns, null clearing, singleton image preservation, Metadata/Reset ──
    let unique_genre = format!("Stage4OnlyGenre-{suffix}");
    let movie_id = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            name: format!("Stage4 影片 {suffix}"),
            sort_name: Some(format!("stage4 yingpian {suffix}")),
            item_type: "Movie".into(),
            library_id: movie_lib_id,
            date_created: now,
            path: Some(dummy_media_path.clone()),
            overview: Some("原始简介".into()),
            container: Some("mp4".into()),
            video_codec: Some("hevc".into()),
            audio_codec: Some("aac".into()),
            width: Some(3840),
            height: Some(2160),
            size: Some(15),
            run_time_ticks: Some(72_000_000_000),
            media_sources: serde_json::json!([]),
            media_streams: serde_json::json!([
                { "Type": "Video", "Codec": "hevc", "Index": 0, "Width": 3840, "Height": 2160, "BitRate": 20000000 },
                { "Type": "Audio", "Codec": "aac", "Index": 1, "Channels": 2, "Language": "eng" }
            ]),
            provider_ids: serde_json::json!({ "Tmdb": format!("99001{suffix}") }),
            image_tags: serde_json::json!({ "Primary": "tag-v1" }),
            backdrop_image_tags: serde_json::json!([]),
            people: serde_json::json!([]),
            genres: serde_json::json!([unique_genre.clone()]),
            studios: serde_json::json!([]),
            tags: serde_json::json!(["Stage4Secret"]),
            chapters: serde_json::json!([]),
            external_urls: serde_json::json!([]),
            remote_trailers: serde_json::json!([]),
            locked_fields: serde_json::json!(["Overview"]),
            extra_data: serde_json::json!({
                "LockData": true,
                "TmdbCollectionId": "424242"
            }),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let movie_row = emby_db::repo::items::get_by_id(&pool, movie_id)
        .await
        .unwrap()
        .unwrap();
    let movie_pub = movie_row.public_id;
    let movie_entity_id: uuid::Uuid =
        sqlx::query_scalar("SELECT entity_id FROM media_versions WHERE id = $1")
            .bind(movie_id)
            .fetch_one(&pool)
            .await
            .unwrap();

    // Attach an entity Primary image + intro markers + strm_target
    sqlx::query(
        r#"INSERT INTO images (owner_id, owner_type, image_type, image_index, path, tag, format)
           VALUES ($1, 'Entity', 'Primary', 0, $2, 'tag-v1', 'jpeg')"#,
    )
    .bind(movie_entity_id)
    .bind(format!("/tmp/linlang-stage4-poster-{suffix}.jpg"))
    .execute(&pool)
    .await
    .unwrap();
    emby_db::repo::items::merge_intro_markers(
        &pool,
        movie_id,
        Some((100_000_000, 950_000_000)),
        None,
    )
    .await
    .unwrap();
    emby_db::repo::items::update_strm_target(
        &pool,
        movie_id,
        "https://cdn.example.invalid/stage4.mp4",
        |_| serde_json::json!([]),
    )
    .await
    .unwrap();

    let (is_locked, tmdb_col_id, entity_extra): (bool, Option<String>, serde_json::Value) =
        sqlx::query_as(
            "SELECT is_locked, tmdb_collection_id, extra_data FROM media_entities WHERE id = $1",
        )
        .bind(movie_entity_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    let (strm_target, intro_start, intro_end, version_extra): (
        Option<String>,
        Option<i64>,
        Option<i64>,
        serde_json::Value,
    ) = sqlx::query_as(
        "SELECT strm_target, intro_start_ticks, intro_end_ticks, extra_data FROM media_versions WHERE id = $1",
    )
    .bind(movie_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(is_locked);
    assert_eq!(tmdb_col_id.as_deref(), Some("424242"));
    assert!(entity_extra.get("LockData").is_none());
    assert!(entity_extra.get("TmdbCollectionId").is_none());
    assert_eq!(
        strm_target.as_deref(),
        Some("https://cdn.example.invalid/stage4.mp4")
    );
    assert_eq!(intro_start, Some(100_000_000));
    assert_eq!(intro_end, Some(950_000_000));
    assert!(version_extra.get("StrmTarget").is_none());
    assert!(version_extra.get("IntroStartTicks").is_none());

    // Edit via POST /Items/{id}: JSON `null` in array/object fields must NOT corrupt JSONB into scalar `'null'`,
    // and singleton external ID edit must preserve existing entity images while unlocking `is_locked`.
    let null_guard_resp = app
        .post(&format!("/Items/{movie_pub}"))
        .header("X-Emby-Token", &admin_token)
        .json(&serde_json::json!({
            "Genres": null,
            "People": null,
            "Tags": null,
            "ProviderIds": null,
            "LockedFields": null
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(null_guard_resp.status(), 204);
    let after_nulls = emby_db::repo::items::get_by_id(&pool, movie_id)
        .await
        .unwrap()
        .unwrap();
    assert!(
        after_nulls.genres.is_array()
            && after_nulls.people.is_array()
            && after_nulls.tags.is_array()
            && after_nulls.provider_ids.is_object(),
        "JSON null fields must never corrupt JSONB array/object columns into scalar null"
    );

    let edit_resp = app
        .post(&format!("/Items/{movie_pub}"))
        .header("X-Emby-Token", &admin_token)
        .json(&serde_json::json!({
            "Name": format!("Stage4 影片已更新 {suffix}"),
            "Genres": [],
            "Tags": ["Stage4Secret"],
            "ProviderIds": { "Tmdb": format!("88002{suffix}") },
            "LockData": false,
            "LockedFields": []
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(edit_resp.status(), 204);

    let edited = emby_db::repo::items::get_by_id(&pool, movie_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(edited.genres, serde_json::json!([]));
    assert_eq!(edited.locked_fields, serde_json::json!([]));
    let edited_locked: bool =
        sqlx::query_scalar("SELECT is_locked FROM media_entities WHERE id = $1")
            .bind(movie_entity_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(!edited_locked);
    let image_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM images WHERE owner_type = 'Entity' AND owner_id = $1",
    )
    .bind(movie_entity_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        image_count, 1,
        "Singleton external ID edit must preserve existing entity images"
    );

    // Restore genre for taxonomy policy test below, then test Metadata/Reset on a second temp movie
    let reset_movie_id = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            name: format!("Stage4 Reset {suffix}"),
            sort_name: Some("stage4 reset".into()),
            item_type: "Movie".into(),
            library_id: movie_lib_id,
            date_created: now,
            path: Some(format!("/tmp/stage4-reset-{suffix}.mkv")),
            provider_ids: serde_json::json!({ "Tmdb": format!("77003{suffix}") }),
            genres: serde_json::json!([unique_genre.clone()]),
            tags: serde_json::json!(["Stage4Secret"]),
            media_sources: serde_json::json!([]),
            media_streams: serde_json::json!([]),
            image_tags: serde_json::json!({}),
            backdrop_image_tags: serde_json::json!([]),
            people: serde_json::json!([]),
            studios: serde_json::json!([]),
            chapters: serde_json::json!([]),
            external_urls: serde_json::json!([]),
            remote_trailers: serde_json::json!([]),
            locked_fields: serde_json::json!([]),
            extra_data: serde_json::json!({}),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let reset_movie_entity_id: uuid::Uuid =
        sqlx::query_scalar("SELECT entity_id FROM media_versions WHERE id = $1")
            .bind(reset_movie_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    let reset_resp = app
        .post(&format!("/Items/Metadata/Reset?ItemIds={reset_movie_id}"))
        .header("X-Emby-Token", &admin_token)
        .send()
        .await
        .unwrap();
    assert_eq!(reset_resp.status(), 204);
    let remaining_provider_rows: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM media_entity_provider_ids WHERE entity_id = $1")
            .bind(reset_movie_entity_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        remaining_provider_rows, 0,
        "POST /Items/Metadata/Reset must clear media_entity_provider_ids"
    );

    // ── 2. Global /Shows/NextUp, IncludeNextUpInResume: false, Series played cascade & IsPlayed ──
    let series_id = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            name: format!("Stage4 剧集 {suffix}"),
            sort_name: Some("stage4 juji".into()),
            item_type: "Series".into(),
            library_id: tv_lib_id,
            date_created: now,
            is_folder: true,
            is_synthetic: true,
            media_sources: serde_json::json!([]),
            media_streams: serde_json::json!([]),
            provider_ids: serde_json::json!({}),
            image_tags: serde_json::json!({}),
            backdrop_image_tags: serde_json::json!([]),
            people: serde_json::json!([]),
            genres: serde_json::json!([]),
            studios: serde_json::json!([]),
            tags: serde_json::json!([]),
            chapters: serde_json::json!([]),
            external_urls: serde_json::json!([]),
            remote_trailers: serde_json::json!([]),
            locked_fields: serde_json::json!([]),
            extra_data: serde_json::json!({}),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let series_pub = emby_db::repo::items::get_by_id(&pool, series_id)
        .await
        .unwrap()
        .unwrap()
        .public_id;
    let season_id = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            name: "Season 1".into(),
            sort_name: Some("season 1".into()),
            item_type: "Season".into(),
            library_id: tv_lib_id,
            parent_id: Some(series_id),
            series_id: Some(series_id),
            index_number: Some(1),
            date_created: now,
            is_folder: true,
            is_synthetic: true,
            media_sources: serde_json::json!([]),
            media_streams: serde_json::json!([]),
            provider_ids: serde_json::json!({}),
            image_tags: serde_json::json!({}),
            backdrop_image_tags: serde_json::json!([]),
            people: serde_json::json!([]),
            genres: serde_json::json!([]),
            studios: serde_json::json!([]),
            tags: serde_json::json!([]),
            chapters: serde_json::json!([]),
            external_urls: serde_json::json!([]),
            remote_trailers: serde_json::json!([]),
            locked_fields: serde_json::json!([]),
            extra_data: serde_json::json!({ "SeriesName": format!("Stage4 剧集 {suffix}") }),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let ep1_id = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            name: "E01".into(),
            sort_name: Some("e01".into()),
            item_type: "Episode".into(),
            library_id: tv_lib_id,
            parent_id: Some(season_id),
            series_id: Some(series_id),
            season_id: Some(season_id),
            index_number: Some(1),
            parent_index_number: Some(1),
            date_created: now,
            path: Some(format!("/tmp/stage4-tv/S01E01-{suffix}.mkv")),
            media_sources: serde_json::json!([]),
            media_streams: serde_json::json!([]),
            provider_ids: serde_json::json!({}),
            image_tags: serde_json::json!({}),
            backdrop_image_tags: serde_json::json!([]),
            people: serde_json::json!([]),
            genres: serde_json::json!([]),
            studios: serde_json::json!([]),
            tags: serde_json::json!([]),
            chapters: serde_json::json!([]),
            external_urls: serde_json::json!([]),
            remote_trailers: serde_json::json!([]),
            locked_fields: serde_json::json!([]),
            extra_data: serde_json::json!({}),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let ep1_pub = emby_db::repo::items::get_by_id(&pool, ep1_id)
        .await
        .unwrap()
        .unwrap()
        .public_id;
    let ep2_id = emby_db::repo::items::insert(
        &pool,
        &emby_db::repo::items::MediaItemInsert {
            name: "E02".into(),
            sort_name: Some("e02".into()),
            item_type: "Episode".into(),
            library_id: tv_lib_id,
            parent_id: Some(season_id),
            series_id: Some(series_id),
            season_id: Some(season_id),
            index_number: Some(2),
            parent_index_number: Some(1),
            date_created: now,
            path: Some(format!("/tmp/stage4-tv/S01E02-{suffix}.mkv")),
            media_sources: serde_json::json!([]),
            media_streams: serde_json::json!([]),
            provider_ids: serde_json::json!({}),
            image_tags: serde_json::json!({}),
            backdrop_image_tags: serde_json::json!([]),
            people: serde_json::json!([]),
            genres: serde_json::json!([]),
            studios: serde_json::json!([]),
            tags: serde_json::json!([]),
            chapters: serde_json::json!([]),
            external_urls: serde_json::json!([]),
            remote_trailers: serde_json::json!([]),
            locked_fields: serde_json::json!([]),
            extra_data: serde_json::json!({}),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let ep2_pub = emby_db::repo::items::get_by_id(&pool, ep2_id)
        .await
        .unwrap()
        .unwrap()
        .public_id;

    // Mark E01 played, then call global /Shows/NextUp WITHOUT SeriesId
    assert_eq!(
        app.post(&format!("/Users/{admin_id}/PlayedItems/{ep1_pub}"))
            .header("X-Emby-Token", &admin_token)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    let global_next_up: serde_json::Value = app
        .get(&format!("/Shows/NextUp?UserId={admin_id}"))
        .header("X-Emby-Token", &admin_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let next_up_ids: Vec<&str> = global_next_up["Items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v["Id"].as_str())
        .collect();
    assert!(
        next_up_ids.contains(&ep2_pub.to_string().as_str()),
        "Global /Shows/NextUp (without SeriesId) must include E02, got {next_up_ids:?}"
    );

    // HomeSections advertises IncludeNextUpInResume = false
    let sections: serde_json::Value = app
        .get(&format!("/Users/{admin_id}/HomeSections"))
        .header("X-Emby-Token", &admin_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        sections
            .as_array()
            .unwrap()
            .iter()
            .all(|s| s["IncludeNextUpInResume"] == false),
        "HomeSections must advertise IncludeNextUpInResume: false"
    );

    // Before cascade: Series is NOT played
    let played_series_before: serde_json::Value = app
        .get(&format!(
            "/Users/{admin_id}/Items?ParentId={tv_lib_pub}&IncludeItemTypes=Series&IsPlayed=true"
        ))
        .header("X-Emby-Token", &admin_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(played_series_before["TotalRecordCount"], 0);

    // Mark Series played -> cascades to E02 -> Series UserData.Played = true & IsPlayed=true matches
    assert_eq!(
        app.post(&format!("/Users/{admin_id}/PlayedItems/{series_pub}"))
            .header("X-Emby-Token", &admin_token)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    let ep2_state = emby_db::repo::playstate::get(&pool, admin_id, ep2_id)
        .await
        .unwrap()
        .expect("Series mark_played must cascade to child Episode");
    assert!(ep2_state.played);

    let series_detail: serde_json::Value = app
        .get(&format!("/Users/{admin_id}/Items/{series_pub}"))
        .header("X-Emby-Token", &admin_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(series_detail["UserData"]["Played"], true);
    assert_eq!(series_detail["UserData"]["UnplayedItemCount"], 0);

    let played_series_after: serde_json::Value = app
        .get(&format!(
            "/Users/{admin_id}/Items?ParentId={tv_lib_pub}&IncludeItemTypes=Series&IsPlayed=true"
        ))
        .header("X-Emby-Token", &admin_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(played_series_after["TotalRecordCount"], 1);
    assert_eq!(
        played_series_after["Items"][0]["Id"],
        series_pub.to_string()
    );

    // Mark Series unplayed -> cascades back to all episodes
    assert_eq!(
        app.delete(&format!("/Users/{admin_id}/PlayedItems/{series_pub}"))
            .header("X-Emby-Token", &admin_token)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    let ep1_after = emby_db::repo::playstate::get(&pool, admin_id, ep1_id)
        .await
        .unwrap()
        .unwrap();
    assert!(!ep1_after.played);

    // ── 3. Playstate reliability: HideFromResume reset, progress-only client, stale batch guard ──
    assert_eq!(
        app.post(&format!(
            "/Users/{admin_id}/Items/{movie_pub}/HideFromResume?Hide=true"
        ))
        .header("X-Emby-Token", &admin_token)
        .send()
        .await
        .unwrap()
        .status(),
        200
    );
    // Report progress WITHOUT prior /Sessions/Playing call (also exercises /emby/Sessions/Playing/Progress public_id rewrite)
    let prog_resp = app
        .post("/emby/Sessions/Playing/Progress")
        .header("X-Emby-Token", &admin_token)
        .json(&serde_json::json!({
            "ItemId": movie_pub,
            "PositionTicks": 5_000_000_000_i64,
            "IsPaused": false
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(prog_resp.status(), 204);

    // Verify progress-only call populated sessions.now_playing_item_id so the batch worker accepts it
    let (admin_session_id, now_playing_id): (String, Option<uuid::Uuid>) = sqlx::query_as(
        "SELECT id, now_playing_item_id FROM sessions WHERE user_id = $1 ORDER BY last_activity_date DESC LIMIT 1",
    )
    .bind(admin_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        now_playing_id,
        Some(movie_id),
        "Progress-only client must populate sessions.now_playing_item_id on cache miss"
    );

    // Flush batched progress just like the server's background worker does
    let batch_ts: chrono::DateTime<chrono::Utc> = sqlx::query_scalar("SELECT NOW()")
        .fetch_one(&pool)
        .await
        .unwrap();
    let affected = emby_db::repo::playstate::record_playback_progress_batch(
        &pool,
        &[(
            admin_session_id.clone(),
            admin_id,
            movie_id,
            5_000_000_000,
            Some(72_000_000_000),
            None,
            batch_ts,
        )],
    )
    .await
    .unwrap();
    assert_eq!(affected, vec![admin_id]);
    let flushed = emby_db::repo::playstate::get(&pool, admin_id, movie_id)
        .await
        .unwrap()
        .expect("Progress-only client must flush playback_position_ticks");
    assert_eq!(flushed.playback_position_ticks, 5_000_000_000);
    assert!(
        flushed.last_played_date.is_some(),
        "Progress-only client must populate last_played_date"
    );
    assert!(
        !flushed.hide_from_resume,
        "Active progress must clear hide_from_resume"
    );

    let resume_admin: serde_json::Value = app
        .get(&format!("/Users/{admin_id}/Items/Resume?Limit=20"))
        .header("X-Emby-Token", &admin_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        resume_admin["Items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["Id"] == movie_pub.to_string()),
        "Replayed movie must reappear in /Items/Resume"
    );

    // Mark played, then confirm stale progress batch timestamp cannot overwrite played=true
    let stale_ts = batch_ts - chrono::Duration::seconds(30);
    assert_eq!(
        app.post(&format!("/Users/{admin_id}/PlayedItems/{movie_pub}"))
            .header("X-Emby-Token", &admin_token)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    let stale_affected = emby_db::repo::playstate::record_playback_progress_batch(
        &pool,
        &[(
            admin_session_id,
            admin_id,
            movie_id,
            4_000_000_000,
            Some(72_000_000_000),
            None,
            stale_ts,
        )],
    )
    .await
    .unwrap();
    assert!(
        stale_affected.is_empty(),
        "Stale progress batch must not overwrite mark_played"
    );
    let after_stale = emby_db::repo::playstate::get(&pool, admin_id, movie_id)
        .await
        .unwrap()
        .unwrap();
    assert!(after_stale.played);

    // ── 4. Tag access policy on Resume & Taxonomy ──
    let restricted_ts = chrono::Utc::now();
    emby_db::repo::playstate::record_playback_started(
        &pool,
        restricted_id,
        movie_id,
        restricted_ts,
    )
    .await
    .unwrap();
    emby_db::repo::playstate::record_playback_progress(
        &pool,
        restricted_id,
        movie_id,
        3_000_000_000,
        Some(72_000_000_000),
        None,
        chrono::Utc::now(),
    )
    .await
    .unwrap();
    let resume_restricted: serde_json::Value = app
        .get(&format!("/Users/{restricted_id}/Items/Resume?Limit=20"))
        .header("X-Emby-Token", &restricted_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        !resume_restricted["Items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["Id"] == movie_pub.to_string()),
        "Blocked tag item must be hidden from /Items/Resume"
    );
    // Re-tag genre on movie_id via HTTP so only blocked items hold `unique_genre`, then verify /Genres hides it
    assert_eq!(
        app.post(&format!("/Items/{movie_pub}"))
            .header("X-Emby-Token", &admin_token)
            .json(&serde_json::json!({
                "Genres": [unique_genre.clone()],
                "Tags": ["Stage4Secret"]
            }))
            .send()
            .await
            .unwrap()
            .status(),
        204
    );
    let genres_restricted: serde_json::Value = app
        .get(&format!("/Genres?UserId={restricted_id}"))
        .header("X-Emby-Token", &restricted_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        !genres_restricted["Items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["Name"] == unique_genre),
        "Taxonomy /Genres must exclude genres belonging solely to tag-blocked items"
    );

    // ── 5. JSON+Base64 Subtitle upload + PlaybackInfo TranscodingUrl + HLS master.m3u8 forwarding ──
    let sub_upload = app
        .post(&format!("/Items/{movie_pub}/Subtitles"))
        .header("X-Emby-Token", &admin_token)
        .json(&serde_json::json!({
            "Language": "chi",
            "Format": "srt",
            "IsForced": false,
            "IsHearingImpaired": false,
            "Data": "MQowMDowMDowMSwwMDAgLS0+IDAwOjAwOjAyLDAwMApIZWxsbwo="
        }))
        .send()
        .await
        .unwrap();
    assert!(
        sub_upload.status().is_success(),
        "Subtitle upload failed with status {}",
        sub_upload.status()
    );
    let movie_with_sub = emby_db::repo::items::get_by_id(&pool, movie_id)
        .await
        .unwrap()
        .unwrap();
    let ext_sub = movie_with_sub
        .media_streams
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["Type"] == "Subtitle" && s["IsExternal"] == true)
        .expect("JSON+Base64 upload must append an external subtitle stream");
    assert_eq!(ext_sub["Language"], "chi");
    assert_eq!(ext_sub["Codec"], "srt");
    let sub_index = ext_sub["Index"].as_i64().unwrap();
    let uploaded_sub_path = ext_sub["Path"].as_str().map(str::to_string);
    if let Some(ref sub_path) = uploaded_sub_path {
        let content = tokio::fs::read_to_string(sub_path).await.unwrap();
        assert!(
            content.contains("Hello"),
            "Decoded SRT must contain subtitle text"
        );
    }

    let playback_resp = app
        .post(&format!(
            "/Items/{movie_pub}/PlaybackInfo?UserId={admin_id}"
        ))
        .header("X-Emby-Token", &admin_token)
        .json(&serde_json::json!({
            "UserId": admin_id,
            "MaxStreamingBitrate": 1_500_000,
            "SubtitleStreamIndex": sub_index,
            "DeviceProfile": {
                "MaxStreamingBitrate": 1_500_000,
                "DirectPlayProfiles": [],
                "TranscodingProfiles": [{
                    "Container": "ts",
                    "Type": "Video",
                    "VideoCodec": "h264",
                    "AudioCodec": "aac",
                    "Protocol": "hls"
                }]
            }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(playback_resp.status(), 200);
    let playback_body: serde_json::Value = playback_resp.json().await.unwrap();
    let transcoding_url = playback_body["MediaSources"][0]["TranscodingUrl"]
        .as_str()
        .expect("Restricted DeviceProfile must produce TranscodingUrl");
    assert!(
        transcoding_url.starts_with("/Videos/") && transcoding_url.contains("/master.m3u8"),
        "Unexpected TranscodingUrl: {transcoding_url}"
    );
    assert!(transcoding_url.contains("MediaSourceId="));
    assert!(transcoding_url.contains(&format!("SubtitleStreamIndex={sub_index}")));

    let master_resp = app
        .get(transcoding_url)
        .header("X-Emby-Token", &admin_token)
        .send()
        .await
        .unwrap();
    assert_eq!(master_resp.status(), 200);
    let master_m3u8 = master_resp.text().await.unwrap();
    assert!(master_m3u8.contains("#EXTM3U"));
    assert!(
        master_m3u8.contains("main.m3u8"),
        "master.m3u8 must point to main.m3u8: {master_m3u8}"
    );
    assert!(
        master_m3u8.to_ascii_lowercase().contains("videobitrate=")
            || master_m3u8.contains("MaxStreamingBitrate="),
        "master.m3u8 must forward bitrate parameters to main.m3u8: {master_m3u8}"
    );
    assert!(
        master_m3u8.contains(&format!("SubtitleStreamIndex={sub_index}")),
        "master.m3u8 must forward SubtitleStreamIndex to main.m3u8: {master_m3u8}"
    );

    // Cleanup
    if let Some(ref sub_path) = uploaded_sub_path {
        let _ = tokio::fs::remove_file(sub_path).await;
    }
    let _ = tokio::fs::remove_file(&dummy_media_path).await;
    for id in [
        ep1_id,
        ep2_id,
        season_id,
        series_id,
        movie_id,
        reset_movie_id,
    ] {
        let _ = emby_db::repo::items::delete(&pool, id).await;
    }
    let _ = emby_db::repo::libraries::delete(&pool, tv_lib_id).await;
    let _ = emby_db::repo::libraries::delete(&pool, movie_lib_id).await;
    let _ = emby_db::repo::users::delete(&pool, admin_id).await;
    let _ = emby_db::repo::users::delete(&pool, restricted_id).await;
}
