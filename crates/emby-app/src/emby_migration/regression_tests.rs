use super::*;

#[test]
fn path_mapping_uses_longest_boundary_match() {
    let mappings = validate_path_mappings(vec![
        PathMapping {
            from: "/media".into(),
            to: "/mnt".into(),
        },
        PathMapping {
            from: "/media/movies".into(),
            to: "/library/films".into(),
        },
    ])
    .unwrap();
    assert_eq!(
        remap_path("/media/movies/A/A.strm", &mappings),
        "/library/films/A/A.strm"
    );
    assert_eq!(
        remap_path("/mediabox/A.strm", &mappings),
        "/mediabox/A.strm"
    );
}

#[test]
fn imported_options_ignore_unknown_source_settings() {
    let source = SourceLibrary {
        id: "library".into(),
        guid: Some("26e9e0fc043c4d31b26778d582c4464b".into()),
        item_id: "item".into(),
        primary_image_item_id: None,
        primary_image_tag: None,
        primary_image_data_url: None,
        name: "Movies".into(),
        collection_type: "movies".into(),
        locations: vec!["/source".into()],
        missing_locations: Vec::new(),
        library_options: json!({
            "PreferredMetadataLanguage": "zh-CN",
            "UnknownFutureEmbyOption": true,
        }),
        supported: true,
    };
    let options = imported_library_options(&source, &["/target".into()], "server");
    assert_eq!(options["PreferredMetadataLanguage"], "zh-CN");
    assert!(options.get("UnknownFutureEmbyOption").is_none());
    assert_eq!(options["PathInfos"][0]["Path"], "/target");
}

#[test]
fn person_identity_prefers_global_provider_ids() {
    assert_eq!(
        person_identity(&json!({ "Tmdb": "1892" }), "server", "42", "Actor"),
        "tmdb-person-1892"
    );
    assert_eq!(
        person_identity(&json!({ "Tvdb": "99" }), "server", "42", "Actor"),
        "tvdb-person-99"
    );
}

#[test]
fn source_library_keeps_all_identifiers_used_by_emby() {
    let library = source_library(&json!({
        "Id": "28902",
        "Guid": "26e9e0fc043c4d31b26778d582c4464b",
        "ItemId": "28902",
        "PrimaryImageItemId": "poster-owner",
        "PrimaryImageTag": "poster-tag",
        "Name": "Movies",
        "CollectionType": "movies",
        "Locations": ["/source/movies"],
        "LibraryOptions": {},
    }))
    .unwrap();
    assert_eq!(library.id, "28902");
    assert_eq!(
        library.guid.as_deref(),
        Some("26e9e0fc043c4d31b26778d582c4464b")
    );
    assert_eq!(library.item_id, "28902");
    assert_eq!(
        library.primary_image_item_id.as_deref(),
        Some("poster-owner")
    );
    assert_eq!(library.primary_image_tag.as_deref(), Some("poster-tag"));
    assert!(library.supported);
}

#[test]
fn source_boxset_library_is_selectable_without_a_media_path() {
    let library = source_library(&json!({
        "Id": "collections",
        "ItemId": "2861",
        "Name": "Collections",
        "CollectionType": "boxsets",
        "Locations": [],
        "LibraryOptions": {},
    }))
    .unwrap();
    assert_eq!(library.collection_type, "boxsets");
    assert!(library.locations.is_empty());
    assert!(library.supported);
}

#[test]
fn preview_image_is_embedded_as_a_safe_data_url() {
    let image = DownloadedImage {
        bytes: vec![0xff, 0xd8, 0xff],
        content_type: Some("image/jpeg".into()),
    };
    assert_eq!(
        preview_image_data_url(image).as_deref(),
        Some("data:image/jpeg;base64,/9j/")
    );

    let oversized = DownloadedImage {
        bytes: vec![0; MAX_PREVIEW_IMAGE_BYTES + 1],
        content_type: Some("image/jpeg".into()),
    };
    assert!(preview_image_data_url(oversized).is_none());
}

#[test]
fn placeholder_media_info_requires_positive_size_and_bitrate() {
    let placeholder = vec![json!({
        "Size": 0,
        "Bitrate": 0,
        "Container": "strm",
        "MediaStreams": []
    })];
    assert!(imported_media_info_is_incomplete(
        &json!({ "Size": 0, "Bitrate": 0 }),
        &placeholder,
    ));
    assert!(imported_media_info_is_incomplete(&json!({}), &[],));

    let known_size = vec![json!({ "Size": 1024, "Bitrate": 0 })];
    assert!(imported_media_info_is_incomplete(&json!({}), &known_size,));
    let known_bitrate = vec![json!({ "Size": 0, "Bitrate": 8_000_000 })];
    assert!(imported_media_info_is_incomplete(
        &json!({}),
        &known_bitrate,
    ));

    let missing_streams = vec![json!({ "Size": 1024, "Bitrate": 8_000_000 })];
    assert!(imported_media_info_is_incomplete(
        &json!({}),
        &missing_streams
    ));

    let complete = vec![json!({
        "Size": 1024,
        "Bitrate": 8_000_000,
        "MediaStreams": [{ "Type": "Video", "Codec": "hevc" }]
    })];
    assert!(!imported_media_info_is_incomplete(&json!({}), &complete));
}

#[test]
fn playable_stream_detection_rejects_subtitle_only_arrays() {
    assert!(!streams_have_audio_or_video(&json!([
        { "Type": "Subtitle", "Codec": "srt" }
    ])));
    assert!(streams_have_audio_or_video(&json!([
        { "Type": "Subtitle", "Codec": "srt" },
        { "Type": "Audio", "Codec": "aac" }
    ])));
}

#[test]
fn artwork_descriptors_deduplicate_primary_and_index_backdrops() {
    assert_eq!(
        image_descriptors(&json!({
            "ImageTags": { "Primary": "p", "Backdrop": "b0" },
            "BackdropImageTags": ["b0", "b1"],
            "Chapters": [{ "ImageTag": "c0" }],
        })),
        vec![
            ("Backdrop".into(), 0),
            ("Backdrop".into(), 1),
            ("Chapter".into(), 0),
            ("Primary".into(), 0),
        ]
    );
}

#[test]
fn hierarchy_target_falls_back_to_series_and_season_number() {
    let target = 42_i64;
    let context = LibraryImportContext {
        source_series_season_targets: HashMap::from([(("source-series".into(), 1), target)]),
        ..Default::default()
    };
    let source = json!({
        "Id": "source-season",
        "Type": "Season",
        "SeriesId": "source-series",
        "IndexNumber": 1,
    });

    assert_eq!(hierarchy_target(&source, &context), Some(target));
}

#[test]
fn user_folder_permissions_are_rewritten_to_linlang_library_ids() {
    let target = 10_i64;
    let mut policy = json!({
        "EnableAllFolders": false,
        "EnabledFolders": ["source-guid", "missing"],
        "EnableContentDeletionFromFolders": ["source-guid"],
        "BlockedMediaFolders": ["source-guid", "PrivateFolderName"],
    });
    rewrite_user_library_policy(
        &mut policy,
        &HashMap::from([("source-guid".into(), target)]),
    );
    assert_eq!(policy["EnabledFolders"], json!(["10"]));
    assert_eq!(policy["EnableContentDeletionFromFolders"], json!(["10"]));
    assert_eq!(
        policy["BlockedMediaFolders"],
        json!(["10", "PrivateFolderName"])
    );
}

#[test]
fn conflicting_path_mappings_are_rejected() {
    let err = validate_path_mappings(vec![
        PathMapping {
            from: "/media/movies".into(),
            to: "/target/a".into(),
        },
        PathMapping {
            from: "/MEDIA/MOVIES/".into(),
            to: "/target/b".into(),
        },
    ])
    .unwrap_err();
    assert!(err.to_string().contains("Conflicting PathMappings"));
}

#[test]
fn user_library_preferences_are_rewritten_and_unknown_views_are_dropped() {
    let target = 12_i64;
    let mut configuration = json!({
        "OrderedViews": ["source-guid", "missing"],
        "LatestItemsExcludes": ["missing", "source-guid"],
        "MyMediaExcludes": [],
    });
    rewrite_user_library_configuration(
        &mut configuration,
        &HashMap::from([("source-guid".into(), target)]),
    );
    let mapped = json!(["12"]);
    assert_eq!(configuration["OrderedViews"], mapped);
    assert_eq!(configuration["LatestItemsExcludes"], mapped);
    assert_eq!(configuration["MyMediaExcludes"], json!([]));
}

#[test]
fn image_descriptors_include_each_backdrop_once() {
    assert_eq!(
        image_descriptors(&json!({
            "ImageTags": { "Primary": "a", "Backdrop": "b" },
            "BackdropImageTags": ["b", "c"],
            "Chapters": [
                { "ImageTag": "chapter-a" },
                { "ImageTag": null },
                { "ImageTag": "chapter-c" }
            ],
        })),
        vec![
            ("Backdrop".into(), 0),
            ("Backdrop".into(), 1),
            ("Chapter".into(), 0),
            ("Chapter".into(), 2),
            ("Primary".into(), 0),
        ]
    );
}

#[test]
fn media_stream_paths_follow_the_same_mapping_as_media_files() {
    let mut streams = json!([
        { "Type": "Subtitle", "Path": "D:\\Media\\Movie\\Movie.zh.srt" },
        { "Type": "Audio" }
    ]);
    let mappings = validate_path_mappings(vec![PathMapping {
        from: "D:\\Media".into(),
        to: "/media".into(),
    }])
    .unwrap();
    remap_media_stream_paths(&mut streams, &mappings);
    assert_eq!(streams[0]["Path"], "/media/Movie/Movie.zh.srt");
    assert!(streams[1].get("Path").is_none());
}

#[test]
fn rewrite_user_library_policy_and_configuration_normalize_guid_case_and_hyphens() {
    let movies_id = 10_i64;
    let tv_id = 11_i64;
    let mut mappings = HashMap::new();
    // Simulate VirtualFolders storing hyphenated uppercase GUIDs while Emby
    // UserPolicy/UserConfiguration store 32-char compact lowercase GUIDs (and vice versa).
    mappings.insert("A1B2C3D4-E5F6-4708-9012-34567890ABCD".to_owned(), movies_id);
    mappings.insert("b2c3d4e5f6a74819a1234567890abcde".to_owned(), tv_id);

    let mut policy = json!({
        "EnableAllFolders": false,
        "EnabledFolders": ["a1b2c3d4e5f64708901234567890abcd"],
        "EnableContentDeletionFromFolders": ["a1b2c3d4-e5f6-4708-9012-34567890abcd"],
        "BlockedMediaFolders": ["B2C3D4E5-F6A7-4819-A123-4567890ABCDE", "KeepLiteralName"]
    });
    rewrite_user_library_policy(&mut policy, &mappings);

    assert_eq!(
        policy["EnabledFolders"],
        json!(["10"]),
        "EnabledFolders must match across GUID hyphenation and case differences"
    );
    assert_eq!(
        policy["EnableContentDeletionFromFolders"],
        json!(["10"]),
        "EnableContentDeletionFromFolders must match across GUID case differences"
    );
    assert_eq!(
        policy["BlockedMediaFolders"],
        json!(["11", "KeepLiteralName"]),
        "BlockedMediaFolders must rewrite GUIDs regardless of format while preserving literal names"
    );

    let mut configuration = json!({
        "OrderedViews": ["a1b2c3d4e5f64708901234567890abcd", "B2C3D4E5-F6A7-4819-A123-4567890ABCDE"],
        "LatestItemsExcludes": ["B2C3D4E5-F6A7-4819-A123-4567890ABCDE"]
    });
    rewrite_user_library_configuration(&mut configuration, &mappings);
    assert_eq!(configuration["OrderedViews"], json!(["10", "11"]));
    assert_eq!(configuration["LatestItemsExcludes"], json!(["11"]));
}

#[test]
fn strict_value_items_page_tracker_and_self_source_guard_avoid_500() {
    let missing_items =
        strict_value_items(&json!({"error": "unexpected"}), "library items").unwrap_err();
    assert!(matches!(missing_items, AppError::BadGateway(_)));

    let mut tracker = PageTracker::new("library items");
    tracker.next_start().unwrap();
    let truncated = tracker.record_page(&[], Some(5)).unwrap_err();
    assert!(matches!(truncated, AppError::BadGateway(_)));

    let mut dup_tracker = PageTracker::new("library items");
    dup_tracker.next_start().unwrap();
    dup_tracker
        .record_page(&[json!({"Id": "1"})], Some(2))
        .unwrap();
    dup_tracker.next_start().unwrap();
    let repeated = dup_tracker
        .record_page(&[json!({"Id": "1"})], Some(2))
        .unwrap_err();
    assert!(matches!(repeated, AppError::BadGateway(_)));

    assert!(matches!(
        reject_self_source_server("abc-123", "ABC-123"),
        Err(AppError::ValidationError(_))
    ));
    assert!(reject_self_source_server("source-123", "local-456").is_ok());
}

#[tokio::test]
async fn populate_missing_locations_reports_only_missing_or_non_directory_paths_for_supported_libraries()
 {
    let temp = tempfile::tempdir().unwrap();
    let existing_dir = temp.path().join("movies");
    tokio::fs::create_dir_all(&existing_dir).await.unwrap();
    let regular_file = temp.path().join("not-a-dir.txt");
    tokio::fs::write(&regular_file, b"hello").await.unwrap();
    let missing_dir = temp.path().join("missing-tv");

    let existing_str = existing_dir.to_string_lossy().into_owned();
    let file_str = regular_file.to_string_lossy().into_owned();
    let missing_str = missing_dir.to_string_lossy().into_owned();

    let mut libraries = vec![
        SourceLibrary {
            id: "movies".into(),
            guid: None,
            item_id: "movies".into(),
            primary_image_item_id: None,
            primary_image_tag: None,
            primary_image_data_url: None,
            name: "Movies".into(),
            collection_type: "movies".into(),
            locations: vec![
                existing_str.clone(),
                file_str.clone(),
                missing_str.clone(),
                missing_str.clone(),
            ],
            missing_locations: Vec::new(),
            library_options: json!({}),
            supported: true,
        },
        SourceLibrary {
            id: "playlists".into(),
            guid: None,
            item_id: "playlists".into(),
            primary_image_item_id: None,
            primary_image_tag: None,
            primary_image_data_url: None,
            name: "Playlists".into(),
            collection_type: "playlists".into(),
            locations: vec![missing_str.clone()],
            missing_locations: Vec::new(),
            library_options: json!({}),
            supported: false,
        },
    ];

    populate_missing_locations(&mut libraries).await;

    assert_eq!(libraries[0].missing_locations, vec![file_str, missing_str]);
    assert!(libraries[1].missing_locations.is_empty());

    let serialized = serde_json::to_value(&libraries[0]).unwrap();
    assert_eq!(serialized["MissingLocations"].as_array().unwrap().len(), 2);
}

#[test]
fn library_progress_budget_counts_each_item_once_without_doubling_or_plus_one_inflation() {
    // 1. Single-pass 710-movie library: total becomes 710 (not 1421), finish does not add +1
    let mut progress = MigrationProgress {
        total: 1,
        ..Default::default()
    };
    let mut budget = LibraryProgressBudget::new();
    budget.add_pass_estimate(&mut progress, 710);
    assert_eq!(progress.total, 710);
    for _ in 0..710 {
        budget.record_item_processed(&mut progress);
    }
    budget.finish(&mut progress);
    assert_eq!(progress.processed, 710);
    assert_eq!(progress.total, 710);

    // 2. Two-pass TV library: 200 episodes + 15 series/seasons = 215 total
    let mut tv_progress = MigrationProgress {
        total: 1,
        ..Default::default()
    };
    let mut tv_budget = LibraryProgressBudget::new();
    tv_budget.add_pass_estimate(&mut tv_progress, 200);
    assert_eq!(tv_progress.total, 200);
    tv_budget.add_pass_estimate(&mut tv_progress, 15);
    assert_eq!(tv_progress.total, 215);

    // 3. Empty library: consumes its 1 reserved slot on finish
    let mut empty_progress = MigrationProgress {
        total: 1,
        ..Default::default()
    };
    let mut empty_budget = LibraryProgressBudget::new();
    empty_budget.add_pass_estimate(&mut empty_progress, 0);
    empty_budget.finish(&mut empty_progress);
    assert_eq!(empty_progress.processed, 1);
    assert_eq!(empty_progress.total, 1);

    // 4. Under-reported TotalRecordCount never lets processed exceed total
    let mut overflow_progress = MigrationProgress {
        total: 1,
        ..Default::default()
    };
    let mut overflow_budget = LibraryProgressBudget::new();
    overflow_budget.add_pass_estimate(&mut overflow_progress, 2);
    for _ in 0..4 {
        overflow_budget.record_item_processed(&mut overflow_progress);
    }
    assert_eq!(overflow_progress.processed, 4);
    assert_eq!(overflow_progress.total, 4);
}

#[test]
fn global_progress_messages_avoid_page_local_counts_and_phase_transition_clears_stale_item() {
    let people_msg = format_people_progress("动画电影", 300, 710);
    assert_eq!(people_msg, "正在准备媒体库 动画电影 的人物资料：300 / 710");
    assert!(!people_msg.contains("/ 250"));
    assert!(!people_msg.contains("已等待"));

    let artwork_msg = format_artwork_progress("火星特快", 505, 710);
    assert_eq!(artwork_msg, "正在导入媒体图片：505 / 710（火星特快）");

    let mut progress = MigrationProgress {
        phase: "artwork".into(),
        current_name: Some("火星特快".into()),
        current_type: Some("Image".into()),
        ..Default::default()
    };
    progress.enter_phase(
        "people",
        Some("动画电影"),
        Some("Library"),
        format_people_progress("动画电影", 250, 710),
    );
    assert_eq!(progress.phase, "people");
    assert_eq!(progress.current_name.as_deref(), Some("动画电影"));
    assert_eq!(progress.current_type.as_deref(), Some("Library"));
}

#[tokio::test]
async fn bounded_stream_pipeline_runs_workers_concurrently_and_drains_all_results() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let active = Arc::new(AtomicUsize::new(0));
    let max_active = Arc::new(AtomicUsize::new(0));
    let active_clone = Arc::clone(&active);
    let max_clone = Arc::clone(&max_active);

    let mut pipeline = BoundedStreamPipeline::spawn(4, 8, move |item: usize| {
        let active = Arc::clone(&active_clone);
        let max_active = Arc::clone(&max_clone);
        async move {
            let now = active.fetch_add(1, Ordering::SeqCst) + 1;
            max_active.fetch_max(now, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(20)).await;
            active.fetch_sub(1, Ordering::SeqCst);
            if item == 7 {
                Err(format!("boom-{item}"))
            } else {
                Ok(item * 10)
            }
        }
    });

    let mut seen = Vec::new();
    for i in 0..12 {
        pipeline.send(i).await;
        while let Some(res) = pipeline.try_recv() {
            seen.push(res);
        }
    }
    pipeline.close_inputs();
    while let Some(result) = pipeline.recv().await {
        seen.push(result);
    }
    pipeline.join().await;

    assert_eq!(seen.len(), 12);
    assert!(
        max_active.load(Ordering::SeqCst) >= 2,
        "bounded pipeline must overlap worker execution concurrently"
    );
    assert!(
        max_active.load(Ordering::SeqCst) <= 4,
        "bounded pipeline must respect concurrency cap"
    );
    let errors: Vec<_> = seen.iter().filter_map(|r| r.as_ref().err()).collect();
    assert_eq!(errors, vec![&"boom-7".to_string()]);
}

#[test]
fn migration_progress_cancel_marks_terminal_cancelled_state_without_error() {
    let mut progress = MigrationProgress {
        phase: "metadata".into(),
        current_name: Some("Episode 1".into()),
        current_type: Some("Episode".into()),
        ..Default::default()
    };
    progress.cancel(CancelReason::UserRequested);
    assert!(progress.done);
    assert!(progress.cancelled);
    assert_eq!(progress.phase, "cancelled");
    assert_eq!(progress.message, "已手动停止导入任务");
    assert!(progress.error.is_none());
    assert!(progress.current_name.is_none());
    assert!(progress.current_type.is_none());
}

#[tokio::test]
async fn migration_shutdown_interrupts_stalled_upstream_work() {
    let registry = emby_core::jobs::JobCancellationRegistry::new();
    let (mut rx, _guard) = registry.register("import:stalled");
    let work = until_cancelled(&mut rx, std::future::pending::<()>());
    let (result, signalled) =
        tokio::join!(tokio::time::timeout(Duration::from_secs(1), work), async {
            tokio::task::yield_now().await;
            registry.cancel_all(CancelReason::ServerShutdown)
        });
    assert_eq!(signalled, 1);
    assert!(matches!(result, Ok(None)));
    assert_eq!(*rx.borrow(), Some(CancelReason::ServerShutdown));
}

#[tokio::test]
async fn migration_cancel_registry_signals_matching_job_and_clears_on_drop() {
    let registry = emby_core::jobs::JobCancellationRegistry::new();
    let job_a = format!("import:{}", Uuid::new_v4());
    let job_b = format!("import:{}", Uuid::new_v4());

    assert!(!registry.cancel(&job_a, CancelReason::UserRequested));

    let (mut rx, guard) = registry.register(&job_a);
    assert!(!is_cancelled(&rx));
    assert!(!registry.cancel(&job_b, CancelReason::UserRequested));
    assert!(!is_cancelled(&rx));

    assert!(registry.cancel(&job_a, CancelReason::UserRequested));
    wait_cancelled(&mut rx).await;
    assert_eq!(*rx.borrow(), Some(CancelReason::UserRequested));

    drop(guard);
    assert!(!registry.cancel(&job_a, CancelReason::UserRequested));
}

#[test]
fn migration_progress_shutdown_cancellation_preserves_reason() {
    let mut progress = MigrationProgress::default();
    progress.cancel(CancelReason::ServerShutdown);
    assert!(progress.done && progress.cancelled);
    assert_eq!(progress.phase, "cancelled");
    assert_eq!(progress.message, "服务关闭导致导入中断");
    assert_eq!(
        progress.error.as_deref(),
        Some("SERVER_SHUTDOWN: Linlang shutting down")
    );
}

#[test]
fn normalized_people_includes_cached_primary_image_tag_and_skips_completed_chunks() {
    let mut cache = PersonImportCache::default();
    let items = vec![json!({
        "People": [
            { "Id": "p1", "Name": "Hayao Miyazaki", "Type": "Director", "Role": "" },
            { "Id": "p2", "Name": "Joe Hisaishi", "Type": "Composer" }
        ]
    })];
    assert_eq!(uncached_people(&items, &cache).len(), 2);
    cache.insert(
        "p1".into(),
        CachedPerson {
            identity: "tmdb-person-608".into(),
            id: Some(101),
            tag: Some("tag-608".into()),
            completed: true,
        },
    );
    assert_eq!(uncached_people(&items, &cache).len(), 1);
    cache.insert(
        "p2".into(),
        CachedPerson {
            identity: "tmdb-person-609".into(),
            id: Some(102),
            tag: None,
            completed: false,
        },
    );
    assert!(uncached_people(&items, &cache).contains_key("p2"));
    cache.get_mut("p2").unwrap().completed = true;
    assert!(uncached_people(&items, &cache).is_empty());
    assert!(uncached_people(&[json!({"Name": "NoPeople"})], &cache).is_empty());

    let people = normalized_people(&items[0], "srv-1", &cache);
    let arr = people.as_array().unwrap();
    assert_eq!(arr.len(), 2);
    assert_eq!(arr[0]["Id"], "tmdb-person-608");
    assert_eq!(arr[0]["PublicId"], "101");
    assert_eq!(arr[0]["PrimaryImageTag"], "tag-608");
    assert_eq!(arr[1]["Id"], "tmdb-person-609");
    assert_eq!(arr[1]["PublicId"], "102");
    assert!(arr[1].get("PrimaryImageTag").is_none());
}

#[tokio::test]
async fn directory_presence_cache_checks_files_within_roots_and_caches_readdir() {
    let root = tempfile::tempdir().unwrap();
    let lib_root = root.path().join("tv");
    let season_dir = lib_root.join("Show").join("Season 01");
    tokio::fs::create_dir_all(&season_dir).await.unwrap();
    let ep1 = season_dir.join("S01E01.mkv");
    let ep2 = season_dir.join("S01E02.strm");
    let outside = root.path().join("outside.mkv");
    tokio::fs::write(&ep1, b"video").await.unwrap();
    tokio::fs::write(&ep2, b"http://example.test/video.mkv")
        .await
        .unwrap();
    tokio::fs::write(&outside, b"outside").await.unwrap();

    let allowed_roots = vec![lib_root.clone()];
    let mut cache = DirectoryPresenceCache::default();

    assert!(cache.file_exists(&ep1, &allowed_roots).await);
    assert!(cache.file_exists(&ep2, &allowed_roots).await);
    assert!(
        !cache
            .file_exists(&season_dir.join("S01E03.mkv"), &allowed_roots)
            .await
    );
    assert_eq!(cache.cached_dir_count(), 1);
    assert!(!cache.file_exists(&season_dir, &allowed_roots).await);
    assert!(!cache.file_exists(&outside, &allowed_roots).await);
    let traversal = lib_root
        .join("Show")
        .join("..")
        .join("..")
        .join("outside.mkv");
    assert!(!cache.file_exists(&traversal, &allowed_roots).await);
    assert!(!path_is_within_roots(
        Path::new("tv/Show/S01E01.mkv"),
        &allowed_roots
    ));
    assert_eq!(cache.cached_dir_count(), 2);
}

#[test]
fn derive_episode_hierarchy_paths_handles_season_flat_and_root_layouts() {
    let roots = vec![std::path::PathBuf::from("/media/tv")];

    assert_eq!(
        derive_episode_hierarchy_paths(
            Path::new("/media/tv/Show A/Season 01/Show A S01E01.mkv"),
            &roots
        ),
        (
            Some("/media/tv/Show A".into()),
            Some("/media/tv/Show A/Season 01".into()),
        )
    );
    assert_eq!(
        derive_episode_hierarchy_paths(
            Path::new("/media/tv/Show A/Specials/Show A S00E01.mkv"),
            &roots
        ),
        (
            Some("/media/tv/Show A".into()),
            Some("/media/tv/Show A/Specials".into()),
        )
    );
    assert_eq!(
        derive_episode_hierarchy_paths(Path::new("/media/tv/Show B/Show B S01E01.mkv"), &roots),
        (Some("/media/tv/Show B".into()), None)
    );
    assert_eq!(
        derive_episode_hierarchy_paths(Path::new("/media/tv/Seasons of Love/S01E01.mkv"), &roots),
        (Some("/media/tv/Seasons of Love".into()), None)
    );
    assert_eq!(
        derive_episode_hierarchy_paths(Path::new("/media/tv/Loose S01E01.mkv"), &roots),
        (None, None)
    );
}
