use super::{
    LOCAL_SESSION_CACHE_LIMIT, SessionCache, prune_local_session_cache, session_cache_key,
    user_media_read_cache_key,
};
use uuid::Uuid;

#[test]
fn session_cache_key_does_not_expose_the_access_token() {
    let token = "sensitive-session-token";
    let key = session_cache_key(token);
    assert!(key.starts_with("session:"));
    assert!(!key.contains(token));
}

#[test]
fn user_media_cache_keys_are_isolated_by_user() {
    let first = Uuid::from_u128(1);
    let second = Uuid::from_u128(2);

    assert_ne!(
        user_media_read_cache_key(first, "latest"),
        user_media_read_cache_key(second, "latest")
    );
}

#[test]
fn local_session_cache_prunes_expired_entries_at_its_limit() {
    let sessions = dashmap::DashMap::new();
    let expiry = dashmap::DashMap::new();
    let expired_at = std::time::Instant::now() - std::time::Duration::from_secs(1);
    for index in 0..LOCAL_SESSION_CACHE_LIMIT {
        let token = format!("expired-{index}");
        sessions.insert(
            token.clone(),
            SessionCache {
                session_id: token.clone(),
                user_id: Uuid::nil(),
                user_name: None,
                device_id: "device".into(),
                is_admin: false,
                is_api_key: false,
                client_name: None,
                device_name: None,
            },
        );
        expiry.insert(token, expired_at);
    }
    prune_local_session_cache(&sessions, &expiry);
    sessions.insert(
        "fresh".into(),
        SessionCache {
            session_id: "fresh".into(),
            user_id: Uuid::nil(),
            user_name: None,
            device_id: "device".into(),
            is_admin: false,
            is_api_key: false,
            client_name: None,
            device_name: None,
        },
    );

    assert_eq!(sessions.len(), 1);
    assert!(sessions.contains_key("fresh"));
}

#[tokio::test]
async fn claimed_task_stays_registered_and_active_across_queue_handoff() {
    let state = test_state();
    let key = "RefreshLibrary";
    state.track_claimed_task(key);
    assert!(!state.wait_for_active_jobs(std::time::Duration::ZERO).await);
    assert!(state.cancel_running_task(key));
    let claim = state.take_claimed_task(key).unwrap();
    assert!(state.take_claimed_task(key).is_none());
    assert!(!state.wait_for_active_jobs(std::time::Duration::ZERO).await);
    assert_eq!(
        *claim.cancel_rx.borrow(),
        Some(super::CancelReason::UserRequested)
    );
    drop(claim);
    assert!(!state.cancel_running_task(key));
    assert!(state.wait_for_active_jobs(std::time::Duration::ZERO).await);
}

#[tokio::test]
async fn task_cancellation_guard_signals_and_cleans_up_channel() {
    let state = test_state();
    let (mut rx, guard) = state.register_task_cancellation("markers");
    assert!(!*rx.borrow());
    assert!(state.cancel_running_task("markers"));
    assert!(rx.wait_for(|cancelled| *cancelled).await.is_ok());
    drop(guard);
    assert!(!state.cancel_running_task("markers"));

    let (reason, supervisor) = state.register_job_cancellation("task:markers");
    let (mut rx, worker) = state.register_task_cancellation("markers");
    assert_eq!(
        state.cancel_all_jobs(super::CancelReason::ServerShutdown),
        1
    );
    assert!(rx.wait_for(|cancelled| *cancelled).await.is_ok());
    drop(worker);
    assert_eq!(*reason.borrow(), Some(super::CancelReason::ServerShutdown));
    assert!(state.cancel_running_task("markers"));
    drop(supervisor);
    assert!(!state.cancel_running_task("markers"));
}

#[test]
fn recently_deleted_path_is_library_scoped_and_expires_after_ttl() {
    let map = dashmap::DashMap::new();
    let now = std::time::Instant::now();
    let ttl = std::time::Duration::from_secs(60);
    let lib_a = 10_i64;
    let lib_b = 11_i64;

    super::record_recently_deleted_path_at(
        &map,
        lib_a,
        std::path::Path::new("/media/115//Movies/Foo.mkv"),
        now,
        ttl,
    );

    assert!(super::check_recently_deleted_path_at(
        &map,
        lib_a,
        std::path::Path::new("/media/115/Movies/Foo.mkv"),
        now + std::time::Duration::from_secs(5),
        ttl,
    ));
    // Another library sharing the same path MUST NOT be suppressed!
    assert!(!super::check_recently_deleted_path_at(
        &map,
        lib_b,
        std::path::Path::new("/media/115/Movies/Foo.mkv"),
        now + std::time::Duration::from_secs(5),
        ttl,
    ));
    assert!(!super::check_recently_deleted_path_at(
        &map,
        lib_a,
        std::path::Path::new("/media/115/Movies/Other.mkv"),
        now + std::time::Duration::from_secs(5),
        ttl,
    ));
    // Expired past TTL -> no longer suppressed
    assert!(!super::check_recently_deleted_path_at(
        &map,
        lib_a,
        std::path::Path::new("/media/115/Movies/Foo.mkv"),
        now + std::time::Duration::from_secs(61),
        ttl,
    ));
}

fn test_state() -> super::AppState {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgres://postgres:postgres@127.0.0.1:1/unused")
        .unwrap();
    let config = crate::config::AppConfig {
        database_url: "postgres://postgres:postgres@127.0.0.1:1/unused".into(),
        database_max_connections: 2,
        redis_url: None,
        redis_key_prefix: "test".into(),
        server_host: "127.0.0.1".into(),
        server_port: 8096,
        ffmpeg_path: std::path::PathBuf::from("ffmpeg"),
        ffprobe_path: std::path::PathBuf::from("ffprobe"),
        transcode_dir: std::env::temp_dir(),
        cache_dir: std::env::temp_dir(),
        config_dir: std::env::temp_dir(),
        data_dir: std::env::temp_dir(),
        server_id: "test-server".into(),
        web_dir: None,
    };
    let (fs_tx, _fs_rx) = tokio::sync::mpsc::channel(4);
    super::AppState::new(pool, config, fs_tx, None).0
}

#[tokio::test]
async fn visible_library_ids_reject_fills_started_before_invalidation() {
    let state = test_state();
    let reader = state.clone();
    let user_id = Uuid::nil();
    let epoch = reader.visible_library_ids_epoch();
    state.invalidate_all_visible_library_ids().await;
    reader
        .cache_visible_library_ids_if_current(user_id, vec![10], epoch)
        .await;
    assert_eq!(state.cached_visible_library_ids(user_id).await, None);

    let current = reader.visible_library_ids_epoch();
    reader
        .cache_visible_library_ids_if_current(user_id, vec![20], current)
        .await;
    assert_eq!(
        state.cached_visible_library_ids(user_id).await,
        Some(vec![20])
    );

    let before_user_policy_invalidation = reader.visible_library_ids_epoch();
    state.invalidate_user_authorization_cache(user_id).await;
    assert!(
        reader.visible_library_ids_epoch() > before_user_policy_invalidation,
        "per-user policy invalidation must advance visible_library_ids_epoch for active HLS checks"
    );
    reader
        .cache_visible_library_ids_if_current(user_id, vec![30], before_user_policy_invalidation)
        .await;
    assert_eq!(state.cached_visible_library_ids(user_id).await, None);

    let before_global_invalidation = reader.global_cache_epoch();
    state.invalidate_all_caches().await.unwrap();
    assert!(reader.global_cache_epoch() > before_global_invalidation);
    reader
        .cache_visible_library_ids_if_current(user_id, vec![20], current)
        .await;
    assert_eq!(state.cached_visible_library_ids(user_id).await, None);
}

#[tokio::test]
async fn media_epoch_and_scope_generations_are_shared_across_clones() {
    let state = test_state();
    let reader = state.clone();
    let ttl = std::time::Duration::from_secs(60);
    let users = [Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4()];
    let keys = users.map(|id| format!("item-detail:local:user:{id}:42:fields=abc"));
    let put = |key: &str| state.cache_item_detail_locally(key.into(), serde_json::json!(1), ttl);
    let hit = |key: &str| reader.cached_item_detail_locally(key).is_some();
    let shared = "item-detail:shared:42";
    let other = "item-detail:shared:420";
    put(shared);
    put(other);
    for key in &keys {
        put(key);
    }
    let before = reader.media_read_cache_epoch();
    state.invalidate_item_detail_caches(&[]).await;
    state.invalidate_users_media_read_cache(&[]).await;
    assert_eq!(reader.media_read_cache_epoch(), before);
    // Per-user invalidation advances only per-user epochs without advancing
    // the global media_read_cache_epoch.
    state.invalidate_users_media_read_cache(&users[..2]).await;
    assert_eq!(reader.media_read_cache_epoch(), before);
    assert_eq!(reader.user_media_read_cache_epoch(users[0]), (before, 1));
    assert_eq!(reader.user_media_read_cache_epoch(users[1]), (before, 1));
    assert_eq!(reader.user_media_read_cache_epoch(users[2]), (before, 0));
    assert!(!hit(&keys[0]) && !hit(&keys[1]));
    assert!(hit(&keys[2]) && hit(shared));
    put(&keys[0]);
    assert!(hit(&keys[0]));
    state.invalidate_user_media_read_cache(users[2]).await;
    assert_eq!(reader.media_read_cache_epoch(), before);
    assert_eq!(reader.user_media_read_cache_epoch(users[2]), (before, 1));
    assert!(!hit(&keys[2]) && hit(&keys[0]));
    state.invalidate_item_detail_caches(&[42, 42, 999]).await;
    assert_eq!(reader.media_read_cache_epoch(), before + 1);
    assert_eq!(
        reader.user_media_read_cache_epoch(users[0]),
        (before + 1, 1)
    );
    assert!(!state.local_item_cache_mut().items.contains_key(&999));
    assert!(!hit(&keys[0]) && !hit(shared) && hit(other));
    put(shared);
    assert!(hit(shared) && !hit(&keys[0]));
    state.invalidate_media_read_cache().await;
    assert_eq!(reader.media_read_cache_epoch(), before + 2);
    assert!(!hit(shared) && !hit(other));
    put(shared);
    state.invalidate_all_caches().await.unwrap();
    assert_eq!(reader.media_read_cache_epoch(), before + 3);
    assert!(!hit(shared));
}

#[tokio::test]
async fn capacity_eviction_retires_scope_and_expiry_metadata_on_replacement() {
    let state = test_state();
    state.set_item_detail_cache_limit(256);
    let ttl = std::time::Duration::from_secs(60);
    let short = std::time::Duration::from_secs(10);
    let key = format!("item-detail:local:user:{}:1", Uuid::new_v4());
    state.cache_item_detail_locally(key.clone(), serde_json::json!(1), short);
    state.cache_item_detail_locally(key.clone(), serde_json::json!(2), ttl);
    state.cache_item_detail_locally("item-detail:shared:2".into(), serde_json::json!(2), short);
    for i in 3..=257 {
        state.cache_item_detail_locally(
            format!("item-detail:shared:{i}"),
            serde_json::json!(i),
            ttl,
        );
    }
    assert_eq!(
        state.cached_item_detail_locally(&key),
        Some(serde_json::json!(2))
    );
    assert!(
        state
            .cached_item_detail_locally("item-detail:shared:2")
            .is_none()
    );
    let cache = state.local_item_cache_mut();
    assert_eq!(cache.entries.len(), 256);
    assert_eq!(cache.expiry.len(), 256);
    assert_eq!(cache.items.len(), 256);
    assert_eq!(cache.users.len(), 1);
    assert_eq!(cache.items[&1].entries, 1);
}

#[tokio::test]
async fn item_detail_cache_limit_and_scoped_invalidation_preserve_unrelated_items() {
    let state = test_state();
    let user_id = Uuid::new_v4();
    let item_a = 100_i64;
    let item_b = 101_i64;
    let ttl = std::time::Duration::from_secs(60);

    state.cache_item_detail_locally(
        format!("item-detail:shared:{item_a}"),
        serde_json::json!({"id": "a"}),
        ttl,
    );
    state.cache_item_detail_response_locally(
        format!("item-detail:local:user:{user_id}:{item_a}:fields=abc"),
        bytes::Bytes::from_static(b"{}"),
        ttl,
    );
    state.cache_item_detail_locally(
        format!("item-detail:shared:{item_b}"),
        serde_json::json!({"id": "b"}),
        ttl,
    );

    state.invalidate_item_detail_caches(&[item_a]).await;
    assert!(
        state
            .cached_item_detail_locally(&format!("item-detail:shared:{item_a}"))
            .is_none()
    );
    assert!(
        state
            .cached_item_detail_response_locally(&format!(
                "item-detail:local:user:{user_id}:{item_a}:fields=abc"
            ))
            .is_none()
    );
    assert!(
        state
            .cached_item_detail_locally(&format!("item-detail:shared:{item_b}"))
            .is_some()
    );

    // Dynamic cache limit shrinks cleanly to minimum bound (256)
    state.set_item_detail_cache_limit(512);
    assert_eq!(state.item_detail_cache_limit(), 512);
    for i in 0..300_i64 {
        state.cache_item_detail_locally(
            format!("item-detail:shared:{}", 1000 + i),
            serde_json::json!({"i": i}),
            ttl,
        );
    }
    state.set_item_detail_cache_limit(256);
    assert_eq!(state.item_detail_cache_limit(), 256);
    let cache = state.local_item_cache_mut();
    assert_eq!(cache.entries.len(), 256);
    assert_eq!(cache.expiry.len(), 256);
    assert_eq!(cache.items.len(), 256);
    assert!(cache.users.is_empty());
}

#[tokio::test]
async fn show_episodes_local_cache_invalidates_per_user_and_globally() {
    let state = test_state();
    let user_a = Uuid::new_v4();
    let user_b = Uuid::new_v4();
    let series_id = 4242_i64;
    let ttl = std::time::Duration::from_secs(60);
    let key_a = format!("show-episodes:{user_a}:{series_id}:deadbeef");
    let key_b = format!("show-episodes:{user_b}:{series_id}:cafebabe");

    state.cache_item_detail_response_locally(
        key_a.clone(),
        bytes::Bytes::from_static(b"{\"Items\":[\"a\"]}"),
        ttl,
    );
    state.cache_item_detail_response_locally(
        key_b.clone(),
        bytes::Bytes::from_static(b"{\"Items\":[\"b\"]}"),
        ttl,
    );
    assert!(state.cached_item_detail_response_locally(&key_a).is_some());
    assert!(state.cached_item_detail_response_locally(&key_b).is_some());

    // Per-user invalidation clears only user_a's show-episodes cache.
    state.invalidate_user_media_read_cache(user_a).await;
    assert!(state.cached_item_detail_response_locally(&key_a).is_none());
    assert!(state.cached_item_detail_response_locally(&key_b).is_some());

    // Global invalidation clears remaining users as well.
    state.invalidate_media_read_cache().await;
    assert!(state.cached_item_detail_response_locally(&key_b).is_none());
}

#[tokio::test]
async fn catalog_media_cache_epoch_survives_user_playstate_but_advances_on_catalog_invalidation() {
    let state = test_state();
    let user_id = Uuid::new_v4();
    let start = state.catalog_media_cache_epoch();

    // User playstate and single-item detail invalidations must not churn
    // catalog-wide artwork metadata caches.
    state.invalidate_user_media_read_cache(user_id).await;
    state.invalidate_item_detail_caches(&[42]).await;
    assert_eq!(state.catalog_media_cache_epoch(), start);

    // Catalog, resource-kind, and full cache invalidations advance immediately.
    state.invalidate_media_read_cache().await;
    assert_eq!(state.catalog_media_cache_epoch(), start + 1);
    state.invalidate_media_resource_kind(42);
    assert_eq!(state.catalog_media_cache_epoch(), start + 2);
    state.invalidate_all_caches().await.unwrap();
    assert_eq!(state.catalog_media_cache_epoch(), start + 3);
}

#[test]
fn playback_track_preferences_defaults_and_sanitization() {
    let defaults = super::PlaybackTrackPreferences::default();
    assert_eq!(defaults.audio_language_order, vec!["original"]);
    assert_eq!(
        defaults.subtitle_language_order,
        vec![
            "zh-hans-bilingual",
            "zh-hans",
            "zh-hant-bilingual",
            "zh-hant",
            "zho"
        ]
    );
    assert_eq!(defaults.subtitle_mode, "Smart");
    assert!(defaults.prefer_external_subtitles);
    assert!(defaults.prefer_ass_subtitles);
    assert!(defaults.prefer_text_subtitles);

    let serialized = serde_json::to_value(&defaults).unwrap();
    assert_eq!(serialized["SubtitleMode"], "Smart");
    assert_eq!(
        serialized["AudioLanguageOrder"],
        serde_json::json!(["original"])
    );

    let dirty = super::PlaybackTrackPreferences {
        audio_language_order: vec![
            "  ZH-Mandarin ".into(),
            "zh-mandarin".into(),
            "bad-token!".into(),
            "EN".into(),
            "jpn".into(),
            "a".into(),
            "abcd".into(),
            "Original".into(),
        ],
        subtitle_language_order: (0_u8..25)
            .map(|i| {
                let c1 = (b'a' + (i / 26)) as char;
                let c2 = (b'a' + (i % 26)) as char;
                format!("{c1}{c2}")
            })
            .collect(),
        subtitle_mode: "onlyforced".into(),
        prefer_external_subtitles: false,
        prefer_ass_subtitles: true,
        prefer_text_subtitles: false,
    }
    .sanitized();

    assert_eq!(
        dirty.audio_language_order,
        vec!["zh-mandarin", "en", "jpn", "original"]
    );
    assert_eq!(dirty.subtitle_language_order.len(), 16);
    assert_eq!(dirty.subtitle_language_order[0], "aa");
    assert_eq!(dirty.subtitle_language_order[15], "ap");
    assert_eq!(dirty.subtitle_mode, "OnlyForced");

    let from_invalid_json = super::PlaybackTrackPreferences::from_json_str("not json");
    assert_eq!(from_invalid_json, defaults);

    let from_val = super::PlaybackTrackPreferences::from_json_value(&serde_json::json!({
        "SubtitleMode": "hearingimpaired",
        "AudioLanguageOrder": ["ZH_CANTONESE", "invalid_123", "zh-cantonese", "yue"],
        "PreferAssSubtitles": false
    }));
    assert_eq!(from_val.subtitle_mode, "HearingImpaired");
    assert_eq!(from_val.audio_language_order, vec!["zh-cantonese", "yue"]);
    assert!(!from_val.prefer_ass_subtitles);
    assert!(from_val.prefer_external_subtitles);
    assert_eq!(
        super::PlaybackTrackPreferences::from_json_str(r#"{"SubtitleMode":"Bogus"}"#).subtitle_mode,
        "Smart"
    );
}

#[test]
fn item_detail_scopes_extracts_user_and_item_for_all_key_variants() {
    let user_id = Uuid::new_v4();
    assert_eq!(
        super::item_detail_scopes(&format!("item-detail:user:{user_id}:42")),
        (Some(user_id), Some(42))
    );
    assert_eq!(
        super::item_detail_scopes(&format!("item-detail:user:{user_id}:42:fields=abc")),
        (Some(user_id), Some(42))
    );
    assert_eq!(
        super::item_detail_scopes(&format!("item-detail:local:user:{user_id}:99:fields=1")),
        (Some(user_id), Some(99))
    );
    assert_eq!(
        super::item_detail_scopes("item-detail:user:42"),
        (None, Some(42))
    );
    assert_eq!(
        super::item_detail_scopes("item-detail:shared:77"),
        (None, Some(77))
    );
}

#[tokio::test]
async fn item_detail_if_current_guards_stale_fills_and_trim_prunes_invalidated_before_live() {
    let state = test_state();
    state.set_item_detail_cache_limit(256);
    let user_id = Uuid::new_v4();
    let long_ttl = std::time::Duration::from_secs(120);
    let short_ttl = std::time::Duration::from_secs(30);

    let stale_epoch = state.media_read_cache_epoch();
    state.invalidate_item_detail_caches(&[1]).await;
    state.cache_item_detail_locally_if_current(
        "item-detail:shared:1".into(),
        serde_json::json!({"stale": true}),
        long_ttl,
        stale_epoch,
    );
    assert!(
        state
            .cached_item_detail_locally("item-detail:shared:1")
            .is_none(),
        "stale reader must not stamp current epoch after invalidation"
    );

    let current_epoch = state.media_read_cache_epoch();
    state.cache_item_detail_locally_if_current(
        format!("item-detail:user:{user_id}:500"),
        serde_json::json!({"v": 1}),
        long_ttl,
        current_epoch,
    );
    assert!(
        state
            .cached_item_detail_locally(&format!("item-detail:user:{user_id}:500"))
            .is_some()
    );
    // Both user and item invalidations reach `item-detail:user:{uuid}:{item_id}`.
    state.invalidate_user_media_read_cache(user_id).await;
    assert!(
        state
            .cached_item_detail_locally(&format!("item-detail:user:{user_id}:500"))
            .is_none()
    );

    // Fill 128 long-TTL entries, invalidate them, then fill 256 short-TTL live entries:
    // trim_to must prune the 128 invalidated long-TTL entries instead of evicting live ones.
    state.invalidate_media_read_cache().await;
    for i in 0..128_i64 {
        state.cache_item_detail_locally(
            format!("item-detail:shared:{}", 2000 + i),
            serde_json::json!(i),
            long_ttl,
        );
    }
    let dead_ids: Vec<i64> = (2000..2128).collect();
    state.invalidate_item_detail_caches(&dead_ids).await;
    for i in 0..256_i64 {
        state.cache_item_detail_locally(
            format!("item-detail:shared:{}", 3000 + i),
            serde_json::json!(i),
            short_ttl,
        );
    }
    for i in 0..256_i64 {
        assert!(
            state
                .cached_item_detail_locally(&format!("item-detail:shared:{}", 3000 + i))
                .is_some(),
            "live short-TTL entry {i} must survive because invalidated slots were pruned first"
        );
    }
}

#[tokio::test]
async fn api_key_multi_device_sessions_and_auth_epochs_reject_stale_fills() {
    let state = test_state();
    let user_a = Uuid::new_v4();
    let user_b = Uuid::new_v4();

    let mk_session = |sid: &str, uid: Uuid, dev: &str| super::CachedSession {
        session_id: sid.into(),
        user_id: uid,
        user_name: Some("Alice".into()),
        device_id: dev.into(),
        is_admin: true,
        is_api_key: true,
        client_name: Some("Infuse".into()),
        device_name: Some(dev.into()),
    };

    let init_epoch = state.auth_cache_epoch();
    state
        .cache_api_key_session_if_current(
            "shared-api-key",
            "apple-tv",
            mk_session("s1", user_a, "apple-tv"),
            init_epoch,
        )
        .await;
    state
        .cache_api_key_session_if_current(
            "shared-api-key",
            "iphone",
            mk_session("s2", user_a, "iphone"),
            init_epoch,
        )
        .await;
    state
        .cache_api_key_session_if_current(
            "other-api-key",
            "ipad",
            mk_session("s3", user_b, "ipad"),
            init_epoch,
        )
        .await;

    assert_eq!(
        state
            .cached_api_key_session("shared-api-key", "apple-tv")
            .await
            .unwrap()
            .session_id,
        "s1"
    );
    assert_eq!(
        state
            .cached_api_key_session("shared-api-key", "iphone")
            .await
            .unwrap()
            .session_id,
        "s2"
    );

    // Device eviction bumps auth_cache_epoch, removes only that device's API-key slot,
    // and rejects stale fills started before the eviction.
    let before_device_evict = state.auth_cache_epoch();
    state.remove_cached_device_sessions("apple-tv").await;
    assert!(state.auth_cache_epoch() > before_device_evict);
    state
        .cache_api_key_session_if_current(
            "shared-api-key",
            "apple-tv",
            mk_session("s1-stale", user_a, "apple-tv"),
            before_device_evict,
        )
        .await;
    assert!(
        state
            .cached_api_key_session("shared-api-key", "apple-tv")
            .await
            .is_none()
    );
    assert!(
        state
            .cached_api_key_session("shared-api-key", "iphone")
            .await
            .is_some()
    );

    // Token eviction bumps auth_cache_epoch, removes remaining devices sharing that API key
    // without touching other keys, and rejects stale session fills.
    let before_token_evict = state.auth_cache_epoch();
    state.remove_cached_session("shared-api-key").await;
    assert!(state.auth_cache_epoch() > before_token_evict);
    state
        .cache_session_if_current(
            "shared-api-key",
            mk_session("s2-stale", user_a, "iphone"),
            before_token_evict,
        )
        .await;
    assert!(state.cached_session("shared-api-key").await.is_none());
    assert!(
        state
            .cached_api_key_session("shared-api-key", "iphone")
            .await
            .is_none()
    );
    assert!(
        state
            .cached_api_key_session("other-api-key", "ipad")
            .await
            .is_some()
    );

    // Session-ID eviction and user session eviction also bump auth_cache_epoch.
    let before_id_evict = state.auth_cache_epoch();
    state.evict_cached_sessions_by_ids(&["s3".into()]).await;
    assert!(state.auth_cache_epoch() > before_id_evict);
    assert!(
        state
            .cached_api_key_session("other-api-key", "ipad")
            .await
            .is_none()
    );

    let before_user_evict = state.auth_cache_epoch();
    state.remove_cached_user_sessions(user_a).await;
    assert!(state.auth_cache_epoch() > before_user_evict);

    // User authorization invalidation bumps auth_cache_epoch and rejects stale policy fills.
    let old_auth_epoch = state.auth_cache_epoch();
    state.invalidate_user_authorization_cache(user_b).await;
    assert!(state.auth_cache_epoch() > old_auth_epoch);
    state
        .cache_user_policy_if_current(
            user_b,
            serde_json::json!({"IsAdministrator": true}),
            old_auth_epoch,
        )
        .await;
    assert!(state.cached_user_policy(user_b).await.is_none());

    let cur_auth_epoch = state.auth_cache_epoch();
    state
        .cache_user_policy_if_current(
            user_b,
            serde_json::json!({"IsAdministrator": false}),
            cur_auth_epoch,
        )
        .await;
    assert_eq!(
        state.cached_user_policy(user_b).await,
        Some(serde_json::json!({"IsAdministrator": false}))
    );

    // User-scoped local item-detail response fill rejects stale user_epoch
    // even when global media_read_cache_epoch has NOT changed.
    let ttl = std::time::Duration::from_secs(60);
    let stale_user_epoch = state.user_media_read_cache_epoch(user_a);
    let user_key = format!("item-detail:local:user:{user_a}:88");
    state.invalidate_user_media_read_cache(user_a).await;
    assert_eq!(state.media_read_cache_epoch(), stale_user_epoch.0);
    state.cache_item_detail_response_locally_for_user_if_current(
        user_key.clone(),
        bytes::Bytes::from_static(b"{\"stale\":true}"),
        ttl,
        stale_user_epoch,
    );
    assert!(
        state
            .cached_item_detail_response_locally(&user_key)
            .is_none(),
        "stale user_epoch fill must be rejected even when global media_read_cache_epoch is unchanged"
    );
    let fresh_user_epoch = state.user_media_read_cache_epoch(user_a);
    state.cache_item_detail_response_locally_for_user_if_current(
        user_key.clone(),
        bytes::Bytes::from_static(b"{\"fresh\":true}"),
        ttl,
        fresh_user_epoch,
    );
    assert_eq!(
        state
            .cached_item_detail_response_locally(&user_key)
            .as_deref(),
        Some(&b"{\"fresh\":true}"[..])
    );
}
