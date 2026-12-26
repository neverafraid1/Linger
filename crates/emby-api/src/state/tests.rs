use super::{
    CachedRenderedImage, ImageDimensionCache, ImageRenderScheduler, InflightRenderJoin,
    KeyedAsyncLocks, RenderedImageMemoryCache, SharedRenderError, normalize_log_level,
};
use dashmap::DashMap;
use std::{sync::Arc, time::Duration};
use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;
use uuid::Uuid;

fn rendered_image(size: usize) -> CachedRenderedImage {
    CachedRenderedImage {
        bytes: bytes::Bytes::from(vec![0; size]),
        mime: "image/jpeg",
    }
}

#[test]
fn rendered_image_memory_cache_enforces_byte_budget_lru_order_entry_cap_and_zero_disable() {
    let cache = RenderedImageMemoryCache::new(100, 60);
    let a = rendered_image(40);
    assert!(cache.insert("a".into(), a.clone()));
    assert!(cache.insert("b".into(), rendered_image(40)));
    let hit = cache.get("a").unwrap();
    assert_eq!(hit.bytes.as_ptr(), a.bytes.as_ptr());
    assert!(cache.insert("c".into(), rendered_image(40)));
    assert_eq!(cache.get("b"), None);
    assert_eq!(cache.current_bytes(), 80);
    assert_eq!(cache.len(), 2);
    assert_eq!(cache.get("a"), Some(a.clone()));
    assert!(cache.get("c").is_some());

    assert!(!cache.insert("big".into(), rendered_image(61)));
    assert_eq!(cache.get("a"), Some(a));
    assert!(cache.get("c").is_some());
    assert_eq!(cache.current_bytes(), 80);

    // Replacing the older key promotes it and charges only its new size.
    assert!(cache.insert("a".into(), rendered_image(60)));
    assert_eq!(cache.current_bytes(), 100);
    assert!(cache.insert("d".into(), rendered_image(10)));
    assert_eq!(cache.get("c"), None);
    assert_eq!(cache.get("a"), Some(rendered_image(60)));
    assert_eq!(cache.current_bytes(), 70);
    assert_eq!(cache.len(), 2);

    // Reuse a freed slot, then evict multiple entries in one insertion.
    assert!(cache.insert("e".into(), rendered_image(30)));
    assert!(cache.insert("f".into(), rendered_image(60)));
    assert_eq!(cache.current_bytes(), 90);
    assert_eq!(cache.len(), 2);
    assert!(cache.get("e").is_some());
    assert!(cache.get("f").is_some());

    let small = RenderedImageMemoryCache::new(10, 60);
    assert!(small.insert("a".into(), rendered_image(10)));
    assert!(!small.insert("a".into(), rendered_image(11)));
    assert_eq!(small.get("a"), Some(rendered_image(10)));

    let disabled = RenderedImageMemoryCache::new(0, 512 * 1024);
    assert!(!disabled.insert("a".into(), rendered_image(1)));
    assert_eq!(disabled.len(), 0);
}

#[test]
fn image_dimension_cache_bounds_entries_and_returns_cached_dimensions() {
    let cache = ImageDimensionCache::new(2);
    cache.insert("tag1".into(), (100, 150));
    cache.insert("tag2".into(), (200, 300));
    cache.insert("tag1".into(), (120, 180));
    assert_eq!(cache.get("tag1"), Some((120, 180)));
    cache.insert("tag3".into(), (300, 450));
    assert_eq!(cache.len(), 2);
    assert_eq!(cache.get("tag1"), None);
    assert_eq!(cache.get("tag2"), Some((200, 300)));
    assert_eq!(cache.get("tag3"), Some((300, 450)));

    let disabled = ImageDimensionCache::new(0);
    disabled.insert("tag1".into(), (100, 150));
    assert_eq!(disabled.len(), 0);
}

#[tokio::test]
async fn inflight_render_cancels_only_when_all_queued_waiters_drop_and_completes_once_running() {
    let inflight_renders = Arc::new(DashMap::new());
    let join = |key: &str| InflightRenderJoin::join_or_start(&inflight_renders, key.to_owned());
    let leader = |key: &str| {
        let InflightRenderJoin::Leader { job, waiter, entry } = join(key) else {
            panic!("expected a leader for {key}");
        };
        (job, waiter, entry)
    };
    let follower = |key: &str| {
        let InflightRenderJoin::Follower { job, waiter } = join(key) else {
            panic!("expected a follower for {key}");
        };
        (job, waiter)
    };
    let limit = Duration::from_secs(1);

    let (job, waiter, entry) = leader("key1");
    let (shared, other) = follower("key1");
    assert!(Arc::ptr_eq(&job, &shared));
    drop(waiter);
    assert!(job.begin_running());
    job.finish(Ok(rendered_image(10)));
    assert_eq!(
        timeout(limit, shared.wait_result()).await.unwrap().unwrap(),
        rendered_image(10)
    );
    drop(other);
    drop(entry);

    let (job, waiter, entry) = leader("key2");
    let (_, other) = follower("key2");
    drop(waiter);
    let mut cancelled = Box::pin(job.wait_until_cancelled());
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    assert!(cancelled.as_mut().poll(&mut cx).is_pending());
    drop(other);
    timeout(limit, cancelled).await.unwrap();
    timeout(limit, job.wait_until_cancelled()).await.unwrap();
    assert!(!job.begin_running());
    assert!(!inflight_renders.contains_key("key2"));
    // Recreate the window between marking a job cancelled and removing its entry.
    inflight_renders.insert("key2".into(), Arc::clone(&job));
    let (replacement, new_waiter, new_entry) = leader("key2");
    assert!(!Arc::ptr_eq(&job, &replacement));
    drop(entry);
    assert!(inflight_renders.contains_key("key2"));
    drop(new_waiter);
    drop(new_entry);

    let (job, waiter, entry) = leader("key3");
    assert!(job.begin_running());
    assert!(!job.begin_running());
    drop(waiter);
    assert!(inflight_renders.contains_key("key3"));
    job.finish(Ok(rendered_image(20)));
    job.finish(Err(SharedRenderError::Failed("late result".into())));
    assert_eq!(
        timeout(limit, job.wait_result()).await.unwrap().unwrap(),
        rendered_image(20)
    );
    drop(entry);
    assert!(!inflight_renders.contains_key("key3"));

    for running in [false, true] {
        let (job, _waiter, entry) = leader("aborted");
        let (shared, _other) = follower("aborted");
        let mut result = Box::pin(shared.wait_result());
        if running {
            assert!(job.begin_running());
            assert!(result.as_mut().poll(&mut cx).is_pending());
        }
        drop(entry);
        assert!(matches!(
            timeout(limit, result).await.unwrap(),
            Err(SharedRenderError::Failed(message)) if message == "Image render task aborted"
        ));
        assert!(!inflight_renders.contains_key("aborted"));
    }
}

#[test]
fn session_events_coalesce_and_only_one_publisher_owns_refreshes() {
    let updates = super::SessionUpdates::default();
    updates.invalidate();
    let (first, worker) = updates.subscribe();
    let mut changes = worker.unwrap();
    let snapshot = super::ActiveSessionSnapshot {
        generation: 1,
        refreshed_at: Some(std::time::Instant::now()),
        ..Default::default()
    };
    assert!(snapshot.is_current(*changes.borrow()));
    let (second, duplicate) = updates.subscribe();
    assert!(duplicate.is_none());
    for _ in 0..100 {
        updates.invalidate();
    }
    assert!(changes.has_changed().unwrap());
    assert!(!snapshot.is_current(*changes.borrow()));
    assert_eq!(*changes.borrow_and_update(), 101);
    assert!(!changes.has_changed().unwrap());
    drop(first);
    assert!(!updates.retire_if_idle());
    drop(second);
    assert!(updates.retire_if_idle());
    assert!(updates.subscribe().1.is_some());
}

#[test]
fn normalizes_supported_log_levels() {
    assert_eq!(normalize_log_level("debug"), Ok("debug"));
    assert_eq!(normalize_log_level(" WARNING "), Ok("warn"));
    assert!(normalize_log_level("verbose").is_err());
}

#[tokio::test]
async fn media_info_probe_locks_are_shared_and_released() {
    let locks = KeyedAsyncLocks::default();
    let item_id = Uuid::new_v4();
    let first = locks.lock_for(item_id.to_string());
    let second = locks.lock_for(item_id.to_string());
    assert!(Arc::ptr_eq(&first, &second));

    drop(first);
    drop(second);
    let replacement = locks.lock_for(item_id.to_string());
    assert_eq!(Arc::strong_count(&replacement), 1);
}

#[tokio::test]
async fn keyed_locks_serialize_same_cache_miss() {
    let locks = Arc::new(KeyedAsyncLocks::<String>::default());
    let first = locks.lock_for("poster-variant".into());
    let first_guard = first.lock().await;
    let second = locks.lock_for("poster-variant".into());
    let (entered_tx, mut entered_rx) = oneshot::channel();
    tokio::spawn(async move {
        let _second_guard = second.lock().await;
        let _ = entered_tx.send(());
    });
    tokio::task::yield_now().await;
    assert!(entered_rx.try_recv().is_err());

    drop(first_guard);
    assert!(entered_rx.await.is_ok());
}

#[tokio::test]
async fn image_render_scheduler_prefers_latest_request_without_starving_other_users() {
    let scheduler = Arc::new(ImageRenderScheduler::new(1));
    let first_user = Uuid::new_v4();
    let second_user = Uuid::new_v4();
    let active = scheduler.acquire(first_user).await.unwrap();
    let (order_tx, mut order_rx) = mpsc::unbounded_channel();

    for (user_id, label) in [
        (first_user, "oldest"),
        (second_user, "other-user"),
        (first_user, "latest"),
    ] {
        let scheduler = Arc::clone(&scheduler);
        let order_tx = order_tx.clone();
        tokio::spawn(async move {
            let _permit = scheduler.acquire(user_id).await.unwrap();
            let _ = order_tx.send(label);
        });
        tokio::task::yield_now().await;
    }
    drop(order_tx);
    drop(active);

    let mut order = Vec::new();
    for _ in 0..3 {
        order.push(
            tokio::time::timeout(std::time::Duration::from_secs(1), order_rx.recv())
                .await
                .expect("scheduler should wake a waiting request")
                .expect("sender should remain available"),
        );
    }
    assert_eq!(order, ["latest", "other-user", "oldest"]);
}

#[tokio::test]
async fn image_render_scheduler_never_discards_a_queued_request() {
    let scheduler = Arc::new(ImageRenderScheduler::new(1));
    let user_id = Uuid::new_v4();
    let active = scheduler.acquire(user_id).await.unwrap();
    let (done_tx, mut done_rx) = mpsc::unbounded_channel();

    for label in 0..17 {
        let scheduler = Arc::clone(&scheduler);
        let done_tx = done_tx.clone();
        tokio::spawn(async move {
            let _permit = scheduler.acquire(user_id).await.unwrap();
            let _ = done_tx.send(label);
        });
        tokio::task::yield_now().await;
    }
    drop(done_tx);
    drop(active);

    let mut completed = Vec::new();
    while completed.len() < 17 {
        completed.push(
            tokio::time::timeout(std::time::Duration::from_secs(1), done_rx.recv())
                .await
                .expect("scheduler should wake every queued request")
                .expect("request sender should remain available"),
        );
    }
    completed.sort_unstable();
    assert_eq!(completed, (0..17).collect::<Vec<_>>());
}

#[tokio::test]
async fn image_render_scheduler_allows_its_bounded_parallelism() {
    let scheduler = Arc::new(ImageRenderScheduler::new(2));
    let first = scheduler.acquire(Uuid::new_v4()).await.unwrap();
    let second = tokio::time::timeout(
        std::time::Duration::from_millis(50),
        scheduler.acquire(Uuid::new_v4()),
    )
    .await
    .expect("second lane should be admitted immediately")
    .unwrap();

    let waiting_scheduler = Arc::clone(&scheduler);
    let (entered_tx, mut entered_rx) = oneshot::channel();
    tokio::spawn(async move {
        let _third = waiting_scheduler.acquire(Uuid::new_v4()).await.unwrap();
        let _ = entered_tx.send(());
    });
    tokio::task::yield_now().await;
    assert!(entered_rx.try_recv().is_err());

    drop(first);
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(1), entered_rx)
            .await
            .expect("queued request should enter after a lane is released")
            .is_ok()
    );
    drop(second);
}

#[tokio::test]
async fn image_render_scheduler_set_max_concurrent_wakes_waiters_live() {
    let scheduler = Arc::new(ImageRenderScheduler::new(1));
    let first = scheduler.acquire(Uuid::new_v4()).await.unwrap();

    let waiting_scheduler = Arc::clone(&scheduler);
    let (entered_tx, mut entered_rx) = oneshot::channel();
    tokio::spawn(async move {
        let _second = waiting_scheduler.acquire(Uuid::new_v4()).await.unwrap();
        let _ = entered_tx.send(());
    });
    tokio::task::yield_now().await;
    assert!(entered_rx.try_recv().is_err());

    // Raising concurrency live must immediately wake the queued waiter
    // without waiting for `first` to drop.
    scheduler.set_max_concurrent(3);
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(200), entered_rx)
            .await
            .expect("raising max_concurrent must immediately admit queued waiter")
            .is_ok()
    );
    drop(first);
}

#[tokio::test]
async fn image_render_scheduler_recovers_slot_when_granted_waiter_is_cancelled_before_polling() {
    let scheduler = Arc::new(ImageRenderScheduler::new(1));
    let user_id = Uuid::new_v4();

    // Hold the sole lane.
    let active = scheduler.acquire(user_id).await.unwrap();

    // Poll a queued future once so its oneshot sender is registered, then
    // never poll it again. Dropping `active` transfers the armed permit
    // into `doomed_waiter`'s oneshot channel; dropping `doomed_waiter`
    // afterwards must automatically release the lane.
    let mut doomed_waiter = Box::pin(scheduler.acquire(user_id));
    let noop_waker = std::task::Waker::noop();
    let mut cx = std::task::Context::from_waker(noop_waker);
    assert!(doomed_waiter.as_mut().poll(&mut cx).is_pending());

    // Also register a burst of waiters that disconnect before `release()`.
    for _ in 0..32 {
        let mut cancelled = Box::pin(scheduler.acquire(user_id));
        assert!(cancelled.as_mut().poll(&mut cx).is_pending());
        drop(cancelled);
    }

    drop(active);
    // `doomed_waiter` now holds the granted permit unread inside its channel.
    drop(doomed_waiter);

    // If the slot leaked, this acquire would hang forever.
    let next = tokio::time::timeout(
        std::time::Duration::from_millis(200),
        scheduler.acquire(user_id),
    )
    .await
    .expect("cancelled waiter must not leak the render slot")
    .unwrap();
    drop(next);

    let queue = scheduler.queue.lock().unwrap();
    assert_eq!(queue.active, 0);
    assert!(queue.pending.is_empty());
}

#[test]
fn login_rate_limiter_enforces_account_and_ip_windows_and_clears_on_success() {
    use super::{LOGIN_ACCOUNT_LOCKOUT, LOGIN_IP_LOCKOUT, LOGIN_IP_MAX_FAILURES, LoginRateLimiter};
    use std::time::{Duration, Instant};

    let limiter = LoginRateLimiter::default();
    let ip: std::net::IpAddr = "203.0.113.42".parse().unwrap();
    let start = Instant::now();

    for _ in 0..4 {
        assert!(limiter.check_at(start, ip, "alice").is_ok());
        limiter.record_failure_at(start, ip, "alice");
    }
    assert!(limiter.check_at(start, ip, "alice").is_ok());
    // 5th failure locks out (ip, alice) for 5 minutes while bob remains allowed.
    limiter.record_failure_at(start, ip, "alice");
    let wait = limiter.check_at(start, ip, "alice").unwrap_err();
    assert_eq!(wait, LOGIN_ACCOUNT_LOCKOUT);
    assert!(limiter.check_at(start, ip, "bob").is_ok());

    // Lockout expires cleanly after 5 minutes.
    let after_lockout = start + LOGIN_ACCOUNT_LOCKOUT + Duration::from_secs(1);
    assert!(limiter.check_at(after_lockout, ip, "alice").is_ok());

    // Successful login clears account failures immediately.
    for _ in 0..4 {
        limiter.record_failure_at(after_lockout, ip, "alice");
    }
    limiter.record_success(ip, "alice");
    limiter.record_failure_at(after_lockout, ip, "alice");
    assert!(limiter.check_at(after_lockout, ip, "alice").is_ok());

    // 20 failures across distinct accounts lock out the whole IP for 10 minutes.
    let ip_sweep: std::net::IpAddr = "198.51.100.88".parse().unwrap();
    for idx in 0..LOGIN_IP_MAX_FAILURES {
        assert!(
            limiter
                .check_at(start, ip_sweep, &format!("u{idx}"))
                .is_ok()
        );
        limiter.record_failure_at(start, ip_sweep, &format!("u{idx}"));
    }
    assert_eq!(
        limiter.check_at(start, ip_sweep, "fresh_user").unwrap_err(),
        LOGIN_IP_LOCKOUT
    );

    // True sliding window: 3 failures at t=0 + 2 failures at t=10m lock out at t=10m;
    // whereas 3 failures at t=0 + 2 failures at t=16m do NOT lock out because the
    // earlier 3 aged out of the 15-minute sliding window.
    let sliding_ip: std::net::IpAddr = "203.0.113.99".parse().unwrap();
    let t0 = Instant::now();
    for _ in 0..3 {
        limiter.record_failure_at(t0, sliding_ip, "carol");
    }
    let t10 = t0 + Duration::from_secs(10 * 60);
    limiter.record_failure_at(t10, sliding_ip, "carol");
    assert!(limiter.check_at(t10, sliding_ip, "carol").is_ok());
    limiter.record_failure_at(t10, sliding_ip, "carol");
    assert_eq!(
        limiter.check_at(t10, sliding_ip, "carol").unwrap_err(),
        LOGIN_ACCOUNT_LOCKOUT
    );

    let sliding_ip2: std::net::IpAddr = "203.0.113.100".parse().unwrap();
    for _ in 0..3 {
        limiter.record_failure_at(t0, sliding_ip2, "dave");
    }
    let t16 = t0 + Duration::from_secs(16 * 60);
    for _ in 0..2 {
        limiter.record_failure_at(t16, sliding_ip2, "dave");
    }
    assert!(
        limiter.check_at(t16, sliding_ip2, "dave").is_ok(),
        "failures older than the 15-minute sliding window must age out"
    );
}

#[tokio::test]
async fn has_active_playback_expires_stale_uncaught_disconnects() {
    use super::{ApiState, PLAYBACK_ACTIVE_RUNTIME_TTL, PlaybackRuntimeSnapshot};
    use emby_core::{config::AppConfig, state::AppState};
    use emby_media::transcode::TranscodeManager;
    use std::sync::Arc;

    let config = AppConfig {
        database_url: "postgres://localhost/unused".into(),
        database_max_connections: 1,
        redis_url: None,
        redis_key_prefix: "test".into(),
        server_host: "127.0.0.1".into(),
        server_port: 0,
        ffmpeg_path: "ffmpeg".into(),
        ffprobe_path: "ffprobe".into(),
        transcode_dir: std::env::temp_dir(),
        cache_dir: std::env::temp_dir(),
        config_dir: std::env::temp_dir(),
        data_dir: std::env::temp_dir(),
        server_id: "active-playback-ttl-test".into(),
        web_dir: None,
    };
    let pool = emby_db::PgPool::connect_lazy(&config.database_url).unwrap();
    let transcode = TranscodeManager::new(config.ffmpeg_path.clone(), config.transcode_dir.clone());
    let (tx, _rx) = tokio::sync::mpsc::channel(1);
    let (app, _, _) = AppState::new(pool, config, tx, None);
    let state = ApiState::new(app, Arc::new(transcode));

    let now = std::time::Instant::now();
    assert!(!state.has_active_playback_at(now));

    state.cache_playback_runtime(
        "sess-1",
        PlaybackRuntimeSnapshot {
            item_id: 42,
            resolved_item_id: 42,
            user_id: Uuid::new_v4(),
            play_session_id: Some("ps-1".into()),
            run_time_ticks: Some(60_000_000),
            ..Default::default()
        },
    );
    assert!(state.has_active_playback_at(now));
    assert!(
        !state.has_active_playback_at(
            now + PLAYBACK_ACTIVE_RUNTIME_TTL + std::time::Duration::from_secs(1)
        ),
        "uncleanly disconnected playback must expire so background DB polling can go idle"
    );
}

#[test]
fn image_target_cache_enforces_epoch_ttl_capacity_and_eviction() {
    use super::ImageTargetCache;
    use emby_db::repo::images::MediaVersionImageTarget;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    let make_target = |entity_id: i64, library_id: i64| {
        Arc::new(MediaVersionImageTarget {
            entity_id,
            library_id,
            item_type: "Movie".into(),
            official_rating: None,
            tags: serde_json::json!([]),
            image: None,
        })
    };

    let cache = ImageTargetCache::new(2, Duration::from_secs(60));
    let t0 = Instant::now();
    cache.insert_at(10, "Primary", 0, make_target(100, 1), 1, t0);
    cache.insert_at(20, "Backdrop", 1, make_target(200, 2), 1, t0);
    assert_eq!(cache.len(), 2);
    assert_eq!(
        cache.get_at(10, "Primary", 0, 1, t0).unwrap().entity_id,
        100
    );

    // Capacity bound evicts the oldest entry (10).
    cache.insert_at(30, "Primary", 0, make_target(300, 3), 1, t0);
    assert_eq!(cache.len(), 2);
    assert!(cache.get_at(10, "Primary", 0, 1, t0).is_none());
    assert_eq!(
        cache.get_at(20, "Backdrop", 1, 1, t0).unwrap().entity_id,
        200
    );
    assert_eq!(
        cache.get_at(30, "Primary", 0, 1, t0).unwrap().entity_id,
        300
    );

    // TTL expiry hides entries without mutating epoch.
    let after_ttl = t0 + Duration::from_secs(61);
    assert!(cache.get_at(20, "Backdrop", 1, 1, after_ttl).is_none());

    // Single-entry eviction removes only the targeted slot.
    cache.evict(20, "Backdrop", 1);
    assert!(cache.get_at(20, "Backdrop", 1, 1, t0).is_none());
    assert!(cache.get_at(30, "Primary", 0, 1, t0).is_some());

    // Advancing catalog epoch immediately invalidates all prior entries and
    // clears stale slots on the next fill.
    assert!(cache.get_at(30, "Primary", 0, 2, t0).is_none());
    cache.insert_at(40, "Primary", 0, make_target(400, 4), 2, t0);
    assert_eq!(cache.len(), 1);
    assert_eq!(
        cache.get_at(40, "Primary", 0, 2, t0).unwrap().entity_id,
        400
    );

    // Stale inserts from an older epoch (< cache.epoch) must be ignored
    // without wiping entries already populated at the newer epoch.
    cache.insert_at(99, "Primary", 0, make_target(999, 9), 1, t0);
    assert_eq!(cache.len(), 1);
    assert!(cache.get_at(99, "Primary", 0, 1, t0).is_none());
    assert!(cache.get_at(99, "Primary", 0, 2, t0).is_none());
    assert_eq!(
        cache.get_at(40, "Primary", 0, 2, t0).unwrap().entity_id,
        400,
        "stale epoch < cache.epoch insert must not wipe newer cache.epoch entries"
    );

    // Evicting and re-inserting a hot key must NOT let its stale FIFO queue
    // entry delete the newly re-inserted entry, and queue compaction must
    // preserve all live entries without a full-cache wipe.
    cache.insert_at(50, "Primary", 0, make_target(500, 5), 2, t0);
    for round in 0..10 {
        cache.evict(40, "Primary", 0);
        cache.insert_at(40, "Primary", 0, make_target(400 + round, 4), 2, t0);
    }
    assert_eq!(cache.len(), 2);
    assert!(cache.get_at(40, "Primary", 0, 2, t0).is_some());
    assert!(cache.get_at(50, "Primary", 0, 2, t0).is_some());

    // Next insert must evict 50 (the true oldest live entry), NOT 40!
    cache.insert_at(60, "Primary", 0, make_target(600, 6), 2, t0);
    assert_eq!(cache.len(), 2);
    assert!(
        cache.get_at(40, "Primary", 0, 2, t0).is_some(),
        "stale queue entries from prior evictions must not evict newly re-inserted hot entry"
    );
    assert!(cache.get_at(50, "Primary", 0, 2, t0).is_none());
    assert!(cache.get_at(60, "Primary", 0, 2, t0).is_some());
}

#[tokio::test]
async fn user_media_read_cache_locks_do_not_serialize_distinct_users() {
    use super::ApiState;
    use emby_core::{config::AppConfig, state::AppState};
    use emby_media::transcode::TranscodeManager;

    let config = AppConfig {
        database_url: "postgres://localhost/unused".into(),
        database_max_connections: 1,
        redis_url: None,
        redis_key_prefix: "test".into(),
        server_host: "127.0.0.1".into(),
        server_port: 0,
        ffmpeg_path: "ffmpeg".into(),
        ffprobe_path: "ffprobe".into(),
        transcode_dir: std::env::temp_dir(),
        cache_dir: std::env::temp_dir(),
        config_dir: std::env::temp_dir(),
        data_dir: std::env::temp_dir(),
        server_id: "user-lock-isolation-test".into(),
        web_dir: None,
    };
    let pool = emby_db::PgPool::connect_lazy(&config.database_url).unwrap();
    let transcode = TranscodeManager::new(config.ffmpeg_path.clone(), config.transcode_dir.clone());
    let (tx, _rx) = tokio::sync::mpsc::channel(1);
    let (app, _, _) = AppState::new(pool, config, tx, None);
    let state = ApiState::new(app, Arc::new(transcode));

    let uncached = state
        .get_or_compute_media_read_json(
            || panic!("a standalone read must skip key construction"),
            Duration::from_secs(60),
            || async { Ok(serde_json::json!(42)) },
        )
        .await
        .unwrap();
    assert_eq!(uncached, serde_json::json!(42));

    let user_a = Uuid::new_v4();
    let user_b = Uuid::new_v4();
    let (a_entered_tx, a_entered_rx) = oneshot::channel();
    let (release_a_tx, release_a_rx) = oneshot::channel();

    let state_a = state.clone();
    let handle_a = tokio::spawn(async move {
        state_a
            .get_or_compute_user_media_read_json(
                user_a,
                "user-views:false",
                Duration::from_secs(60),
                || async move {
                    let _ = a_entered_tx.send(());
                    let _ = release_a_rx.await;
                    Ok(serde_json::json!({"user": "a"}))
                },
            )
            .await
            .unwrap()
    });

    a_entered_rx.await.unwrap();
    // No Redis means even the same key must not wait on a non-reusable result.
    timeout(
        Duration::from_millis(200),
        state.get_or_compute_user_media_read_json(
            user_a,
            "user-views:false",
            Duration::from_secs(60),
            || async { Ok(serde_json::Value::Null) },
        ),
    )
    .await
    .expect("standalone reads must not serialize")
    .unwrap();
    let b_val = timeout(
        Duration::from_millis(200),
        state.get_or_compute_user_media_read_json(
            user_b,
            "user-views:false",
            Duration::from_secs(60),
            || async { Ok(serde_json::json!({"user": "b"})) },
        ),
    )
    .await
    .expect("distinct users must not serialize on the same cache key lock")
    .unwrap();
    assert_eq!(b_val, serde_json::json!({"user": "b"}));

    let _ = release_a_tx.send(());
    let a_val = handle_a.await.unwrap();
    assert_eq!(a_val, serde_json::json!({"user": "a"}));
}
