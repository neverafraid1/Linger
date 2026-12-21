//! Administrator-only portable backup and recovery.
//!
//! A backup is a single `tar.gz` archive containing a PostgreSQL custom-format
//! logical dump plus Linger's configuration and durable artwork directories.
//! Media roots, STRM targets, transcoding work files, logs and Redis are never
//! copied.  Restore only accepts an archive made by this service, validates its
//! paths before extraction, and asks the hosting server to restart afterwards.

use std::path::{Component, Path, PathBuf};

use axum::{
    Json, Router,
    body::Body,
    extract::{Extension, Path as AxumPath, State},
    http::{HeaderValue, StatusCode, header},
    response::Response,
    routing::{get, post},
};
use chrono::Utc;
use flate2::read::GzDecoder;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use tokio::{io::AsyncWriteExt, process::Command};
use tokio_util::io::ReaderStream;
use tracing::{info, warn};
use uuid::Uuid;

use emby_core::error::{AppError, AppResult};

use crate::{
    middleware::auth::AuthenticatedUser,
    state::{ApiState, BackupStatus, ServerControl},
};

const BACKUP_FORMAT: &str = "linger-backup";
const BACKUP_VERSION: u32 = 1;
const BACKUP_DIR_NAME: &str = "backups";
const MAX_UPLOAD_BYTES: u64 = 100 * 1024 * 1024 * 1024;
const MAX_ARCHIVE_ENTRIES: usize = 1_000_000;
const MAX_UNCOMPRESSED_BACKUP_BYTES: u64 = 1_u64 << 40;
const MAX_MANIFEST_BYTES: u64 = 64 * 1024;

pub fn router() -> Router<ApiState> {
    Router::new()
        .route("/Linger/Backups", get(get_backups).post(start_backup))
        .route("/Linger/Backups/Upload", post(upload_backup))
        .route("/Linger/Backups/{name}", get(download_backup))
        .route("/Linger/Backups/{name}/Restore", post(start_restore))
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "PascalCase")]
struct BackupListResponse {
    status: BackupStatus,
    backups: Vec<BackupFile>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "PascalCase")]
struct BackupFile {
    name: String,
    size: u64,
    modified_at: Option<chrono::DateTime<Utc>>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "PascalCase")]
struct UploadedBackup {
    name: String,
    size: u64,
}

#[derive(Debug, Serialize, Deserialize)]
struct BackupManifest {
    format: String,
    version: u32,
    created_at: chrono::DateTime<Utc>,
}

#[derive(Clone)]
struct ReplacedDirectory {
    live: PathBuf,
    previous: Option<PathBuf>,
}

async fn get_backups(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
) -> AppResult<Json<BackupListResponse>> {
    require_admin(&auth)?;
    let backup_dir = backup_dir(&state);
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
    backups.sort_by(|left, right| right.modified_at.cmp(&left.modified_at));
    Ok(Json(BackupListResponse {
        status: backup_status_snapshot(&state),
        backups,
    }))
}

async fn start_backup(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
) -> AppResult<(StatusCode, Json<BackupStatus>)> {
    require_admin(&auth)?;
    let (response, guard) = begin_operation(&state, "backup", None, "Preparing full backup")?;
    tokio::spawn(run_backup(state, guard));
    Ok((StatusCode::ACCEPTED, Json(response)))
}

async fn upload_backup(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    body: Body,
) -> AppResult<(StatusCode, Json<UploadedBackup>)> {
    require_admin(&auth)?;
    let dir = backup_dir(&state);
    tokio::fs::create_dir_all(&dir).await?;
    let name = format!(
        "uploaded-{}-{}.tar.gz",
        Utc::now().format("%Y%m%dT%H%M%SZ"),
        Uuid::new_v4()
    );
    let final_path = dir.join(&name);
    let temporary_path = dir.join(format!(".{name}.part"));
    let mut file = tokio::fs::File::create(&temporary_path).await?;
    let mut stream = body.into_data_stream();
    let mut size = 0_u64;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|error| {
            AppError::ValidationError(format!("Cannot receive backup upload: {error}"))
        })?;
        size = size.saturating_add(chunk.len() as u64);
        if size > MAX_UPLOAD_BYTES {
            let _ = tokio::fs::remove_file(&temporary_path).await;
            return Err(AppError::ValidationError(
                "Backup upload exceeds the 100 GiB limit".into(),
            ));
        }
        file.write_all(&chunk).await?;
    }
    file.flush().await?;
    drop(file);
    if let Err(error) = validate_archive(&temporary_path).await {
        let _ = tokio::fs::remove_file(&temporary_path).await;
        return Err(error);
    }
    tokio::fs::rename(&temporary_path, &final_path).await?;
    Ok((StatusCode::CREATED, Json(UploadedBackup { name, size })))
}

async fn download_backup(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    AxumPath(name): AxumPath<String>,
) -> AppResult<Response> {
    require_admin(&auth)?;
    let path = backup_path(&state, &name)?;
    let file = tokio::fs::File::open(&path)
        .await
        .map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => AppError::NotFound("Backup not found".into()),
            _ => AppError::IoError(error),
        })?;
    let size = file.metadata().await?.len();
    let mut response = Response::new(Body::from_stream(ReaderStream::new(file)));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/gzip"),
    );
    let disposition = HeaderValue::from_str(&format!("attachment; filename=\"{name}\""))
        .map_err(|_| AppError::ValidationError("Invalid backup name".into()))?;
    response
        .headers_mut()
        .insert(header::CONTENT_DISPOSITION, disposition);
    response.headers_mut().insert(
        header::CONTENT_LENGTH,
        HeaderValue::from_str(&size.to_string())
            .map_err(|_| AppError::InternalError("Invalid backup size".into()))?,
    );
    Ok(response)
}

async fn start_restore(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    AxumPath(name): AxumPath<String>,
) -> AppResult<(StatusCode, Json<BackupStatus>)> {
    require_admin(&auth)?;
    let archive = backup_path(&state, &name)?;
    tokio::fs::metadata(&archive)
        .await
        .map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => AppError::NotFound("Backup not found".into()),
            _ => AppError::IoError(error),
        })?;
    let (response, guard) = begin_operation(
        &state,
        "restore",
        Some(name.clone()),
        "Validating backup before restore",
    )?;
    tokio::spawn(run_restore(state, name, guard));
    Ok((StatusCode::ACCEPTED, Json(response)))
}

fn require_admin(auth: &AuthenticatedUser) -> AppResult<()> {
    if auth.is_admin {
        Ok(())
    } else {
        Err(AppError::Forbidden("Admin access required".into()))
    }
}

/// Ensures an aborted or panicking backup/restore worker never leaves
/// `backup_operation.running == true` forever.
struct BackupOperationGuard {
    state: ApiState,
    finished: bool,
}

impl BackupOperationGuard {
    fn finish(mut self, result: AppResult<()>, success_message: &str) {
        self.finished = true;
        let mut status = self
            .state
            .backup_operation
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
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
            let mut status = self
                .state
                .backup_operation
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            status.running = false;
            status.completed_at = Some(Utc::now());
            status.message = Some("Backup operation terminated unexpectedly".into());
            warn!("Backup operation exited without finishing cleanly");
        }
    }
}

fn backup_status_snapshot(state: &ApiState) -> BackupStatus {
    state
        .backup_operation
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

fn begin_operation(
    state: &ApiState,
    operation: &str,
    backup_name: Option<String>,
    message: &str,
) -> AppResult<(BackupStatus, BackupOperationGuard)> {
    let mut status = state
        .backup_operation
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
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
        BackupOperationGuard {
            state: state.clone(),
            finished: false,
        },
    ))
}

async fn run_backup(state: ApiState, guard: BackupOperationGuard) {
    let result = create_backup(&state).await;
    guard.finish(result, "Backup completed");
}

async fn create_backup(state: &ApiState) -> AppResult<()> {
    let backups = backup_dir(state);
    tokio::fs::create_dir_all(&backups).await?;
    let stamp = Utc::now().format("%Y%m%dT%H%M%SZ");
    let name = format!("linger-{stamp}-{}.tar.gz", Uuid::new_v4());
    let archive = backups.join(&name);
    // A backup must never appear in the download list until tar has written
    // its final trailer. Keep the partially compressed archive hidden and
    // publish it with one rename on the same volume.
    let temporary_archive = backups.join(format!(".{name}.part"));
    let staging = backups.join(format!(".backup-{}", Uuid::new_v4()));
    let result = async {
        tokio::fs::create_dir_all(staging.join("data")).await?;
        set_message(state, "Creating PostgreSQL logical dump").await;
        run_database_dump(
            &state.inner.config.database_url,
            &staging.join("database.dump"),
        )
        .await?;

        set_message(state, "Copying configuration and durable artwork").await;
        copy_if_directory(&state.inner.config.config_dir, &staging.join("data/config")).await?;
        copy_if_directory(&state.inner.config.cache_dir, &staging.join("data/cache")).await?;
        copy_if_directory(
            &state.inner.config.data_dir.join("images"),
            &staging.join("data/images"),
        )
        .await?;
        let manifest = BackupManifest {
            format: BACKUP_FORMAT.into(),
            version: BACKUP_VERSION,
            created_at: Utc::now(),
        };
        tokio::fs::write(
            staging.join("manifest.json"),
            serde_json::to_vec_pretty(&manifest).map_err(|error| {
                AppError::InternalError(format!("Cannot encode backup manifest: {error}"))
            })?,
        )
        .await?;

        set_message(state, "Compressing backup archive").await;
        run_tar_create(&staging, &temporary_archive).await?;
        tokio::fs::rename(&temporary_archive, &archive).await?;
        Ok(())
    }
    .await;
    let _ = tokio::fs::remove_dir_all(&staging).await;
    if result.is_ok() {
        state
            .backup_operation
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .backup_name = Some(name.clone());
        info!(backup = %name, "Created Linger backup");
    } else {
        let _ = tokio::fs::remove_file(&archive).await;
        let _ = tokio::fs::remove_file(&temporary_archive).await;
    }
    result
}

async fn run_restore(state: ApiState, name: String, guard: BackupOperationGuard) {
    let mut database_pool_closed = false;
    let result = restore_backup(&state, &name, &mut database_pool_closed).await;
    let restored = result.is_ok();
    guard.finish(
        result,
        if restored {
            "Restore completed; server is restarting"
        } else {
            "Restore failed"
        },
    );
    // Once the pool has been closed the process must never resume normal API
    // work, even when restoration failed and the pre-restore database was put
    // back. A fresh process is the only coherent state boundary.
    if database_pool_closed && !state.request_server_control(ServerControl::Restart) {
        state
            .backup_operation
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .message = Some("Restore finished; restart the server before serving requests".into());
    }
}

async fn restore_backup(
    state: &ApiState,
    name: &str,
    database_pool_closed: &mut bool,
) -> AppResult<()> {
    let archive = backup_path(state, name)?;
    set_message(state, "Validating backup archive").await;
    validate_archive(&archive).await?;
    let backups = backup_dir(state);
    let staging = backups.join(format!(".restore-{}", Uuid::new_v4()));
    let result = async {
        tokio::fs::create_dir_all(&staging).await?;
        extract_archive(&archive, &staging).await?;
        validate_extracted_backup(&staging).await?;
        set_message(state, "Creating a pre-restore database rollback point").await;
        let rollback_database = staging.join("database-before-restore.dump");
        run_database_dump(&state.inner.config.database_url, &rollback_database).await?;

        // Stop new SQL work and wait for checked-out connections before
        // replacing the schema. pg_restore uses one transaction, so clients
        // can never observe a half-restored database.
        set_message(state, "Entering restore maintenance window").await;
        *database_pool_closed = true;
        state.db.close().await;
        set_message(state, "Restoring PostgreSQL database").await;
        run_database_restore(
            &state.inner.config.database_url,
            &staging.join("database.dump"),
        )
        .await?;
        set_message(state, "Replacing configuration and durable artwork").await;
        if let Err(filesystem_error) =
            replace_persistent_directories(state, &staging.join("data")).await
        {
            set_message(state, "File replacement failed; rolling back the database").await;
            if let Err(database_error) = run_database_restore(
                &state.inner.config.database_url,
                &rollback_database,
            )
            .await
            {
                return Err(AppError::InternalError(format!(
                    "Persistent data replacement failed ({filesystem_error}); database rollback also failed ({database_error})"
                )));
            }
            return Err(filesystem_error);
        }
        Ok(())
    }
    .await;
    let _ = tokio::fs::remove_dir_all(&staging).await;
    result
}

async fn set_message(state: &ApiState, message: &str) {
    state
        .backup_operation
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .message = Some(message.into());
}

fn backup_dir(state: &ApiState) -> PathBuf {
    state.inner.config.data_dir.join(BACKUP_DIR_NAME)
}

fn backup_path(state: &ApiState, name: &str) -> AppResult<PathBuf> {
    if !is_backup_name(name) {
        return Err(AppError::ValidationError("Invalid backup name".into()));
    }
    Ok(backup_dir(state).join(name))
}

fn is_backup_name(name: &str) -> bool {
    name.ends_with(".tar.gz")
        && !name.is_empty()
        && name.len() <= 200
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
}

async fn run_database_dump(database_url: &str, output: &Path) -> AppResult<()> {
    run_command(
        Command::new("pg_dump")
            .arg("--format=custom")
            .arg("--no-owner")
            .arg("--no-privileges")
            .arg("--file")
            .arg(output)
            .arg("--dbname")
            .arg(database_url),
        "pg_dump",
    )
    .await
}

async fn run_database_restore(database_url: &str, input: &Path) -> AppResult<()> {
    run_command(
        Command::new("pg_restore")
            .arg("--clean")
            .arg("--if-exists")
            .arg("--no-owner")
            .arg("--no-privileges")
            .arg("--exit-on-error")
            .arg("--single-transaction")
            .arg("--dbname")
            .arg(database_url)
            .arg(input),
        "pg_restore",
    )
    .await
}

async fn run_tar_create(staging: &Path, archive: &Path) -> AppResult<()> {
    run_command(
        Command::new("tar")
            .arg("--create")
            .arg("--gzip")
            .arg("--file")
            .arg(archive)
            .arg("--directory")
            .arg(staging)
            .arg("manifest.json")
            .arg("database.dump")
            .arg("data"),
        "tar",
    )
    .await
}

async fn extract_archive(archive: &Path, target: &Path) -> AppResult<()> {
    run_command(
        Command::new("tar")
            .arg("--extract")
            .arg("--gzip")
            .arg("--file")
            .arg(archive)
            .arg("--directory")
            .arg(target)
            .arg("--no-same-owner")
            .arg("--no-same-permissions"),
        "tar",
    )
    .await
}

async fn run_command(command: &mut Command, tool: &str) -> AppResult<()> {
    command
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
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

async fn validate_archive(archive: &Path) -> AppResult<()> {
    let archive = archive.to_owned();
    tokio::task::spawn_blocking(move || inspect_archive(&archive))
        .await
        .map_err(|error| {
            AppError::InternalError(format!("Backup archive inspection stopped: {error}"))
        })?
}

/// Inspect structured tar headers rather than parsing `tar --verbose` output.
/// That output cannot safely distinguish spaces in a file name from owner and
/// timestamp columns. Bounds protect the persistent volume from compressed
/// bombs before the archive is extracted.
fn inspect_archive(archive_path: &Path) -> AppResult<()> {
    let file = std::fs::File::open(archive_path).map_err(|error| {
        AppError::ValidationError(format!("Cannot inspect backup archive: {error}"))
    })?;
    let decoder = GzDecoder::new(file);
    let mut archive = tar::Archive::new(decoder);
    let mut manifest = false;
    let mut database = false;
    let mut entry_count = 0_usize;
    let mut uncompressed_bytes = 0_u64;
    let entries = archive.entries().map_err(|error| {
        AppError::ValidationError(format!("Backup is not a readable tar.gz archive: {error}"))
    })?;
    for entry in entries {
        let entry = entry.map_err(|error| {
            AppError::ValidationError(format!("Backup archive entry is invalid: {error}"))
        })?;
        entry_count += 1;
        if entry_count > MAX_ARCHIVE_ENTRIES {
            return Err(AppError::ValidationError(
                "Backup archive contains too many entries".into(),
            ));
        }
        let entry_type = entry.header().entry_type();
        if !(entry_type.is_file() || entry_type.is_dir()) {
            return Err(AppError::ValidationError(
                "Backup archives may contain only regular files and directories".into(),
            ));
        }
        if entry_type.is_file() {
            uncompressed_bytes = uncompressed_bytes
                .checked_add(entry.size())
                .ok_or_else(|| {
                    AppError::ValidationError("Backup archive uncompressed size overflows".into())
                })?;
            if uncompressed_bytes > MAX_UNCOMPRESSED_BACKUP_BYTES {
                return Err(AppError::ValidationError(
                    "Backup archive uncompressed size exceeds the 1 TiB limit".into(),
                ));
            }
        }
        let path = entry.path().map_err(|error| {
            AppError::ValidationError(format!("Backup archive path is invalid: {error}"))
        })?;
        let path = path.to_str().ok_or_else(|| {
            AppError::ValidationError("Backup archive contains non-UTF-8 file names".into())
        })?;
        validate_archive_entry(path)?;
        if path == "manifest.json" {
            if manifest {
                return Err(AppError::ValidationError(
                    "Backup archive contains duplicate manifest.json entries".into(),
                ));
            }
            if entry.size() > MAX_MANIFEST_BYTES {
                return Err(AppError::ValidationError(
                    "Backup manifest exceeds the 64 KiB limit".into(),
                ));
            }
            manifest = true;
        }
        if path == "database.dump" {
            if database {
                return Err(AppError::ValidationError(
                    "Backup archive contains duplicate database.dump entries".into(),
                ));
            }
            database = true;
        }
    }
    if manifest && database {
        Ok(())
    } else {
        Err(AppError::ValidationError(
            "Backup archive is missing manifest.json or database.dump".into(),
        ))
    }
}

fn validate_archive_entry(value: &str) -> AppResult<()> {
    let path = Path::new(value.trim_end_matches('/'));
    if value.is_empty()
        || path.is_absolute()
        || path
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
    {
        return Err(AppError::ValidationError(
            "Backup archive contains an unsafe path".into(),
        ));
    }
    let first = path.components().next().and_then(|part| match part {
        Component::Normal(value) => value.to_str(),
        _ => None,
    });
    if !matches!(first, Some("manifest.json" | "database.dump" | "data")) {
        return Err(AppError::ValidationError(
            "Backup archive contains an unsupported path".into(),
        ));
    }
    if first == Some("data") {
        let mut components = path.components();
        let _ = components.next();
        if let Some(Component::Normal(directory)) = components.next()
            && !matches!(directory.to_str(), Some("config" | "cache" | "images"))
        {
            return Err(AppError::ValidationError(
                "Backup archive contains an unsupported persistent directory".into(),
            ));
        }
    }
    Ok(())
}

async fn validate_extracted_backup(staging: &Path) -> AppResult<()> {
    let manifest_path = staging.join("manifest.json");
    let manifest_metadata = tokio::fs::metadata(&manifest_path)
        .await
        .map_err(|_| AppError::ValidationError("Backup manifest is missing".into()))?;
    if !manifest_metadata.is_file() || manifest_metadata.len() > MAX_MANIFEST_BYTES {
        return Err(AppError::ValidationError(
            "Backup manifest is invalid or too large".into(),
        ));
    }
    let manifest_bytes = tokio::fs::read(&manifest_path)
        .await
        .map_err(|_| AppError::ValidationError("Backup manifest is missing".into()))?;
    let manifest: BackupManifest = serde_json::from_slice(&manifest_bytes)
        .map_err(|_| AppError::ValidationError("Backup manifest is invalid".into()))?;
    if manifest.format != BACKUP_FORMAT || manifest.version != BACKUP_VERSION {
        return Err(AppError::ValidationError(
            "Backup format or version is unsupported".into(),
        ));
    }
    let database = tokio::fs::metadata(staging.join("database.dump"))
        .await
        .map_err(|_| AppError::ValidationError("Database dump is missing".into()))?;
    if !database.is_file() {
        return Err(AppError::ValidationError("Database dump is invalid".into()));
    }
    ensure_no_symlinks(staging).await
}

async fn ensure_no_symlinks(root: &Path) -> AppResult<()> {
    let mut pending = vec![root.to_owned()];
    while let Some(directory) = pending.pop() {
        let mut entries = tokio::fs::read_dir(&directory).await?;
        while let Some(entry) = entries.next_entry().await? {
            let kind = entry.file_type().await?;
            if kind.is_symlink() {
                return Err(AppError::ValidationError(
                    "Backup archive contains symbolic links".into(),
                ));
            }
            if kind.is_dir() {
                pending.push(entry.path());
            } else if !kind.is_file() {
                return Err(AppError::ValidationError(
                    "Backup archive contains unsupported file types".into(),
                ));
            }
        }
    }
    Ok(())
}

async fn copy_if_directory(source: &Path, destination: &Path) -> AppResult<()> {
    match tokio::fs::symlink_metadata(source).await {
        Ok(metadata) if metadata.is_dir() => copy_directory(source, destination).await,
        Ok(_) => Err(AppError::ValidationError(format!(
            "Persistent path {} must be a directory",
            source.display()
        ))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(AppError::IoError(error)),
    }
}

async fn copy_directory(source: &Path, destination: &Path) -> AppResult<()> {
    let mut pending = vec![(source.to_owned(), destination.to_owned())];
    while let Some((from, to)) = pending.pop() {
        tokio::fs::create_dir_all(&to).await?;
        let mut entries = tokio::fs::read_dir(&from).await?;
        while let Some(entry) = entries.next_entry().await? {
            let kind = entry.file_type().await?;
            let destination = to.join(entry.file_name());
            if kind.is_dir() {
                pending.push((entry.path(), destination));
            } else if kind.is_file() {
                tokio::fs::copy(entry.path(), destination).await?;
            } else if kind.is_symlink() {
                warn!(path = %entry.path().display(), "Skipping symbolic link in persistent backup data");
            }
        }
    }
    Ok(())
}

async fn replace_persistent_directories(state: &ApiState, restored_data: &Path) -> AppResult<()> {
    let rollback = backup_dir(state).join(format!(".pre-restore-{}", Uuid::new_v4()));
    tokio::fs::create_dir_all(&rollback).await?;
    let mut replaced = Vec::<ReplacedDirectory>::new();
    for (live, name) in [
        (&state.inner.config.config_dir, "config"),
        (&state.inner.config.cache_dir, "cache"),
        (&state.inner.config.data_dir.join("images"), "images"),
    ] {
        let restored = restored_data.join(name);
        if !tokio::fs::try_exists(&restored).await? {
            tokio::fs::create_dir_all(&restored).await?;
        }
        let previous = if tokio::fs::try_exists(live).await? {
            let previous = rollback.join(name);
            tokio::fs::rename(live, &previous).await?;
            Some(previous)
        } else {
            None
        };
        if let Err(error) = tokio::fs::rename(&restored, live).await {
            if let Some(previous) = previous.as_ref()
                && let Err(rollback_error) = tokio::fs::rename(previous, live).await
            {
                warn!(
                    path = %live.display(),
                    %rollback_error,
                    "Cannot immediately restore persistent directory after replacement failure"
                );
            }
            rollback_replaced_directories(&replaced).await;
            return Err(AppError::IoError(std::io::Error::new(
                error.kind(),
                format!(
                    "Cannot replace persistent directory {}: {error}",
                    live.display()
                ),
            )));
        }
        replaced.push(ReplacedDirectory {
            live: live.to_path_buf(),
            previous,
        });
    }
    info!(rollback = %rollback.display(), "Replaced persistent data from Linger backup; previous files retained for recovery");
    Ok(())
}

async fn rollback_replaced_directories(replaced: &[ReplacedDirectory]) {
    for directory in replaced.iter().rev() {
        if let Err(error) = tokio::fs::remove_dir_all(&directory.live).await
            && error.kind() != std::io::ErrorKind::NotFound
        {
            warn!(path = %directory.live.display(), %error, "Cannot remove partially restored directory");
            continue;
        }
        if let Some(previous) = directory.previous.as_ref()
            && let Err(error) = tokio::fs::rename(previous, &directory.live).await
        {
            warn!(path = %directory.live.display(), %error, "Cannot roll back persistent directory");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archive_names_are_restricted_to_safe_base_names() {
        assert!(is_backup_name("linger-20260809.tar.gz"));
        assert!(!is_backup_name("../database.tar.gz"));
        assert!(!is_backup_name("backup.zip"));
    }

    #[test]
    fn archive_paths_reject_traversal_and_unexpected_roots() {
        assert!(validate_archive_entry("data/cache/image.jpg").is_ok());
        assert!(validate_archive_entry("../database.dump").is_err());
        assert!(validate_archive_entry("media/movie.mkv").is_err());
        assert!(validate_archive_entry("data/transcodes/segment.ts").is_err());
    }

    #[test]
    fn archive_validation_handles_spaces_without_relaxing_entry_types() {
        let directory = tempfile::tempdir().unwrap();
        let archive_path = directory.path().join("backup.tar.gz");
        let file = std::fs::File::create(&archive_path).unwrap();
        let encoder = flate2::write::GzEncoder::new(file, flate2::Compression::default());
        let mut archive = tar::Builder::new(encoder);
        for (path, bytes) in [
            ("manifest.json", b"{}".as_slice()),
            ("database.dump", b"dump".as_slice()),
            ("data/cache/poster with space.jpg", b"image".as_slice()),
        ] {
            let mut header = tar::Header::new_gnu();
            header.set_size(bytes.len() as u64);
            header.set_mode(0o600);
            header.set_cksum();
            archive.append_data(&mut header, path, bytes).unwrap();
        }
        let encoder = archive.into_inner().unwrap();
        encoder.finish().unwrap();

        let result = inspect_archive(&archive_path);
        assert!(result.is_ok(), "{result:?}");
    }
}
