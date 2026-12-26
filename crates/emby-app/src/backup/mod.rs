//! Administrator-only portable backup and recovery.
//!
//! A backup is a single `tar.gz` archive containing a PostgreSQL custom-format
//! logical dump plus Linlang's configuration, artwork and managed subtitles.
//! Media roots, STRM targets, transcoding work files, logs and Redis are never
//! copied.  Restore only accepts an archive made by this service, validates its
//! paths before extraction, and asks the hosting server to restart afterwards.

mod pg_tools;
use pg_tools::*;
mod archive;
pub use archive::*;
mod filesystem;
use filesystem::*;
mod rollback;

use std::{
    path::{Component, Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex as StdMutex, MutexGuard},
    time::Duration,
};

use chrono::Utc;
use flate2::read::MultiGzDecoder;
use serde::{Deserialize, Serialize};
use tokio::{process::Command, sync::watch};
use tracing::{debug, info, warn};
use uuid::Uuid;

use emby_core::{
    config::AppConfig,
    error::{AppError, AppResult},
    state::AppState,
};
use emby_dto::admin::BackupFile;

use crate::{
    temp_file::TempFileGuard,
    types::{BackupStatus, ServerControl},
};

const BACKUP_FORMAT: &str = "linlang-backup";
const BACKUP_VERSION: u32 = 1;
const BACKUP_DIR_NAME: &str = "backups";
const MAX_ARCHIVE_ENTRIES: usize = 1_000_000;
const MAX_UNCOMPRESSED_BACKUP_BYTES: u64 = 1_u64 << 40;
const MAX_MANIFEST_BYTES: u64 = 64 * 1024;
const DUMP_LIST_TIMEOUT: Duration = Duration::from_secs(60);

/// Names are relative to the archive's data/ directory and to the recovery point.
struct BackupDirectorySpec {
    name: &'static str,
    // An omitted v1 subtitle tree does not establish that subtitles were empty.
    preserve_if_missing: bool,
    live_path: fn(&AppConfig) -> PathBuf,
}

const BACKUP_DIRECTORIES: [BackupDirectorySpec; 4] = [
    BackupDirectorySpec {
        name: "config",
        preserve_if_missing: false,
        live_path: |config| config.config_dir.clone(),
    },
    BackupDirectorySpec {
        name: "cache",
        preserve_if_missing: false,
        live_path: |config| config.cache_dir.clone(),
    },
    BackupDirectorySpec {
        name: "images",
        preserve_if_missing: false,
        live_path: |config| config.data_dir.join("images"),
    },
    BackupDirectorySpec {
        name: "subtitles",
        preserve_if_missing: true,
        live_path: |config| config.data_dir.join("subtitles"),
    },
];

#[derive(Clone)]
pub struct BackupContext {
    pub app: AppState,
    pub status: Arc<StdMutex<BackupStatus>>,
    pub server_control_tx: Option<watch::Sender<ServerControl>>,
}

impl BackupContext {
    pub fn status_snapshot(&self) -> BackupStatus {
        lock_status(&self.status).clone()
    }

    fn set_message(&self, message: &str) {
        lock_status(&self.status).message = Some(message.into());
    }

    fn check_shutdown(&self) -> AppResult<()> {
        if *self.app.subscribe_job_shutdown().borrow() {
            return Err(AppError::ServiceUnavailable(
                "Server is shutting down".into(),
            ));
        }
        Ok(())
    }
}

fn lock_status(status: &StdMutex<BackupStatus>) -> MutexGuard<'_, BackupStatus> {
    status
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[derive(Debug, Serialize, Deserialize)]
struct BackupManifest {
    format: String,
    version: u32,
    created_at: chrono::DateTime<Utc>,
}

struct RestorePoint {
    root: PathBuf,
    directories: Vec<ReplacedDirectory>,
}

struct ReplacedDirectory {
    live: PathBuf,
    previous: Option<PathBuf>,
}

pub async fn list_backups(app: &AppState) -> AppResult<Vec<BackupFile>> {
    let backup_dir = backups_dir(app);
    tokio::fs::create_dir_all(&backup_dir).await?;
    let mut entries = tokio::fs::read_dir(&backup_dir).await?;
    let mut backups = Vec::new();
    while let Some(entry) = entries.next_entry().await? {
        let file_type = entry.file_type().await?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if !file_type.is_file() || !is_backup_name(&name) {
            continue;
        }
        let metadata = entry.metadata().await?;
        backups.push(BackupFile {
            name,
            size: metadata.len(),
            modified_at: metadata.modified().ok().map(chrono::DateTime::<Utc>::from),
        });
    }
    backups.sort_by_key(|backup| std::cmp::Reverse(backup.modified_at));
    Ok(backups)
}

/// Releases the shared operation slot even if a worker panics or is cancelled.
pub struct BackupOperationGuard {
    status: Arc<StdMutex<BackupStatus>>,
    finished: bool,
}

impl BackupOperationGuard {
    pub fn begin(
        shared: &Arc<StdMutex<BackupStatus>>,
        operation: &str,
        backup_name: Option<String>,
        message: &str,
    ) -> AppResult<(BackupStatus, Self)> {
        let mut status = lock_status(shared);
        if status.running {
            return Err(AppError::ValidationError(
                "A backup or restore operation is already running".into(),
            ));
        }
        *status = BackupStatus {
            running: true,
            operation: Some(operation.into()),
            started_at: Some(Utc::now()),
            completed_at: None,
            backup_name,
            message: Some(message.into()),
        };
        let snapshot = status.clone();
        drop(status);
        Ok((
            snapshot,
            Self {
                status: Arc::clone(shared),
                finished: false,
            },
        ))
    }

    pub fn finish(mut self, result: AppResult<()>, success_message: &str) {
        self.finished = true;
        let mut status = lock_status(&self.status);
        status.running = false;
        status.completed_at = Some(Utc::now());
        status.message = match result {
            Ok(()) => Some(success_message.into()),
            Err(error) => {
                warn!(%error, "Backup operation failed");
                Some(format!("Backup operation failed: {error}"))
            }
        };
    }
}

impl Drop for BackupOperationGuard {
    fn drop(&mut self) {
        if !self.finished {
            let mut status = lock_status(&self.status);
            status.running = false;
            status.completed_at = Some(Utc::now());
            status.message = Some("Backup operation terminated unexpectedly".into());
            warn!("Backup operation exited without finishing cleanly");
        }
    }
}

pub fn spawn_backup_job(context: BackupContext) -> AppResult<BackupStatus> {
    let (response, guard) =
        BackupOperationGuard::begin(&context.status, "backup", None, "Preparing full backup")?;
    tokio::spawn(async move {
        let result = create_backup(&context).await;
        guard.finish(result, "Backup completed");
    });
    Ok(response)
}

pub async fn spawn_restore_job(context: BackupContext, name: String) -> AppResult<BackupStatus> {
    let archive = backup_path(&context.app, &name)?;
    tokio::fs::metadata(&archive)
        .await
        .map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => AppError::NotFound("Backup not found".into()),
            _ => AppError::IoError(error),
        })?;
    let (response, guard) = BackupOperationGuard::begin(
        &context.status,
        "restore",
        Some(name.clone()),
        "Validating backup before restore",
    )?;
    // Register before spawning so a simultaneous shutdown waits for the worker.
    let active = context.app.track_active_job();
    tokio::spawn(async move {
        let _active = active;
        run_restore(context, name, guard).await;
    });
    Ok(response)
}

/// Only disposable staging trees use this guard. Recovery points must survive
/// errors, cancellation and successful restores alike.
struct StagingDirectory {
    path: PathBuf,
    cleaned: bool,
}

impl StagingDirectory {
    async fn create(backups: &Path, operation: &str) -> AppResult<Self> {
        let path = backups.join(format!(".{operation}-{}", Uuid::new_v4()));
        tokio::fs::create_dir(&path).await?;
        Ok(Self {
            path,
            cleaned: false,
        })
    }

    async fn cleanup(mut self) {
        remove_staging(&self.path).await;
        self.cleaned = true;
    }
}

impl Drop for StagingDirectory {
    fn drop(&mut self) {
        if !self.cleaned
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            let path = self.path.clone();
            runtime.spawn(async move { remove_staging(&path).await });
        }
    }
}

async fn remove_staging(path: &Path) {
    if let Err(error) = tokio::fs::remove_dir_all(path).await
        && error.kind() != std::io::ErrorKind::NotFound
    {
        warn!(path = %path.display(), %error, "Cannot remove backup staging directory");
    }
}

/// Creates an archive while the caller holds the backup operation guard.
pub async fn create_backup(state: &BackupContext) -> AppResult<()> {
    let config = &state.app.config;
    let params = PgConnectionParams::parse(&config.database_url)?;
    let backups = backups_dir(&state.app);
    tokio::fs::create_dir_all(&backups).await?;
    let name = new_backup_name("linlang");
    let archive = backups.join(&name);
    let temporary_archive = backups.join(format!(".{name}.part"));
    let mut partial = TempFileGuard::new(temporary_archive.clone());
    let staging = StagingDirectory::create(&backups, "backup").await?;
    let result: AppResult<()> = async {
        state.set_message("Creating PostgreSQL logical dump");
        create_database_dump(&params, &staging.path.join("database.dump")).await?;
        state.set_message("Archiving configuration, artwork and managed subtitles");
        create_archive(config, &staging.path, &temporary_archive).await?;
        // Only a fully inspected archive may become visible to downloads.
        tokio::fs::rename(&temporary_archive, &archive).await?;
        partial.disarm();
        Ok(())
    }
    .await;
    staging.cleanup().await;
    result?;
    lock_status(&state.status).backup_name = Some(name.clone());
    info!(backup = %name, "Created Linlang backup");
    Ok(())
}

async fn create_archive(config: &AppConfig, staging: &Path, archive: &Path) -> AppResult<()> {
    let manifest = BackupManifest {
        format: BACKUP_FORMAT.into(),
        version: BACKUP_VERSION,
        created_at: Utc::now(),
    };
    let bytes = serde_json::to_vec_pretty(&manifest).map_err(|error| {
        AppError::InternalError(format!("Cannot encode backup manifest: {error}"))
    })?;
    let dump = tokio::fs::metadata(staging.join("database.dump")).await?;
    let mut limits = ArchiveLimits::default();
    limits.record_entry(bytes.len() as u64)?;
    limits.record_entry(dump.len())?;
    limits.record_entry(0)?; // data/
    tokio::fs::write(staging.join("manifest.json"), bytes).await?;
    let data = staging.join("data");
    tokio::fs::create_dir(&data).await?;
    for spec in &BACKUP_DIRECTORIES {
        let source = (spec.live_path)(config);
        let target = data.join(spec.name);
        if directory_exists(&source).await? {
            let allow_transient_missing = spec.name == "cache";
            copy_directory(&source, &target, Some(&mut limits), allow_transient_missing).await?;
        } else if !spec.preserve_if_missing {
            // A fresh installation may have no artwork yet.
            limits.record_entry(0)?;
            tokio::fs::create_dir(&target).await?;
        }
    }
    run_tar_create(staging, archive).await?;
    inspect_archive(archive).await
}

async fn run_restore(state: BackupContext, name: String, guard: BackupOperationGuard) {
    let mut restart = false;
    let result = restore_backup(&state, &name, &mut restart).await;
    let success = if state.server_control_tx.is_some() {
        "Restore completed. Server is restarting"
    } else {
        "Restore completed. Restart the server before serving requests"
    };
    guard.finish(result, success);
    if restart && let Some(tx) = &state.server_control_tx {
        tx.send_replace(ServerControl::Restart);
    }
}

/// Restores under the operation guard. The caller must honor `restart` even on
/// error if the database pool closed and rollback succeeded.
pub async fn restore_backup(
    state: &BackupContext,
    name: &str,
    restart: &mut bool,
) -> AppResult<()> {
    *restart = false;
    let archive = backup_path(&state.app, name)?;
    let params = PgConnectionParams::parse(&state.app.config.database_url)?;
    state.set_message("Validating backup archive");
    inspect_archive(&archive).await?;
    let backups = backups_dir(&state.app);
    let staging = StagingDirectory::create(&backups, "restore").await?;
    let result = async {
        extract_archive(&archive, &staging.path).await?;
        validate_extracted_backup(&staging.path).await?;
        state.set_message("Verifying PostgreSQL backup dump");
        let incoming = verify_database_dump(&staging.path.join("database.dump")).await?;
        restore_verified_backup(state, &params, &incoming, &staging.path, restart).await
    }
    .await;
    staging.cleanup().await;
    result
}

async fn restore_verified_backup(
    state: &BackupContext,
    params: &PgConnectionParams<'_>,
    incoming: &VerifiedDump,
    staging: &Path,
    restart: &mut bool,
) -> AppResult<()> {
    state.check_shutdown()?;
    let mut point = RestorePoint::create(&backups_dir(&state.app)).await?;
    state.set_message("Entering restore maintenance window");
    state.app.db.close().await;
    // Until the first schema reset, a failed rollback dump only requires reopening the pool.
    *restart = true;
    state.set_message("Creating a pre-restore database rollback point");
    let rollback = create_database_dump(params, &point.database()).await?;

    // A large rollback dump can outlast a shutdown request. This is the
    // last safe place to stop before changing the live database.
    *restart = false;
    state.check_shutdown()?;
    let result = async {
        state.set_message("Restoring PostgreSQL database");
        run_database_restore(params, incoming).await?;
        state.set_message("Replacing configuration, artwork and managed subtitles");
        point
            .replace_directories(&state.app.config, &staging.join("data"))
            .await
    }
    .await;
    if let Err(error) = result {
        state.set_message("Restore failed. Rolling back files and database");
        let files = point.rollback_directories().await;
        let database = run_database_restore(params, &rollback).await;
        point.check_rollback(&error, files, database)?;
        *restart = true;
        return Err(error);
    }

    state.set_message("Invalidating shared caches");
    state.app.invalidate_all_caches().await.map_err(|_| {
        AppError::InternalError(format!(
            "Restore applied but Redis invalidation failed. Clear stale keys before restarting. Recovery files retained at {}",
            point.root.display()
        ))
    })?;
    *restart = true;
    info!(rollback = %point.root.display(), "Restored backup and retained previous files");
    Ok(())
}

pub fn backups_dir(app: &AppState) -> PathBuf {
    app.config.data_dir.join(BACKUP_DIR_NAME)
}

fn new_backup_name(prefix: &str) -> String {
    let stamp = Utc::now().format("%Y%m%dT%H%M%SZ");
    format!("{prefix}-{stamp}-{}.tar.gz", Uuid::new_v4())
}

pub fn new_upload_name() -> String {
    new_backup_name("uploaded")
}

pub fn backup_path(app: &AppState, name: &str) -> AppResult<PathBuf> {
    validate_backup_name(name)?;
    Ok(backups_dir(app).join(name))
}

pub fn validate_backup_name(name: &str) -> AppResult<()> {
    if !is_backup_name(name) {
        return Err(AppError::ValidationError("Invalid backup name".into()));
    }
    Ok(())
}

pub fn is_backup_name(name: &str) -> bool {
    name.ends_with(".tar.gz")
        && !name.is_empty()
        && name.len() <= 200
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
}

async fn run_command(command: &mut Command, tool: &str) -> AppResult<()> {
    command.stdin(Stdio::null()).kill_on_drop(true);
    let status = command
        .status()
        .await
        .map_err(|error| AppError::InternalError(format!("Cannot start {tool}: {error}")))?;
    if status.success() {
        Ok(())
    } else {
        Err(AppError::InternalError(format!(
            "{tool} exited with {status}"
        )))
    }
}

#[cfg(test)]
mod tests;
