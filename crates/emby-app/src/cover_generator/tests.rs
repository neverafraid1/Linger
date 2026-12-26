use super::*;

#[test]
fn hex_color_normalizer_accepts_short_and_long_hex_and_rejects_invalid() {
    assert_eq!(
        normalize_hex_color_flexible("#182235"),
        Some("#182235".to_string())
    );
    assert_eq!(
        normalize_hex_color_flexible(" #abc "),
        Some("#AABBCC".to_string())
    );
    assert_eq!(normalize_hex_color_flexible("#12345"), None);
    assert_eq!(normalize_hex_color_flexible("not-a-hex"), None);
}

#[test]
fn deterministic_shuffle_reproduces_order_per_seed() {
    let mut first = vec![1, 2, 3, 4, 5, 6, 7, 8];
    let mut second = first.clone();
    let mut third = first.clone();
    deterministic_shuffle(&mut first, 42);
    deterministic_shuffle(&mut second, 42);
    deterministic_shuffle(&mut third, 43);
    assert_eq!(first, second);
    assert_ne!(first, third);
}

#[test]
fn target_summary_detects_manual_vs_generated_covers() {
    let mut cfg = CoverGeneratorConfig::default();
    cfg.targets.insert(
        "library:10".to_string(),
        CoverTargetConfig {
            last_generated_tag: Some("gen-tag-1".to_string()),
            ..CoverTargetConfig::default()
        },
    );

    let generated = build_target_summary(
        &cfg,
        CoverTargetKind::Library,
        10,
        "华语电影".to_string(),
        Some("movies".to_string()),
        false,
        Some("gen-tag-1".to_string()),
    );
    assert!(generated.has_primary_image);
    assert!(generated.is_generated_cover);
    assert!(!generated.has_manual_cover);

    let manual = build_target_summary(
        &cfg,
        CoverTargetKind::Library,
        10,
        "华语电影".to_string(),
        Some("movies".to_string()),
        false,
        Some("manual-tag-2".to_string()),
    );
    assert!(manual.has_primary_image);
    assert!(!manual.is_generated_cover);
    assert!(manual.has_manual_cover);

    let empty = build_target_summary(
        &cfg,
        CoverTargetKind::Collection,
        20,
        "星际穿越合集".to_string(),
        None,
        false,
        None,
    );
    assert!(!empty.has_primary_image);
    assert!(!empty.is_generated_cover);
    assert!(!empty.has_manual_cover);
    assert_eq!(empty.default_aspect_ratio, CoverAspectRatio::Portrait2x3);
}

#[tokio::test]
async fn custom_font_storage_rejects_traversal_and_invalid_bytes()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    assert!(
        save_custom_font(dir.path(), "../evil.ttf", b"not-a-font".to_vec())
            .await
            .is_err()
    );
    assert!(
        save_custom_font(dir.path(), "bad.ttf", b"not-a-font".to_vec())
            .await
            .is_err()
    );
    assert!(delete_custom_font(dir.path(), "../evil.ttf").await.is_err());
    assert!(delete_custom_font(dir.path(), "smiley-sans").await.is_err());
    Ok(())
}

#[tokio::test]
async fn per_target_cover_locks_share_canonical_key_and_isolate_distinct_targets() {
    let (k1, id1) = parse_target_key_checked(" library:010 ").unwrap();
    let (k2, id2) = parse_target_key_checked("library:10").unwrap();
    let key_a = format_cover_target_key(k1, id1);
    let key_b = format_cover_target_key(k2, id2);
    assert_eq!(key_a, "library:10");
    assert_eq!(key_a, key_b);

    let lock_a = target_cover_lock(&key_a);
    let lock_b = target_cover_lock(&key_b);
    let lock_other = target_cover_lock("collection:10");

    let _guard_a = lock_a.try_lock().expect("first acquire must succeed");
    assert!(
        lock_b.try_lock().is_err(),
        "same canonical target key must share the per-target async mutex"
    );
    assert!(
        lock_other.try_lock().is_ok(),
        "distinct target keys must not block one another"
    );
}

#[test]
fn font_scale_wires_through_config_patch_and_request_params() {
    let mut cfg = CoverGeneratorConfig::default();
    assert_eq!(cfg.default_font_scale, CoverFontScale::Standard);

    let update_req = UpdateCoverGeneratorConfigRequest {
        default_font_scale: Some(CoverFontScaleDto::Large),
        ..UpdateCoverGeneratorConfigRequest::default()
    };
    apply_global_config_patch(&mut cfg, &update_req).unwrap();
    assert_eq!(cfg.default_font_scale, CoverFontScale::Large);

    let mut target_cfg = CoverTargetConfig::default();
    apply_target_config_patch(
        &mut target_cfg,
        CoverTargetConfigPatchDto {
            font_scale: Some(Some(CoverFontScaleDto::Compact)),
            ..CoverTargetConfigPatchDto::default()
        },
    )
    .unwrap();
    assert_eq!(target_cfg.font_scale, Some(CoverFontScale::Compact));

    apply_target_config_patch(
        &mut target_cfg,
        CoverTargetConfigPatchDto {
            font_scale: Some(None),
            ..CoverTargetConfigPatchDto::default()
        },
    )
    .unwrap();
    assert_eq!(target_cfg.font_scale, None);

    let resp = build_config_response(&cfg, Vec::new(), Vec::new());
    assert_eq!(resp.default_font_scale, CoverFontScaleDto::Large);

    let preview = preview_request_to_params(CoverPreviewRequest {
        target_key: "library:1".to_string(),
        font_scale: Some(CoverFontScaleDto::Compact),
        ..CoverPreviewRequest::default()
    })
    .unwrap();
    assert_eq!(preview.font_scale, Some(CoverFontScale::Compact));

    let generate = generate_request_to_params(CoverGenerateRequest {
        target_key: "collection:2".to_string(),
        font_scale: Some(CoverFontScaleDto::Large),
        ..CoverGenerateRequest::default()
    })
    .unwrap();
    assert_eq!(generate.overrides.font_scale, Some(CoverFontScale::Large));
}

#[test]
fn boxsets_sampling_round_robins_items() {
    let per_col = vec![
        vec![101, 102, 103, 104, 105],
        vec![201, 102, 203],
        vec![301, 302],
    ];
    let excluded: HashSet<i64> = [201].into_iter().collect();
    let sampled = sample_boxset_item_ids(&per_col, &excluded, 6);
    assert_eq!(
        sampled,
        vec![101, 301, 102, 302, 103, 203],
        "round-robin must sample fairly across public collections while skipping excluded and duplicate items"
    );
}

#[test]
fn universal_boxset_scope_intersects_active_non_admin_folders_ratings_and_tags() {
    let now = Utc::now();
    let make_user = |is_disabled: bool, policy: serde_json::Value| emby_db::models::UserRow {
        id: Uuid::new_v4(),
        name: "u".to_string(),
        password_hash: String::new(),
        policy,
        configuration: serde_json::json!({}),
        is_disabled,
        created_at: now,
        last_login_at: None,
        last_activity_at: None,
    };

    // Admin and disabled restricted users do not restrict universal scope.
    let admin = make_user(
        false,
        serde_json::json!({
            "IsAdministrator": true,
            "EnableAllFolders": false,
            "EnabledFolders": ["10"],
            "MaxParentalRating": 1,
            "BlockedTags": ["Secret"]
        }),
    );
    let disabled_row = make_user(
        true,
        serde_json::json!({
            "IsAdministrator": false,
            "EnableAllFolders": false,
            "EnabledFolders": [],
            "MaxParentalRating": 0
        }),
    );
    let disabled_policy = make_user(
        false,
        serde_json::json!({
            "IsAdministrator": false,
            "IsDisabled": true,
            "EnableAllFolders": false,
            "EnabledFolders": []
        }),
    );
    let unrestricted = compute_universal_boxset_scope(
        &[20, 10, 30],
        &[admin.clone(), disabled_row, disabled_policy],
    )
    .expect("all libraries remain accessible");
    assert_eq!(unrestricted.allowed_library_ids, vec![10, 20, 30]);
    assert_eq!(unrestricted.max_parental_rating, None);
    assert!(!unrestricted.exclude_unrated);
    assert!(unrestricted.blocked_tags.is_empty());

    // Active non-admin users intersect EnabledFolders, pick strictest MaxParentalRating,
    // union BlockedTags, and honor BlockUnratedItems.
    let user_a = make_user(
        false,
        serde_json::json!({
            "IsAdministrator": false,
            "EnableAllFolders": false,
            "EnabledFolders": ["10", "20"],
            "MaxParentalRating": 9,
            "BlockedTags": [" NSFW ", "Adult"]
        }),
    );
    let user_b = make_user(
        false,
        serde_json::json!({
            "IsAdministrator": false,
            "EnableAllFolders": false,
            "EnabledFolders": ["20", "30"],
            "MaxParentalRating": 5,
            "BlockUnratedItems": ["Movie", "Series"],
            "BlockedTags": ["adult", "Horror"]
        }),
    );
    let intersected =
        compute_universal_boxset_scope(&[10, 20, 30], &[admin, user_a.clone(), user_b])
            .expect("library 20 is shared");
    assert_eq!(intersected.allowed_library_ids, vec![20]);
    assert_eq!(intersected.max_parental_rating, Some(5));
    assert!(intersected.exclude_unrated);
    assert_eq!(
        intersected.blocked_tags,
        vec![
            "adult".to_string(),
            "horror".to_string(),
            "nsfw".to_string()
        ]
    );

    // Disjoint EnabledFolders yields None so a clean typography cover is rendered.
    let user_c = make_user(
        false,
        serde_json::json!({
            "IsAdministrator": false,
            "EnableAllFolders": false,
            "EnabledFolders": ["30"]
        }),
    );
    assert_eq!(
        compute_universal_boxset_scope(&[10, 20, 30], &[user_a, user_c]),
        None
    );

    // Boolean BlockUnratedItems and negative MaxParentalRating are also respected.
    let user_bool_unrated = make_user(
        false,
        serde_json::json!({
            "IsAdministrator": false,
            "BlockUnratedItems": true
        }),
    );
    let scope_unrated = compute_universal_boxset_scope(&[10], &[user_bool_unrated]).expect("scope");
    assert!(scope_unrated.exclude_unrated);

    let user_neg_rating = make_user(
        false,
        serde_json::json!({
            "IsAdministrator": false,
            "MaxParentalRating": -1
        }),
    );
    assert_eq!(
        compute_universal_boxset_scope(&[10], &[user_neg_rating]),
        None
    );
}
