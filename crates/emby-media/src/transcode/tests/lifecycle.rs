use super::*;

#[tokio::test]
async fn direct_stream_retires_completed_hls_before_device_stop() {
    let root = std::env::temp_dir().join(format!("linlang-hls-direct-{}", Uuid::new_v4()));
    let manager = TranscodeManager::with_max_concurrent("/bin/true", &root, 1);
    let session = "shared-session";
    let device = "test-device";
    let (storage_id, completed) = completed_hls_output(&manager, session, device).await;
    let _body = manager
        .start_stream(
            TranscodeParams::default(),
            session.into(),
            device.into(),
            "item".into(),
            None,
        )
        .await
        .unwrap();
    let direct = manager.active_tasks.get(session).unwrap().generation;
    assert_ne!(direct, completed.generation);
    assert!(!manager.hls_sessions.contains_key(session));
    assert!(!manager.hls_outputs.contains_key(&storage_id));
    assert!(manager.stop_for_device(session, device).await);
    assert!(!tokio::fs::try_exists(&completed.output_dir).await.unwrap());
    assert_eq!(
        manager.active_play_method(Some(session), device, None),
        None
    );
    tokio::fs::remove_dir_all(root).await.unwrap();
}

#[tokio::test]
async fn stopping_one_generation_preserves_replacement_output_and_playlist() {
    let task = test_task("shared-session");
    let generation = task.generation;
    assert_stop_preserves_replacement(task, generation).await;
}

#[tokio::test]
async fn stopping_direct_stream_retires_older_hls_and_preserves_newer_generation() {
    let direct = test_task("shared-session");
    assert_stop_preserves_replacement(direct, Uuid::new_v4()).await;
}

async fn assert_stop_preserves_replacement(task: TranscodeTaskInfo, hls_generation: Uuid) {
    let root = std::env::temp_dir().join(format!("linlang-hls-stop-{}", Uuid::new_v4()));
    let manager = TranscodeManager::new("/unused/ffmpeg", &root);
    let session_id = task.session_id.clone();
    let session = session_id.as_str();
    let generation = task.generation;
    let (cancel_tx, mut cancel_rx) = watch::channel(false);
    let (exit_tx, exit_rx) = watch::channel(false);
    manager.process_controls.insert(
        session.into(),
        ProcessControl {
            generation,
            cancel_tx,
            exit_rx,
        },
    );
    manager.active_tasks.insert(session.into(), task);
    let output = |id: &str, generation| HlsOutputInfo {
        session_id: session.into(),
        generation,
        access: HlsAccessContext::new(
            "test-device".into(),
            "test-item".into(),
            "test-user".into(),
            HlsRequestMetadata::default(),
        ),
        is_remux_only: false,
        output_dir: root.join(id),
        last_access_unix: Arc::new(AtomicI64::new(1)),
        completed_at_unix: Arc::new(AtomicI64::new(0)),
        completed_successfully: Arc::new(AtomicBool::new(false)),
    };
    tokio::fs::create_dir_all(root.join("old")).await.unwrap();
    tokio::fs::create_dir_all(root.join("new")).await.unwrap();
    let old = output("old", hls_generation);
    if hls_generation != generation {
        // Completed HLS gen 1 retained alongside direct stream gen 2.
        old.completed_successfully.store(true, Ordering::Release);
        old.completed_at_unix.store(1, Ordering::Release);
    }
    manager.hls_outputs.insert("old".into(), old);

    // Publish gen 3 after the snapshot, while Stop waits for gen 2.
    let replace = async {
        cancel_rx.changed().await.unwrap();
        manager
            .hls_outputs
            .insert("new".into(), output("new", Uuid::new_v4()));
        manager.hls_sessions.insert(
            session.into(),
            HlsSessionInfo {
                storage_id: "new".into(),
                access: HlsAccessContext::new(
                    "test-device".into(),
                    "test-item".into(),
                    "test-user".into(),
                    HlsRequestMetadata::default(),
                ),
                params: TranscodeParams::default(),
                fell_back_to_software: false,
                playlist_path: root.join("new/playlist.m3u8"),
                exit_tx: watch::channel(false).0,
                exit_failed: Arc::new(AtomicBool::new(false)),
            },
        );
        exit_tx.send(true).unwrap();
    };
    let (stopped, ()) = tokio::join!(manager.stop_for_device(session, "test-device"), replace);
    assert!(stopped);
    assert!(!manager.hls_outputs.contains_key("old"));
    assert!(!tokio::fs::try_exists(root.join("old")).await.unwrap());
    assert!(manager.hls_outputs.contains_key("new"));
    assert!(tokio::fs::try_exists(root.join("new")).await.unwrap());
    assert_eq!(manager.hls_sessions.get(session).unwrap().storage_id, "new");
    tokio::fs::remove_dir_all(root).await.unwrap();
}

#[tokio::test]
async fn device_stop_preserves_a_replaced_registration_while_waiting_for_the_lock() {
    let root = std::env::temp_dir().join(format!("linlang-hls-lock-{}", Uuid::new_v4()));
    let manager = TranscodeManager::new("/bin/true", &root);
    let session = "shared-session";
    let (storage_id, completed) = completed_hls_output(&manager, session, "device").await;
    let lock = manager.session_locks.lock_for(session.into());
    let guard = lock.lock().await;
    let stop = manager.stop_all_for_device("device");
    tokio::pin!(stop);
    tokio::select! {
        biased;
        _ = &mut stop => panic!("Stop skipped the locked session"),
        _ = std::future::ready(()) => {}
    }
    // Even if the storage path itself is reused, the captured generation
    // has gone away and its replacement must remain available.
    let replacement = Uuid::new_v4();
    manager.hls_outputs.get_mut(&storage_id).unwrap().generation = replacement;
    drop(guard);
    stop.await;
    assert_eq!(
        manager.hls_outputs.get(&storage_id).unwrap().generation,
        replacement
    );
    assert_eq!(
        manager.hls_sessions.get(session).unwrap().storage_id,
        storage_id
    );
    assert!(tokio::fs::try_exists(&completed.output_dir).await.unwrap());
    manager.stop_all_for_device("device").await;
    assert!(manager.hls_outputs.is_empty());
    tokio::fs::remove_dir_all(root).await.unwrap();
}

#[tokio::test]
async fn stop_for_device_does_not_cancel_another_device() {
    let manager = TranscodeManager::new("/unused/ffmpeg", std::env::temp_dir());
    let mut task = test_task("owned-session");
    task.device_id = "device-a".into();
    let generation = task.generation;
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let (_exit_tx, exit_rx) = watch::channel(true);
    manager.active_tasks.insert("owned-session".into(), task);
    manager.process_controls.insert(
        "owned-session".into(),
        ProcessControl {
            generation,
            cancel_tx,
            exit_rx,
        },
    );

    assert!(!manager.stop_for_device("owned-session", "device-b").await);
    assert!(!*cancel_rx.borrow());
    assert!(manager.stop_for_device("owned-session", "device-a").await);
    assert!(*cancel_rx.borrow());
}

#[test]
fn dropping_direct_stream_signals_process_cancellation() {
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let stream = CancelOnDropStream {
        inner: futures_util::stream::empty::<()>(),
        cancel_tx,
    };

    drop(stream);

    assert!(*cancel_rx.borrow());
}

#[test]
fn transcode_capacity_rejects_excess_work_without_queueing() {
    let manager = TranscodeManager::with_max_concurrent("/unused/ffmpeg", "/tmp", 1);
    let permit = manager.acquire_transcode_slot().unwrap();
    assert!(manager.acquire_transcode_slot().is_err());
    drop(permit);
    assert!(manager.acquire_transcode_slot().is_ok());
}

#[tokio::test]
async fn transcode_capacity_hot_reloads_both_up_and_down() {
    let manager = TranscodeManager::with_max_concurrent("/unused/ffmpeg", "/tmp", 1);
    let p1 = manager.acquire_transcode_slot().unwrap();
    assert!(manager.acquire_transcode_slot().is_err());

    // Raising the limit takes effect immediately.
    manager.set_max_concurrent(3);
    assert_eq!(manager.max_concurrent(), 3);
    let p2 = manager.acquire_transcode_slot().unwrap();
    let p3 = manager.acquire_transcode_slot().unwrap();
    assert!(manager.acquire_transcode_slot().is_err());

    // Lowering below currently active count keeps running slots intact
    // while blocking new work until active drops below the new limit.
    manager.set_max_concurrent(1);
    assert_eq!(manager.max_concurrent(), 1);
    drop(p3);
    assert!(manager.acquire_transcode_slot().is_err());
    drop(p2);
    assert!(manager.acquire_transcode_slot().is_err());
    drop(p1);
    assert!(manager.acquire_transcode_slot().is_ok());
}

#[tokio::test]
async fn stop_all_for_device_and_ownership_checks_cover_completed_hls_outputs() {
    let root = std::env::temp_dir().join(format!("linlang-hls-devstop-{}", Uuid::new_v4()));
    let dir_a = root.join("aaaa");
    let dir_b = root.join("bbbb");
    tokio::fs::create_dir_all(&dir_a).await.unwrap();
    tokio::fs::create_dir_all(&dir_b).await.unwrap();

    let manager = TranscodeManager::new("/unused/ffmpeg", &root);
    manager.hls_outputs.insert(
        "aaaa".into(),
        HlsOutputInfo {
            session_id: "ps-a".into(),
            generation: Uuid::new_v4(),
            access: HlsAccessContext::new(
                "device-a".into(),
                "item-1".into(),
                "user-1".into(),
                HlsRequestMetadata::default(),
            ),
            output_dir: dir_a.clone(),
            last_access_unix: Arc::new(AtomicI64::new(0)),
            completed_at_unix: Arc::new(AtomicI64::new(1)),
            completed_successfully: Arc::new(AtomicBool::new(true)),
            is_remux_only: false,
        },
    );
    manager.hls_outputs.insert(
        "bbbb".into(),
        HlsOutputInfo {
            session_id: "ps-b".into(),
            generation: Uuid::new_v4(),
            access: HlsAccessContext::new(
                "device-b".into(),
                "item-2".into(),
                "user-2".into(),
                HlsRequestMetadata::default(),
            ),
            output_dir: dir_b.clone(),
            last_access_unix: Arc::new(AtomicI64::new(0)),
            completed_at_unix: Arc::new(AtomicI64::new(1)),
            completed_successfully: Arc::new(AtomicBool::new(true)),
            is_remux_only: false,
        },
    );

    assert!(manager.session_owned_by_other_caller("ps-a", Uuid::nil(), "device-b"));
    assert!(!manager.session_owned_by_other_caller("ps-a", Uuid::nil(), "device-a"));

    manager.stop_all_for_device("device-a").await;
    assert!(
        !tokio::fs::try_exists(&dir_a).await.unwrap(),
        "device-a HLS directory must be cleaned up"
    );
    assert!(
        tokio::fs::try_exists(&dir_b).await.unwrap(),
        "device-b HLS directory must stay intact"
    );

    // Also verify synchronous `cancel_by_device` waits for the cancelled
    // process to exit before removing its HLS temp directory.
    let generation_b = manager.hls_outputs.get("bbbb").unwrap().generation;
    let (cancel_tx, mut cancel_rx) = watch::channel(false);
    let (proc_exit_tx, proc_exit_rx) = watch::channel(false);
    manager.active_tasks.insert(
        "ps-b".into(),
        TranscodeTaskInfo {
            session_id: "ps-b".into(),
            user_id: None,
            device_id: "device-b".into(),
            item_id: "item-2".into(),
            is_remux_only: false,
            generation: generation_b,
        },
    );
    manager.process_controls.insert(
        "ps-b".into(),
        ProcessControl {
            generation: generation_b,
            cancel_tx,
            exit_rx: proc_exit_rx,
        },
    );
    let (exit_tx, _) = watch::channel(false);
    manager.hls_sessions.insert(
        "ps-b".into(),
        HlsSessionInfo {
            storage_id: "bbbb".into(),
            access: HlsAccessContext::new(
                "device-b".into(),
                "item-2".into(),
                "user-2".into(),
                HlsRequestMetadata::default(),
            ),
            params: TranscodeParams::default(),
            fell_back_to_software: false,
            playlist_path: dir_b.join("bbbb.m3u8"),
            exit_tx,
            exit_failed: Arc::new(AtomicBool::new(false)),
        },
    );
    manager.cancel_by_device("device-b");
    assert!(*cancel_rx.borrow_and_update());
    assert!(!manager.hls_sessions.contains_key("ps-b"));
    assert!(!manager.hls_outputs.contains_key("bbbb"));
    // Directory remains present until the process signals exit, preventing
    // late segment flushes from recreating files after `remove_dir_all`.
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(tokio::fs::try_exists(&dir_b).await.unwrap());
    tokio::fs::write(dir_b.join("late_flush.ts"), b"tail")
        .await
        .unwrap();
    let _ = proc_exit_tx.send(true);
    tokio::time::timeout(Duration::from_secs(2), async {
        while tokio::fs::try_exists(&dir_b).await.unwrap() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("cancel_by_device should remove device-b HLS directory after exit");

    let _ = tokio::fs::remove_dir_all(root).await;
}

#[tokio::test]
async fn software_fallback_hls_session_reuses_under_global_hw_accel_and_distinguishes_cancel() {
    let root = std::env::temp_dir().join(format!("linlang-hw-fb-{}", Uuid::new_v4()));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let manager = TranscodeManager::new("/bin/true", &root);
    let request_meta = HlsRequestMetadata {
        requested_item_id: "10".into(),
        media_source_id: None,
        access_epoch: 1,
        catalog_epoch: 1,
    };
    let hw_params = TranscodeParams {
        input: "/media/movie.mkv".into(),
        video_codec: Some("h264".into()),
        audio_codec: Some("aac".into()),
        container: "hls".into(),
        hls_segment_duration: Some(3),
        hw_accel: Some(crate::hardware::HardwareAcceleration::Vaapi),
        ..Default::default()
    };
    let mut handle = manager
        .start_hls_software_fallback(
            hw_params.clone(),
            "ps-fb".into(),
            "dev-1".into(),
            "10".into(),
            "user-1".into(),
            request_meta.clone(),
        )
        .await
        .unwrap();
    assert!(handle.exit_rx.wait_for(|done| *done).await.is_ok());
    assert!(!handle.exit_failed.load(Ordering::Acquire));

    // Subsequent playlist refresh still requests global HW accel, yet reuses
    // the active software fallback session instead of restarting failing HW.
    let reused = manager
        .try_reuse_hls_session("ps-fb", "dev-1", "user-1", &request_meta, &hw_params)
        .expect("software fallback session must reuse when global HW accel stays enabled");
    assert_eq!(reused.playlist_path, handle.playlist_path);

    // A cancelled child must NOT set `exit_failed` (only unexpected non-zero exits do).
    let cancel_manager = TranscodeManager::new("/bin/sleep", &root);
    let mut stream = cancel_manager
        .start_stream(
            TranscodeParams::default(),
            "ps-cancel".into(),
            "dev-1".into(),
            "10".into(),
            None,
        )
        .await
        .unwrap();
    assert!(cancel_manager.cancel("ps-cancel"));
    assert!(
        !stream
            .wait_for_unexpected_failure(Duration::from_secs(2))
            .await,
        "explicitly cancelled FFmpeg process must not trigger software fallback"
    );

    let _ = tokio::fs::remove_dir_all(root).await;
}

#[tokio::test]
async fn play_session_id_is_bound_to_user_and_device_across_start_and_cancel() {
    let root = std::env::temp_dir().join(format!("linlang-ps-owner-{}", Uuid::new_v4()));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let fake_ffmpeg = root.join("sleep-ffmpeg.sh");
    tokio::fs::write(&fake_ffmpeg, "#!/bin/sh\nsleep 30\n")
        .await
        .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = tokio::fs::metadata(&fake_ffmpeg)
            .await
            .unwrap()
            .permissions();
        perms.set_mode(0o755);
        tokio::fs::set_permissions(&fake_ffmpeg, perms)
            .await
            .unwrap();
    }

    let manager = TranscodeManager::new(&fake_ffmpeg, &root);
    let user_a = Uuid::new_v4();
    let user_b = Uuid::new_v4();

    // 1. User A starts a direct stream on `shared-device` with `ps-direct`.
    let _stream_a = manager
        .start_stream(
            TranscodeParams::default(),
            "ps-direct".into(),
            "shared-device".into(),
            "100".into(),
            Some(user_a),
        )
        .await
        .unwrap();
    let gen_a = manager.active_tasks.get("ps-direct").unwrap().generation;

    // User B sharing the exact same `DeviceId` cannot hijack `ps-direct` via direct stream or HLS.
    assert!(matches!(
        manager
            .start_stream(
                TranscodeParams::default(),
                "ps-direct".into(),
                "shared-device".into(),
                "100".into(),
                Some(user_b),
            )
            .await,
        Err(AppError::Forbidden(_))
    ));
    assert!(matches!(
        manager
            .start_hls(
                TranscodeParams::default(),
                "ps-direct".into(),
                "shared-device".into(),
                "100".into(),
                user_b.to_string(),
                HlsRequestMetadata::default(),
            )
            .await,
        Err(AppError::Forbidden(_))
    ));
    // User A from a DIFFERENT device also cannot hijack `ps-direct`.
    assert!(matches!(
        manager
            .start_stream(
                TranscodeParams::default(),
                "ps-direct".into(),
                "other-device".into(),
                "100".into(),
                Some(user_a),
            )
            .await,
        Err(AppError::Forbidden(_))
    ));
    // User A's original FFmpeg process is still alive and untouched!
    assert_eq!(
        manager.active_tasks.get("ps-direct").unwrap().generation,
        gen_a
    );

    // 2. Non-admin cancellation scoped to `(user_id, device_id)` must not kill User A's task
    //    when User B shares `shared-device`.
    assert!(manager.session_owned_by_other_caller("ps-direct", user_b, "shared-device"));
    assert!(manager.session_owned_by_other_caller("ps-direct", user_a, "other-device"));
    assert!(!manager.session_owned_by_other_caller("ps-direct", user_a, "shared-device"));
    assert!(
        !manager
            .stop_for_caller("ps-direct", user_b, "shared-device")
            .await
    );
    manager
        .stop_all_for_caller_device(user_b, "shared-device")
        .await;
    assert!(
        manager.active_tasks.contains_key("ps-direct"),
        "User B device-wide cancel must not kill User A's transcode on a shared DeviceId"
    );

    // 3. HLS session ownership is likewise protected against cross-user/cross-device hijack.
    let _hls_a = manager
        .start_hls(
            TranscodeParams::default(),
            "ps-hls".into(),
            "shared-device".into(),
            "101".into(),
            user_a.to_string(),
            HlsRequestMetadata::default(),
        )
        .await
        .unwrap();
    assert!(matches!(
        manager
            .start_hls(
                TranscodeParams::default(),
                "ps-hls".into(),
                "shared-device".into(),
                "101".into(),
                user_b.to_string(),
                HlsRequestMetadata::default(),
            )
            .await,
        Err(AppError::Forbidden(_))
    ));
    manager
        .stop_all_for_caller_device(user_b, "shared-device")
        .await;
    assert!(manager.hls_sessions.contains_key("ps-hls"));

    // User A's own device-wide cancel stops both of User A's sessions cleanly.
    manager
        .stop_all_for_caller_device(user_a, "shared-device")
        .await;
    assert!(!manager.active_tasks.contains_key("ps-direct"));
    assert!(!manager.hls_sessions.contains_key("ps-hls"));

    manager.shutdown_all().await;
    let _ = tokio::fs::remove_dir_all(root).await;
}
