use super::*;

// Set up and inspect fixtures synchronously outside the async runtime.
fn test_runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

fn test_config(root: &Path) -> AppConfig {
    AppConfig {
        database_url: String::new(),
        database_max_connections: 2,
        redis_url: None,
        redis_key_prefix: String::new(),
        server_host: "localhost".into(),
        server_port: 0,
        ffmpeg_path: "ffmpeg".into(),
        ffprobe_path: "ffprobe".into(),
        transcode_dir: root.join("transcodes"),
        config_dir: root.join("config"),
        cache_dir: root.join("cache"),
        data_dir: root.join("data"),
        server_id: "test".into(),
        web_dir: None,
    }
}

#[test]
fn backup_and_restore_share_a_slot_that_is_released_on_drop_or_finish() {
    let status = Arc::new(StdMutex::new(BackupStatus::default()));
    let (snapshot, guard) =
        BackupOperationGuard::begin(&status, "backup", None, "Preparing full backup").unwrap();
    assert!(snapshot.running);
    assert!(snapshot.started_at.is_some());
    assert!(matches!(
        BackupOperationGuard::begin(&status, "restore", None, "Validating"),
        Err(AppError::ValidationError(message))
            if message == "A backup or restore operation is already running"
    ));
    drop(guard);
    {
        let interrupted = lock_status(&status);
        assert!(!interrupted.running);
        assert!(interrupted.completed_at.is_some());
        assert_eq!(
            interrupted.message.as_deref(),
            Some("Backup operation terminated unexpectedly")
        );
    }

    let name = new_upload_name();
    let (snapshot, guard) =
        BackupOperationGuard::begin(&status, "restore", Some(name.clone()), "Validating").unwrap();
    guard.finish(Ok(()), "Restore completed");
    assert!(snapshot.running);
    assert!(snapshot.completed_at.is_none());
    let finished = lock_status(&status);
    assert!(!finished.running);
    assert!(finished.completed_at.is_some());
    assert_eq!(finished.backup_name, Some(name));
    assert_eq!(finished.message.as_deref(), Some("Restore completed"));
}

#[test]
fn archive_padding_and_uncompressed_size_limits_are_inclusive() {
    use std::io::Read;

    let padding = 1024 * 1024;
    assert!(ensure_no_trailing_archive_data(std::io::repeat(0).take(padding)).is_ok());
    assert!(ensure_no_trailing_archive_data(std::io::repeat(0).take(padding + 1)).is_err());
    let mut limits = ArchiveLimits::default();
    limits.record_entry(MAX_UNCOMPRESSED_BACKUP_BYTES).unwrap();
    assert!(limits.record_entry(1).is_err());
    assert!(limits.record_entry(u64::MAX).is_err());
    limits.entries = MAX_ARCHIVE_ENTRIES - 1;
    limits.record_entry(0).unwrap();
    assert!(limits.record_entry(0).is_err());
}

#[test]
fn snapshot_limits_reject_an_oversized_file_before_copying_it() {
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("source");
    let copy = root.path().join("copy");
    write_fixture(&source.join("file"), b"too much");
    let mut limits = ArchiveLimits {
        uncompressed_bytes: MAX_UNCOMPRESSED_BACKUP_BYTES - 1,
        ..ArchiveLimits::default()
    };
    let runtime = test_runtime();
    let error = runtime
        .block_on(copy_directory(&source, &copy, Some(&mut limits), false))
        .unwrap_err();
    assert!(matches!(error, AppError::ValidationError(_)));
    assert!(!copy.join("file").exists());
    // Recovery copies have no archive budget.
    runtime
        .block_on(copy_directory(&source, &copy, None, false))
        .unwrap();
    assert_eq!(std::fs::read(copy.join("file")).unwrap(), b"too much");
}

#[test]
fn online_cache_copy_skips_transient_missing_subtrees_without_corrupting_limits() {
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("cache");
    let copy = root.path().join("copy");
    write_fixture(&source.join("keep.jpg"), b"poster");
    let transient_sub = source.join("rendered_tmp");
    write_fixture(&transient_sub.join("gone.webp"), b"temp");

    std::fs::remove_dir_all(&transient_sub).unwrap();
    let mut limits = ArchiveLimits::default();
    let runtime = test_runtime();
    runtime
        .block_on(copy_directory(&source, &copy, Some(&mut limits), true))
        .unwrap();
    assert_eq!(std::fs::read(copy.join("keep.jpg")).unwrap(), b"poster");
    assert_eq!(limits.entries, 2);
    assert_eq!(limits.uncompressed_bytes, 6);
}

#[test]
fn archive_names_are_restricted_to_safe_base_names() {
    assert!(is_backup_name("linlang-20260809.tar.gz"));
    assert!(!is_backup_name("../database.tar.gz"));
    assert!(!is_backup_name("backup.zip"));
    assert!(validate_backup_name(&new_upload_name()).is_ok());
    assert!(validate_backup_name(&format!("{}.tar.gz", "x".repeat(193))).is_ok());
    assert!(validate_backup_name(&format!("{}.tar.gz", "x".repeat(194))).is_err());
}

#[test]
fn archive_paths_reject_traversal_and_unexpected_roots() {
    let mut contents = ArchiveContents::default();
    contents
        .validate_path("data/cache/image.jpg", true, 1)
        .unwrap();
    for path in [
        "../database.dump",
        "data/subtitles/../other",
        "media/movie.mkv",
        "data/transcodes/segment.ts",
        "data/subtitles-other/1/sub.srt",
    ] {
        assert!(contents.validate_path(path, true, 1).is_err(), "{path}");
    }
}

#[test]
fn v1_requires_manifest_and_dump_but_allows_omitted_persistent_trees() {
    let mut contents = ArchiveContents::default();
    assert!(contents.finish().is_err());
    contents.validate_path("manifest.json", true, 1).unwrap();
    assert!(contents.finish().is_err());
    contents.validate_path("database.dump", true, 1).unwrap();
    contents.finish().unwrap();
    contents
        .validate_path("data/config/server-id", true, 1)
        .unwrap();
    contents.finish().unwrap();
}

fn write_archive_with_file(archive_path: &Path, entry: &str) {
    let file = std::fs::File::create(archive_path).unwrap();
    let encoder = flate2::write::GzEncoder::new(file, flate2::Compression::default());
    let mut archive = tar::Builder::new(encoder);
    let manifest =
        br#"{"format":"linlang-backup","version":1,"created_at":"2025-01-01T00:00:00Z"}"#;
    for (path, bytes) in [
        ("manifest.json", manifest.as_slice()),
        ("database.dump", b"dump".as_slice()),
        (entry, b"image".as_slice()),
    ] {
        let mut header = tar::Header::new_gnu();
        header.set_size(bytes.len() as u64);
        header.set_mode(0o600);
        header.set_cksum();
        archive.append_data(&mut header, path, bytes).unwrap();
    }
    let encoder = archive.into_inner().unwrap();
    encoder.finish().unwrap();
}

#[test]
fn archive_validation_handles_spaces_without_relaxing_entry_types() {
    let directory = tempfile::tempdir().unwrap();
    let archive_path = directory.path().join("backup.tar.gz");
    write_archive_with_file(&archive_path, "data/cache/poster with space.jpg");
    let runtime = test_runtime();
    let result = runtime.block_on(inspect_archive(&archive_path));
    assert!(result.is_ok(), "{result:?}");
    for path in [
        "data",
        "data/config",
        "data/images",
        "data/cache",
        "data/subtitles",
        "manifest.json",
        "database.dump",
    ] {
        write_archive_with_file(&archive_path, path);
        assert!(
            runtime.block_on(inspect_archive(&archive_path)).is_err(),
            "{path}"
        );
    }
}

#[test]
fn temp_file_guard_removes_part_file_on_drop_unless_disarmed() {
    let dir = tempfile::tempdir().unwrap();
    let leaked = dir.path().join(".upload.part");
    std::fs::write(&leaked, b"partial").unwrap();
    {
        let _guard = TempFileGuard::new(leaked.clone());
    }
    assert!(!leaked.exists(), "TempFileGuard must delete file on drop");

    let kept = dir.path().join(".kept.part");
    std::fs::write(&kept, b"complete").unwrap();
    {
        let mut guard = TempFileGuard::new(kept.clone());
        guard.disarm();
    }
    assert!(kept.exists(), "Disarmed TempFileGuard must keep file");
}

#[test]
fn dropped_staging_is_cleaned_without_removing_recovery_files() {
    let dir = tempfile::tempdir().unwrap();
    test_runtime().block_on(async {
        let staging = StagingDirectory::create(dir.path(), "restore")
            .await
            .unwrap();
        let point = RestorePoint::create(dir.path()).await.unwrap();
        let path = staging.path.clone();
        tokio::fs::write(point.database(), b"keep").await.unwrap();
        drop(staging);
        tokio::time::timeout(Duration::from_secs(2), async {
            while tokio::fs::try_exists(&path).await.unwrap() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(tokio::fs::read(point.database()).await.unwrap(), b"keep");
    });
}

#[test]
fn managed_subtitles_round_trip_and_restore_previous_contents_on_rollback() {
    let dir = tempfile::tempdir().unwrap();
    let source = test_config(&dir.path().join("source"));
    let target = test_config(&dir.path().join("target"));
    write_fixture(&source.config_dir.join("server-id"), b"new server");
    write_fixture(&source.cache_dir.join("poster.jpg"), b"poster");
    write_fixture(&source.data_dir.join("images/avatar.jpg"), b"avatar");
    write_fixture(&source.data_dir.join("subtitles/42/sub.srt"), b"archived");
    let live = target.data_dir.join("subtitles/42/sub.srt");
    write_fixture(&live, b"previous");
    write_fixture(&target.data_dir.join("subtitles/42/old.srt"), b"old");

    let runtime = test_runtime();
    let data = runtime.block_on(round_trip_archive(dir.path(), &source));
    assert_eq!(
        std::fs::read(data.join("subtitles/42/sub.srt")).unwrap(),
        b"archived"
    );
    let mut point = runtime.block_on(RestorePoint::create(dir.path())).unwrap();
    runtime
        .block_on(point.replace_directories(&target, &data))
        .unwrap();
    assert_eq!(std::fs::read(&live).unwrap(), b"archived");
    assert!(!target.data_dir.join("subtitles/42/old.srt").exists());
    assert!(target.config_dir.join("server-id").exists());
    assert!(target.cache_dir.join("poster.jpg").exists());
    assert!(target.data_dir.join("images/avatar.jpg").exists());

    // Simulate a failure after the last directory was installed.
    runtime.block_on(point.rollback_directories()).unwrap();
    assert_eq!(std::fs::read(&live).unwrap(), b"previous");
    assert!(target.data_dir.join("subtitles/42/old.srt").exists());
    assert!(point.root.join("subtitles/42/sub.srt").exists());
    assert!(!target.config_dir.exists());
    assert!(!target.cache_dir.exists());
    assert!(!target.data_dir.join("images").exists());
}

fn write_fixture(path: &Path, bytes: &[u8]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
}

async fn round_trip_archive(root: &Path, config: &AppConfig) -> PathBuf {
    let staging = root.join("staging");
    let archive = root.join("backup.tar.gz");
    let extracted = root.join("extracted");
    tokio::fs::create_dir(&staging).await.unwrap();
    tokio::fs::write(staging.join("database.dump"), b"dump")
        .await
        .unwrap();
    create_archive(config, &staging, &archive).await.unwrap();
    inspect_archive(&archive).await.unwrap();
    extract_archive(&archive, &extracted).await.unwrap();
    validate_extracted_backup(&extracted).await.unwrap();
    extracted.join("data")
}

#[test]
fn fresh_install_restores_subtitles_and_rollback_removes_new_directory() {
    let dir = tempfile::tempdir().unwrap();
    let source = test_config(&dir.path().join("source"));
    let target = test_config(&dir.path().join("target"));
    write_fixture(&source.data_dir.join("subtitles/42/sub.srt"), b"archived");

    let runtime = test_runtime();
    let data = runtime.block_on(round_trip_archive(dir.path(), &source));
    let mut point = runtime.block_on(RestorePoint::create(dir.path())).unwrap();
    runtime
        .block_on(point.replace_directories(&target, &data))
        .unwrap();
    let live = target.data_dir.join("subtitles");
    assert_eq!(std::fs::read(live.join("42/sub.srt")).unwrap(), b"archived");
    runtime.block_on(point.rollback_directories()).unwrap();
    assert!(!live.exists());
}

#[test]
fn legacy_v1_omitted_trees_restore_and_roll_back() {
    let dir = tempfile::tempdir().unwrap();
    let archive = dir.path().join("legacy.tar.gz");
    // No directory headers, just the original manifest, dump and one file.
    write_archive_with_file(&archive, "data/config/server-id");
    let staging = dir.path().join("extracted");
    let target = test_config(&dir.path().join("live"));
    let stale = target.data_dir.join("images/stale.jpg");
    let subtitle = target.data_dir.join("subtitles/42/sub.srt");
    write_fixture(&stale, b"old");
    write_fixture(&subtitle, b"keep");

    let runtime = test_runtime();
    runtime.block_on(inspect_archive(&archive)).unwrap();
    runtime
        .block_on(extract_archive(&archive, &staging))
        .unwrap();
    runtime
        .block_on(validate_extracted_backup(&staging))
        .unwrap();
    let data = staging.join("data");
    for name in ["images", "cache", "subtitles"] {
        assert!(!data.join(name).exists());
    }
    let mut point = runtime.block_on(RestorePoint::create(dir.path())).unwrap();
    runtime
        .block_on(point.replace_directories(&target, &data))
        .unwrap();
    assert_eq!(
        std::fs::read(target.config_dir.join("server-id")).unwrap(),
        b"image"
    );
    assert!(target.cache_dir.is_dir());
    assert!(target.data_dir.join("images").is_dir());
    assert!(!stale.exists());
    assert_eq!(std::fs::read(&subtitle).unwrap(), b"keep");
    runtime.block_on(point.rollback_directories()).unwrap();
    assert_eq!(std::fs::read(&stale).unwrap(), b"old");
    assert_eq!(std::fs::read(&subtitle).unwrap(), b"keep");
    assert!(!target.config_dir.exists());
    assert!(!target.cache_dir.exists());
}

#[test]
fn omitted_subtitles_preserve_live_subtitles_and_explicit_empty_dirs_clear_files() {
    let dir = tempfile::tempdir().unwrap();
    let source = test_config(&dir.path().join("source"));
    let target = test_config(&dir.path().join("target"));
    write_fixture(&source.config_dir.join("server-id"), b"legacy");
    let live = target.data_dir.join("subtitles/42/sub.srt");
    write_fixture(&live, b"keep");
    let old = target.cache_dir.join("old");
    write_fixture(&old, b"old");

    let runtime = test_runtime();
    let data = runtime.block_on(round_trip_archive(dir.path(), &source));
    assert!(!data.join("subtitles").exists());
    assert!(data.join("cache").is_dir());
    assert!(data.join("images").is_dir());
    let mut point = runtime.block_on(RestorePoint::create(dir.path())).unwrap();
    runtime
        .block_on(point.replace_directories(&target, &data))
        .unwrap();
    assert_eq!(
        std::fs::read(target.config_dir.join("server-id")).unwrap(),
        b"legacy"
    );
    assert!(!old.exists());
    assert!(target.cache_dir.is_dir());
    assert!(!point.root.join("subtitles").exists());
    assert_eq!(std::fs::read(&live).unwrap(), b"keep");
    runtime.block_on(point.rollback_directories()).unwrap();
    assert!(old.exists());
    assert_eq!(std::fs::read(&live).unwrap(), b"keep");
}

#[test]
fn explicit_empty_subtitles_directory_clears_live_files_and_can_be_rolled_back() {
    let dir = tempfile::tempdir().unwrap();
    let source = test_config(&dir.path().join("source"));
    let target = test_config(&dir.path().join("target"));
    std::fs::create_dir_all(source.data_dir.join("subtitles")).unwrap();
    let live = target.data_dir.join("subtitles/42/sub.srt");
    write_fixture(&live, b"old");

    let runtime = test_runtime();
    let data = runtime.block_on(round_trip_archive(dir.path(), &source));
    assert!(data.join("subtitles").is_dir());
    let mut point = runtime.block_on(RestorePoint::create(dir.path())).unwrap();
    runtime
        .block_on(point.replace_directories(&target, &data))
        .unwrap();
    assert!(target.data_dir.join("subtitles").is_dir());
    assert!(!live.exists());
    runtime.block_on(point.rollback_directories()).unwrap();
    assert_eq!(std::fs::read(&live).unwrap(), b"old");
}

#[test]
fn failed_database_rollback_survives_staging_cleanup_with_previous_files() {
    let dir = tempfile::tempdir().unwrap();
    let staging = dir.path().join(".restore-test");
    let config = dir.path().join("config");
    std::fs::create_dir_all(staging.join("data/config")).unwrap();
    std::fs::create_dir(&config).unwrap();
    std::fs::write(config.join("old"), b"old").unwrap();
    let runtime = test_runtime();
    let mut point = runtime.block_on(RestorePoint::create(dir.path())).unwrap();
    std::fs::write(point.database(), b"rollback dump").unwrap();
    runtime
        .block_on(point.replace_directories(&test_config(dir.path()), &staging.join("data")))
        .unwrap();
    let error = point
        .check_rollback(
            &AppError::InternalError("install failed".into()),
            runtime.block_on(point.rollback_directories()),
            Err(AppError::InternalError("pg_restore failed".into())),
        )
        .unwrap_err();
    std::fs::remove_dir_all(&staging).unwrap();

    assert!(error.to_string().contains("pg_restore failed"));
    assert!(
        error
            .to_string()
            .contains(&point.root.display().to_string())
    );
    assert_eq!(std::fs::read(point.database()).unwrap(), b"rollback dump");
    assert!(point.root.join("config/old").exists());
    assert!(config.join("old").exists());
}

#[test]
fn rollback_reports_every_failure_and_continues_in_reverse_order() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = test_runtime();
    let mut point = runtime.block_on(RestorePoint::create(dir.path())).unwrap();
    let new_dir = dir.path().join("new");
    runtime
        .block_on(point.snapshot_directory(&new_dir, "images"))
        .unwrap();
    std::fs::create_dir(&new_dir).unwrap();
    for name in ["config", "cache"] {
        let live = dir.path().join(name);
        std::fs::create_dir(&live).unwrap();
        runtime
            .block_on(point.snapshot_directory(&live, name))
            .unwrap();
        std::fs::write(live, b"blocked").unwrap();
    }
    let error = runtime
        .block_on(point.rollback_directories())
        .unwrap_err()
        .to_string();
    assert!(error.contains("config") && error.contains("cache"));
    assert!(!new_dir.exists());
    assert!(point.root.join("config").is_dir());
    assert!(point.root.join("cache").is_dir());
}

#[cfg(target_os = "linux")]
#[test]
fn cross_device_snapshot_is_registered_before_live_contents_are_cleared() {
    use std::os::unix::fs::MetadataExt;

    let dir = tempfile::tempdir().unwrap();
    let Ok(mount) = tempfile::tempdir_in("/dev/shm") else {
        return;
    };
    if dir.path().metadata().unwrap().dev() == mount.path().metadata().unwrap().dev() {
        return;
    }
    let live = mount.path().join("cache");
    std::fs::create_dir(&live).unwrap();
    std::fs::write(live.join("first"), b"original").unwrap();
    std::fs::write(live.join("second"), b"keep").unwrap();
    let runtime = test_runtime();
    let mut point = runtime.block_on(RestorePoint::create(dir.path())).unwrap();
    runtime
        .block_on(point.snapshot_directory(&live, "cache"))
        .unwrap();
    // Simulate failure halfway through clearing a mounted directory.
    std::fs::remove_file(live.join("first")).unwrap();
    runtime.block_on(point.rollback_directories()).unwrap();
    assert_eq!(std::fs::read(live.join("first")).unwrap(), b"original");
    assert_eq!(std::fs::read(live.join("second")).unwrap(), b"keep");
    assert!(point.root.join("cache/first").exists());
}

#[test]
fn replace_persistent_directories_rolls_back_earlier_dirs_on_mid_loop_failure() {
    let dir = tempfile::tempdir().unwrap();
    let live_config = dir.path().join("live_config");
    std::fs::create_dir_all(&live_config).unwrap();
    std::fs::write(live_config.join("state.txt"), b"original-config").unwrap();

    // Point second live path under a regular file so moving/creating fails mid-loop
    let blocker_file = dir.path().join("blocker");
    std::fs::write(&blocker_file, b"not-a-dir").unwrap();
    let impossible_live_cache = blocker_file.join("cache");

    let restored_root = dir.path().join("restored");
    std::fs::create_dir_all(restored_root.join("config")).unwrap();
    std::fs::write(
        restored_root.join("config").join("state.txt"),
        b"restored-config",
    )
    .unwrap();
    std::fs::create_dir_all(restored_root.join("cache")).unwrap();

    let runtime = test_runtime();
    let mut point = runtime.block_on(RestorePoint::create(dir.path())).unwrap();
    let mut config = test_config(dir.path());
    config.config_dir = live_config.clone();
    config.cache_dir = impossible_live_cache;
    let result = runtime.block_on(point.replace_directories(&config, &restored_root));
    assert!(
        result.is_err(),
        "Expected mid-loop failure on invalid target"
    );
    runtime.block_on(point.rollback_directories()).unwrap();
    assert_eq!(
        std::fs::read_to_string(live_config.join("state.txt")).unwrap(),
        "original-config",
        "Earlier replaced directory must be rolled back when a later directory fails"
    );
}

#[test]
fn multi_member_gzip_archive_cannot_smuggle_invalid_entries_past_inspection() {
    let dir = tempfile::tempdir().unwrap();
    let member1 = dir.path().join("m1.tar.gz");
    let member2 = dir.path().join("m2.tar.gz");
    let combined = dir.path().join("combined.tar.gz");

    // Member 1: valid backup archive
    write_archive_with_file(&member1, "data/cache/ok.jpg");

    // Member 2: a second concatenated gzip stream containing an unsafe entry
    {
        let file = std::fs::File::create(&member2).unwrap();
        let encoder = flate2::write::GzEncoder::new(file, flate2::Compression::default());
        let mut archive = tar::Builder::new(encoder);
        let bytes = b"smuggled";
        let mut header = tar::Header::new_gnu();
        header.set_size(bytes.len() as u64);
        header.set_mode(0o600);
        header.set_cksum();
        archive
            .append_data(&mut header, "data/smuggled.txt", bytes.as_slice())
            .unwrap();
        archive.into_inner().unwrap().finish().unwrap();
    }

    let mut bytes = std::fs::read(&member1).unwrap();
    bytes.extend_from_slice(&std::fs::read(&member2).unwrap());
    std::fs::write(&combined, bytes).unwrap();

    let runtime = test_runtime();
    assert!(
        runtime.block_on(inspect_archive(&combined)).is_err(),
        "Multi-member gzip archive with smuggled second member must be rejected by inspect_archive"
    );
    let extract_dir = dir.path().join("out");
    std::fs::create_dir_all(&extract_dir).unwrap();
    assert!(
        runtime
            .block_on(extract_archive(&combined, &extract_dir))
            .is_err(),
        "In-process extraction must also reject multi-member smuggled entries"
    );
    assert!(
        !extract_dir.join("data/smuggled.txt").exists(),
        "Smuggled file must never be written to staging"
    );
}

#[test]
fn pg_restore_uses_explicit_database_transaction_and_environment_credentials() {
    let params = PgConnectionParams::parse(
        "postgres://lin%20lang:s3cr%40t@db.internal:5433/linlang%20prod?sslmode=require",
    )
    .unwrap();
    let command = build_pg_restore_command(&params, Path::new("incoming.dump"));
    assert_pg_command(
        command,
        "pg_restore",
        &[
            "--dbname",
            "linlang prod",
            "--schema=public",
            "--no-owner",
            "--no-privileges",
            "--exit-on-error",
            "--single-transaction",
            "incoming.dump",
        ],
        &[
            ("PGHOST", "db.internal"),
            ("PGPORT", "5433"),
            ("PGUSER", "lin lang"),
            ("PGPASSWORD", "s3cr@t"),
            ("PGDATABASE", "linlang prod"),
            ("PGSSLMODE", "require"),
        ],
    );
}

#[test]
fn pg_dump_and_restore_honor_query_overrides_including_socket_and_database() {
    let params = PgConnectionParams::parse(concat!(
        "postgresql://original:old@host:5432/old?",
        "host=%2Fvar%2Frun%2Fpostgresql&port=5434&user=backup&",
        "password=s%23cret&dbname=first&dbname=second&sslmode=verify-full"
    ))
    .unwrap();
    let environment = [
        ("PGHOST", "/var/run/postgresql"),
        ("PGPORT", "5434"),
        ("PGUSER", "backup"),
        ("PGPASSWORD", "s#cret"),
        ("PGDATABASE", "second"),
        ("PGSSLMODE", "verify-full"),
    ];
    let dump = Path::new("database.dump");
    assert_pg_command(
        build_pg_dump_command(&params, dump),
        "pg_dump",
        &[
            "--dbname",
            "second",
            "--schema=public",
            "--format=custom",
            "--no-owner",
            "--no-privileges",
            "--file",
            "database.dump",
        ],
        &environment,
    );
    assert_pg_command(
        build_pg_restore_command(&params, dump),
        "pg_restore",
        &[
            "--dbname",
            "second",
            "--schema=public",
            "--no-owner",
            "--no-privileges",
            "--exit-on-error",
            "--single-transaction",
            "database.dump",
        ],
        &environment,
    );
}

#[test]
fn pg_tools_follow_sqlx_hostaddr_precedence_and_public_schema_scope() {
    use std::collections::BTreeMap;

    let path = Path::new("database.dump");
    for (query, host, address) in [
        ("host=db&hostaddr=192.0.2.5", "192.0.2.5", Some("192.0.2.5")),
        (
            "hostaddr=2001%3Adb8%3A%3A1",
            "2001:db8::1",
            Some("2001:db8::1"),
        ),
        ("hostaddr=192.0.2.5&host=db", "db", None),
        ("host=/run/pg&hostaddr=192.0.2.5", "/run/pg", None),
    ] {
        let url = format!("postgres://original/old?dbname=effective&{query}");
        let params = PgConnectionParams::parse(&url).unwrap();
        assert_eq!(params.database_url, url.as_str());
        for command in [
            build_pg_dump_command(&params, path),
            build_pg_restore_command(&params, path),
        ] {
            let command = command.as_std();
            let env: BTreeMap<_, _> = command
                .get_envs()
                .map(|(k, v)| (k.to_str().unwrap(), v.map(|s| s.to_str().unwrap())))
                .collect();
            assert_eq!(env["PGHOST"], Some(host));
            assert_eq!(env["PGHOSTADDR"], address);
            let args: Vec<_> = command
                .get_args()
                .take(3)
                .map(|s| s.to_str().unwrap())
                .collect();
            assert_eq!(args, ["--dbname", "effective", "--schema=public"]);
        }
    }
}

#[test]
fn pg_tools_reject_ambiguous_endpoints_before_maintenance() {
    for url in [
        "postgres://a,b/db",
        "postgres://a%2Cb/db?host=override",
        "postgres://host/db?host=a%2Cb",
        "postgres://host/db?hostaddr=192.0.2.1,192.0.2.2",
        "postgres://host/db?hostaddr=not-an-ip",
        "postgres://host/db?port=5432,5433",
    ] {
        assert!(PgConnectionParams::parse(url).is_err(), "{url}");
    }
}

#[test]
fn pg_restore_list_is_offline_and_database_names_cannot_be_connection_strings() {
    assert_pg_command(
        build_pg_restore_list_command(Path::new("backup with spaces.dump")),
        "pg_restore",
        &["--list", "backup with spaces.dump"],
        &[],
    );
    for url in [
        "https://host/db",
        "postgres://host/db?dbname=password%3Dsecret",
        "postgres://host/postgres%3A%2F%2Fother%3Asecret%40host%2Fdb",
        "postgres://host/db?password=bad%00value",
    ] {
        assert!(PgConnectionParams::parse(url).is_err());
    }
}

fn assert_pg_command(
    command: Command,
    program: &str,
    expected_args: &[&str],
    expected_env: &[(&str, &str)],
) {
    use std::collections::BTreeMap;

    let command = command.as_std();
    let args: Vec<_> = command
        .get_args()
        .map(|arg| arg.to_str().unwrap())
        .collect();
    let env: BTreeMap<_, _> = command
        .get_envs()
        .filter_map(|(key, value)| Some((key.to_str()?, value?.to_str()?)))
        .collect();
    assert_eq!(command.get_program(), program);
    assert_eq!(args, expected_args);
    assert_eq!(env, expected_env.iter().copied().collect());
    if let Some(&password) = env.get("PGPASSWORD") {
        assert!(args.iter().all(|arg| !arg.contains(password)));
    }
}

#[test]
#[ignore = "Requires disposable PostgreSQL 18 + pg_dump/pg_restore 18"]
fn postgres_dump_restore_and_automatic_rollback() {
    use emby_db::repo::settings;

    // A schema reset is destructive. Never fall back to the application's
    // DATABASE_URL or the integration suite's shared database.
    let url = std::env::var("LINLANG_BACKUP_TEST_DATABASE_URL")
        .expect("Set LINLANG_BACKUP_TEST_DATABASE_URL to a disposable linlang_backup_test DB");
    let params = PgConnectionParams::parse(&url).unwrap();
    assert_eq!(params.database, "linlang_backup_test");
    assert_eq!(
        reqwest::Url::parse(&url).unwrap().path(),
        "/linlang_backup_test"
    );
    let dir = tempfile::tempdir().unwrap();
    let mut config = test_config(dir.path());
    config.database_url = url.clone();
    test_runtime().block_on(async {
        let pool = emby_db::pool::create_pool(&url, 2).await.unwrap();
        emby_db::pool::run_migrations(&pool).await.unwrap();
        let key = "backup-test-marker";
        settings::set(&pool, key, "archived").await.unwrap();
        let dump = create_database_dump(&params, &dir.path().join("good.dump"))
            .await
            .unwrap();
        settings::set(&pool, key, "changed").await.unwrap();
        pool.close().await;

        run_database_restore(&params, &dump).await.unwrap();
        let pool = emby_db::pool::create_pool(&url, 2).await.unwrap();
        assert_eq!(
            settings::get(&pool, key).await.unwrap().as_deref(),
            Some("archived")
        );
        settings::set(&pool, key, "before failure").await.unwrap();
        let (app, _, _) = AppState::new(pool, config, tokio::sync::mpsc::channel(1).0, None);
        let state = BackupContext {
            app,
            status: Arc::default(),
            server_control_tx: None,
        };
        assert_corrupt_dump_fails_before_maintenance(&state, dir.path()).await;
        assert_data_only_restore_rolls_back(&state, &params, dir.path()).await;

        let pool = emby_db::pool::create_pool(&url, 2).await.unwrap();
        assert_eq!(
            settings::get(&pool, key).await.unwrap().as_deref(),
            Some("before failure")
        );
        pool.close().await;
    });
}

async fn assert_corrupt_dump_fails_before_maintenance(state: &BackupContext, root: &Path) {
    let staging = root.join("corrupt");
    let backups = backups_dir(&state.app);
    tokio::fs::create_dir_all(&backups).await.unwrap();
    tokio::fs::create_dir(&staging).await.unwrap();
    tokio::fs::write(staging.join("database.dump"), b"invalid")
        .await
        .unwrap();
    let name = "corrupt.tar.gz";
    create_archive(&state.app.config, &staging, &backups.join(name))
        .await
        .unwrap();
    let mut restart = false;
    let error = restore_backup(state, name, &mut restart).await.unwrap_err();
    assert!(matches!(error, AppError::ValidationError(message) if message.contains("dump")));
    assert!(!restart);
    assert!(!state.app.db.is_closed());
    let mut files = tokio::fs::read_dir(&backups).await.unwrap();
    while let Some(file) = files.next_entry().await.unwrap() {
        assert_eq!(file.file_name(), name);
    }
}

async fn assert_data_only_restore_rolls_back(
    state: &BackupContext,
    params: &PgConnectionParams<'_>,
    root: &Path,
) {
    // The TOC is valid, but COPY cannot load into an empty schema without
    // the table definition. Exercise the production rollback branch.
    let staging = root.join("data-only");
    tokio::fs::create_dir(&staging).await.unwrap();
    let mut command = build_pg_dump_command(params, &staging.join("database.dump"));
    command.args(["--data-only", "--table=public.server_settings"]);
    run_command(&mut command, "pg_dump").await.unwrap();
    let name = "data-only.tar.gz";
    let archive = backups_dir(&state.app).join(name);
    create_archive(&state.app.config, &staging, &archive)
        .await
        .unwrap();
    let mut restart = false;
    let error = restore_backup(state, name, &mut restart).await.unwrap_err();
    assert!(error.to_string().contains("pg_restore exited"), "{error}");
    assert!(state.app.db.is_closed());
    assert!(restart, "rollback failed: {error}");
}
