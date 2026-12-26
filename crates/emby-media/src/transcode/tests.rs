use super::*;
use std::time::Duration;
use tokio::process::Command;

fn test_task(session_id: &str) -> TranscodeTaskInfo {
    TranscodeTaskInfo {
        session_id: session_id.to_string(),
        user_id: None,
        device_id: "test-device".to_string(),
        item_id: "test-item".to_string(),
        generation: Uuid::new_v4(),
        is_remux_only: false,
    }
}

#[test]
fn active_play_method_prefers_tasks_and_respects_explicit_sessions() {
    let manager = TranscodeManager::new("/unused/ffmpeg", PathBuf::new());
    let task = test_task("session");
    let output = HlsOutputInfo {
        session_id: task.session_id.clone(),
        generation: Uuid::new_v4(),
        access: HlsAccessContext::new(
            task.device_id.clone(),
            task.item_id.clone(),
            "user".into(),
            HlsRequestMetadata::default(),
        ),
        is_remux_only: true,
        output_dir: PathBuf::new(),
        last_access_unix: Arc::new(AtomicI64::new(0)),
        completed_at_unix: Arc::new(AtomicI64::new(0)),
        completed_successfully: Arc::new(AtomicBool::new(false)),
    };
    manager.hls_outputs.insert("output".into(), output.clone());
    manager.active_tasks.insert("session".into(), task);
    let lookup = |session, device, item| manager.active_play_method(session, device, item);
    assert_eq!(lookup(None, "test-device", None), Some("Transcode"));
    assert_eq!(lookup(Some("session"), "", None), Some("Transcode"));
    assert_eq!(lookup(Some("missing"), "test-device", None), None);
    assert_eq!(lookup(None, " ", Some("test-item")), None);
    assert_eq!(lookup(Some("session"), "other", None), None);
    assert_eq!(lookup(None, "test-device", Some("other")), None);

    manager.active_tasks.remove("session");
    assert_eq!(lookup(Some(" session "), "", None), Some("DirectStream"));
    output.completed_at_unix.store(1, Ordering::Relaxed);
    assert_eq!(lookup(None, "test-device", None), None);
    output.completed_successfully.store(true, Ordering::Relaxed);
    assert_eq!(
        lookup(Some(" "), " test-device ", None),
        Some("DirectStream")
    );
}

async fn wait_until_inactive(manager: &TranscodeManager, session_id: &str) {
    tokio::time::timeout(Duration::from_secs(3), async {
        while manager.active_tasks.contains_key(session_id) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("child process did not become inactive");
}

#[tokio::test]
async fn direct_stream_start_waits_for_the_same_session_lock_as_hls() {
    let manager = TranscodeManager::new("/unused/ffmpeg", std::env::temp_dir());
    let lock = manager.session_locks.lock_for("shared".into());
    let guard = lock.lock().await;
    let start = manager.start_stream(
        TranscodeParams::default(),
        "shared".into(),
        "device".into(),
        "item".into(),
        None,
    );
    tokio::pin!(start);
    tokio::select! {
        biased;
        _ = &mut start => panic!("started while the same session was locked"),
        _ = std::future::ready(()) => {}
    }
    drop(guard);
    // The deliberately missing executable is reached only after unlock.
    assert!(matches!(start.await, Err(AppError::TranscodeError(_))));
}

#[tokio::test]
async fn cancel_terminates_the_tracked_child() {
    let manager = TranscodeManager::new("/unused/ffmpeg", std::env::temp_dir());
    let mut command = Command::new("/bin/sh");
    command
        .args(["-c", "sleep 30"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    let child = command.spawn().unwrap();

    manager.track_child(
        child,
        test_task("cancel-test"),
        None,
        None,
        None,
        manager.acquire_transcode_slot().unwrap(),
    );
    assert!(manager.cancel("cancel-test"));
    wait_until_inactive(&manager, "cancel-test").await;
    assert!(!manager.cancel("cancel-test"));
}

#[tokio::test]
async fn immediately_exiting_child_does_not_leave_a_stale_task() {
    let manager = TranscodeManager::new("/unused/ffmpeg", std::env::temp_dir());
    let mut command = Command::new("/bin/sh");
    command
        .args(["-c", "exit 0"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    let child = command.spawn().unwrap();
    let (exit_tx, mut exit_rx) = watch::channel(false);

    manager.track_child(
        child,
        test_task("short-test"),
        None,
        Some(exit_tx),
        None,
        manager.acquire_transcode_slot().unwrap(),
    );
    assert!(exit_rx.wait_for(|exited| *exited).await.is_ok());
    wait_until_inactive(&manager, "short-test").await;
}

#[tokio::test]
async fn hls_segments_are_scoped_to_their_item_and_output_directory() {
    let root = std::env::temp_dir().join(format!("linlang-hls-test-{}", Uuid::new_v4()));
    let storage_id = Uuid::new_v4().simple().to_string();
    let output_dir = root.join(&storage_id);
    tokio::fs::create_dir_all(&output_dir).await.unwrap();
    let segment_name = format!("{storage_id}_00000.ts");
    let segment_path = output_dir.join(&segment_name);
    tokio::fs::write(&segment_path, b"segment").await.unwrap();

    let manager = TranscodeManager::new("/unused/ffmpeg", &root);
    manager.hls_outputs.insert(
        storage_id.clone(),
        HlsOutputInfo {
            session_id: "session-a".into(),
            generation: Uuid::new_v4(),
            access: HlsAccessContext::new(
                "device-a".into(),
                "item-a".into(),
                "user-a".into(),
                HlsRequestMetadata {
                    requested_item_id: "parent-a".into(),
                    media_source_id: Some("mediasource_item-a".into()),
                    access_epoch: 7,
                    catalog_epoch: 3,
                },
            ),
            output_dir: output_dir.clone(),
            last_access_unix: Arc::new(AtomicI64::new(0)),
            completed_at_unix: Arc::new(AtomicI64::new(0)),
            completed_successfully: Arc::new(AtomicBool::new(false)),
            is_remux_only: false,
        },
    );

    assert_eq!(
        manager
            .resolve_hls_segment("item-a", "user-a", &segment_name)
            .await
            .unwrap(),
        Some(segment_path.clone())
    );
    assert_eq!(
        manager
            .resolve_hls_segment_for_request(
                "parent-a",
                Some("mediasource_item-a"),
                "user-a",
                7,
                &segment_name,
            )
            .await
            .unwrap(),
        Some(segment_path)
    );
    let owner = manager
        .hls_segment_owner_meta("user-a", &segment_name)
        .unwrap();
    assert!(!owner.matches_request(None, None));
    assert!(owner.matches_request(None, Some("mediasource_item-a")));
    assert!(!owner.matches_request(None, Some("mediasource_item-b")));
    for (id, source, allowed) in [
        ("parent-a", Some("mediasource_item-a"), true),
        ("item-a", None, true),
        ("item-b", None, false),
        ("invalid", None, false),
        ("item-a", Some("mediasource_item-b"), false),
    ] {
        assert_eq!(owner.matches_request(Some(id), source), allowed);
        assert_eq!(
            manager
                .resolve_hls_segment_for_request(id, source, "user-a", 7, &segment_name)
                .await
                .unwrap()
                .is_some(),
            allowed
        );
    }
    // Mismatched media source or advanced access epoch must miss the memory fast path.
    assert!(
        manager
            .resolve_hls_segment_for_request(
                "parent-a",
                Some("mediasource_other"),
                "user-a",
                7,
                &segment_name,
            )
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        manager
            .resolve_hls_segment_for_request(
                "parent-a",
                Some("mediasource_item-a"),
                "user-a",
                8,
                &segment_name,
            )
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        manager
            .resolve_hls_segment("item-b", "user-a", &segment_name)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        manager
            .resolve_hls_segment("item-a", "user-b", &segment_name)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        manager
            .resolve_hls_segment("item-a", "user-a", &format!("{storage_id}_../secret.ts"),)
            .await
            .unwrap()
            .is_none()
    );

    manager.cleanup_hls("session-a").await;
    assert!(!output_dir.exists());
    let _ = tokio::fs::remove_dir_all(root).await;
}

#[tokio::test]
async fn matching_hls_playlist_reuses_the_existing_process_output() {
    let root = std::env::temp_dir().join(format!("linlang-hls-reuse-{}", Uuid::new_v4()));
    let storage_id = Uuid::new_v4().simple().to_string();
    let output_dir = root.join(&storage_id);
    let playlist_path = output_dir.join(format!("{storage_id}.m3u8"));
    let params = TranscodeParams {
        input: "/media/movie.mkv".into(),
        video_codec: Some("h264".into()),
        container: "hls".into(),
        hls_segment_duration: Some(3),
        ..Default::default()
    };
    let manager = TranscodeManager::new("/definitely-not-started", &root);
    let request_meta = HlsRequestMetadata {
        requested_item_id: "item-a".into(),
        media_source_id: Some("mediasource_item-a".into()),
        access_epoch: 2,
        catalog_epoch: 5,
    };
    let access = HlsAccessContext::new(
        "device-a".into(),
        "item-a".into(),
        "user-a".into(),
        request_meta.clone(),
    );
    manager.hls_outputs.insert(
        storage_id.clone(),
        HlsOutputInfo {
            session_id: "session-a".into(),
            generation: Uuid::new_v4(),
            access: Arc::clone(&access),
            output_dir,
            last_access_unix: Arc::new(AtomicI64::new(0)),
            completed_at_unix: Arc::new(AtomicI64::new(0)),
            completed_successfully: Arc::new(AtomicBool::new(false)),
            is_remux_only: false,
        },
    );
    let (exit_tx, _) = watch::channel(false);
    manager.hls_sessions.insert(
        "session-a".into(),
        HlsSessionInfo {
            storage_id,
            access,
            params: params.clone(),
            fell_back_to_software: false,
            playlist_path: playlist_path.clone(),
            exit_tx,
            exit_failed: Arc::new(AtomicBool::new(false)),
        },
    );

    // Memory-only reuse matches even without DB-derived input/source_video_codec.
    let candidate = TranscodeParams {
        input: String::new(),
        video_codec: Some("h264".into()),
        container: "hls".into(),
        hls_segment_duration: Some(3),
        ..Default::default()
    };
    assert_eq!(
        manager
            .try_reuse_hls_session("session-a", "device-a", "user-a", &request_meta, &candidate)
            .unwrap()
            .playlist_path,
        playlist_path
    );
    // Any epoch change or bitrate change must miss memory reuse.
    let mut stale_meta = request_meta.clone();
    stale_meta.access_epoch += 1;
    assert!(
        manager
            .try_reuse_hls_session("session-a", "device-a", "user-a", &stale_meta, &candidate)
            .is_none()
    );
    let storage_id = manager
        .hls_sessions
        .get("session-a")
        .unwrap()
        .storage_id
        .clone();
    manager.refresh_hls_output_access_epoch(&storage_id, "user-b", stale_meta.access_epoch);
    assert!(
        manager
            .try_reuse_hls_session("session-a", "device-a", "user-a", &stale_meta, &candidate,)
            .is_none()
    );
    manager.refresh_hls_output_access_epoch(&storage_id, "user-a", stale_meta.access_epoch);
    assert!(
        manager
            .try_reuse_hls_session("session-a", "device-a", "user-a", &stale_meta, &candidate,)
            .is_some()
    );

    let mut changed_params = candidate.clone();
    changed_params.video_bitrate = Some(2000);
    assert!(
        manager
            .try_reuse_hls_session(
                "session-a",
                "device-a",
                "user-a",
                &stale_meta,
                &changed_params,
            )
            .is_none()
    );

    assert_eq!(
        manager
            .start_hls(
                params,
                "session-a".into(),
                "device-a".into(),
                "item-a".into(),
                "user-a".into(),
                stale_meta,
            )
            .await
            .unwrap()
            .playlist_path,
        playlist_path
    );
    assert_eq!(manager.session_locks.active_count(), 0);
    let _ = tokio::fs::remove_dir_all(root).await;
}

#[test]
fn ffmpeg_diagnostics_are_bounded_and_input_queries_are_redacted() {
    let mut tail = vec![b'a'; FFMPEG_STDERR_TAIL_LIMIT - 2];
    append_bounded_tail(&mut tail, b"bcdef");
    assert_eq!(tail.len(), FFMPEG_STDERR_TAIL_LIMIT);
    assert!(tail.ends_with(b"bcdef"));

    let args = vec![
        "-i".into(),
        "https://cdn.example.com/movie.mkv?token=secret".into(),
        "-f".into(),
        "hls".into(),
    ];
    let redacted = redacted_ffmpeg_args(&args);
    assert_eq!(redacted[1], "https://cdn.example.com/movie.mkv?***");
    assert!(!redacted.join(" ").contains("secret"));
}

#[tokio::test]
async fn one_reaper_removes_completed_failed_outputs() {
    let root = std::env::temp_dir().join(format!("linlang-hls-reaper-{}", Uuid::new_v4()));
    let output_dir = root.join("output");
    tokio::fs::create_dir_all(&output_dir).await.unwrap();
    let outputs = DashMap::new();
    outputs.insert(
        "failed".into(),
        HlsOutputInfo {
            session_id: "session-a".into(),
            generation: Uuid::new_v4(),
            access: HlsAccessContext::new(
                "device-a".into(),
                "item-a".into(),
                "user-a".into(),
                HlsRequestMetadata::default(),
            ),
            output_dir: output_dir.clone(),
            last_access_unix: Arc::new(AtomicI64::new(1)),
            completed_at_unix: Arc::new(AtomicI64::new(1)),
            completed_successfully: Arc::new(AtomicBool::new(false)),
            is_remux_only: false,
        },
    );

    reap_hls_outputs(
        &outputs,
        &DashMap::new(),
        &DashMap::new(),
        FAILED_HLS_IDLE_RETENTION.as_secs() as i64 + 1,
    )
    .await;

    assert!(outputs.is_empty());
    assert!(!output_dir.exists());
    let _ = tokio::fs::remove_dir_all(root).await;
}

#[tokio::test]
async fn reaper_cancels_active_hls_after_segment_inactivity() {
    let root = std::env::temp_dir().join(format!("linlang-hls-idle-{}", Uuid::new_v4()));
    let storage_id = Uuid::new_v4().simple().to_string();
    let output_dir = root.join(&storage_id);
    tokio::fs::create_dir_all(&output_dir).await.unwrap();
    let outputs = DashMap::new();
    let generation = Uuid::new_v4();
    outputs.insert(
        storage_id.clone(),
        HlsOutputInfo {
            session_id: "idle-session".into(),
            generation,
            access: HlsAccessContext::new(
                "device-a".into(),
                "item-a".into(),
                "user-a".into(),
                HlsRequestMetadata::default(),
            ),
            output_dir,
            last_access_unix: Arc::new(AtomicI64::new(1)),
            completed_at_unix: Arc::new(AtomicI64::new(0)),
            completed_successfully: Arc::new(AtomicBool::new(false)),
            is_remux_only: false,
        },
    );
    let sessions = DashMap::new();
    let (exit_tx, _) = watch::channel(false);
    sessions.insert(
        "idle-session".into(),
        HlsSessionInfo {
            storage_id: storage_id.clone(),
            access: HlsAccessContext::new(
                "device-a".into(),
                "item-a".into(),
                "user-a".into(),
                HlsRequestMetadata::default(),
            ),
            params: TranscodeParams::default(),
            fell_back_to_software: false,
            playlist_path: root.join("playlist.m3u8"),
            exit_tx,
            exit_failed: Arc::new(AtomicBool::new(false)),
        },
    );
    let controls = DashMap::new();
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let (_exit_tx, exit_rx) = watch::channel(true);
    controls.insert(
        "idle-session".into(),
        ProcessControl {
            generation,
            cancel_tx,
            exit_rx,
        },
    );

    reap_hls_outputs(
        &outputs,
        &sessions,
        &controls,
        ACTIVE_HLS_IDLE_TIMEOUT.as_secs() as i64 + 1,
    )
    .await;

    assert!(*cancel_rx.borrow());
    assert!(!sessions.contains_key("idle-session"));
    assert!(
        outputs
            .get(&storage_id)
            .unwrap()
            .completed_at_unix
            .load(Ordering::Acquire)
            > 0
    );
    let _ = tokio::fs::remove_dir_all(root).await;
}

async fn completed_hls_output(
    manager: &TranscodeManager,
    session: &str,
    device: &str,
) -> (String, HlsOutputInfo) {
    // A successful short-lived child leaves the VOD registration available
    // for reuse. The manager creates the output directory itself.
    let mut hls = manager
        .start_hls(
            TranscodeParams::default(),
            session.into(),
            device.into(),
            "item".into(),
            "user".into(),
            HlsRequestMetadata::default(),
        )
        .await
        .unwrap();
    assert!(hls.exit_rx.wait_for(|exited| *exited).await.is_ok());
    let dir = hls.playlist_path.parent().unwrap();
    assert!(tokio::fs::try_exists(dir).await.unwrap());
    let storage_id = manager
        .hls_sessions
        .get(session)
        .unwrap()
        .storage_id
        .clone();
    let completed = manager
        .hls_outputs
        .get(&storage_id)
        .unwrap()
        .value()
        .clone();
    assert!(completed.completed_successfully.load(Ordering::Acquire));
    (storage_id, completed)
}

mod lifecycle;
