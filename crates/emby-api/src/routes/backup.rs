//! Administrator-only portable backup and recovery.
//!
//! A backup is a single `tar.gz` archive containing a PostgreSQL custom-format
//! logical dump plus Linlang's configuration and durable artwork directories.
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
use flate2::read::MultiGzDecoder;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use tokio::{io::AsyncWriteExt, process::Command};
use tokio_util::io::ReaderStream;
use tracing::{info, warn};
use uuid::Uuid;

use emby_core::error::{AppError, AppResult};

use crate::{
    media_io::TempFileGuard,
    middleware::auth::AuthenticatedUser,
    state::{ApiState, BackupStatus, ServerControl},
};

const BACKUP_FORMAT: &str = "linlang-backup";
const BACKUP_VERSION: u32 = 1;
const BACKUP_DIR_NAME: &str = "backups";
const MAX_UPLOAD_BYTES: u64 = 100 * 1024 * 1024 * 1024;
const MAX_ARCHIVE_ENTRIES: usize = 1_000_000;
const MAX_UNCOMPRESSED_BACKUP_BYTES: u64 = 1_u64 << 40;
const MAX_MANIFEST_BYTES: u64 = 64 * 1024;

pub fn router() -> Router<ApiState> {
    Router::new()
        .route("/Linlang/Backups", get(get_backups).post(start_backup))
        .route("/Linlang/Backups/Upload", post(upload_backup))
        .route("/Linlang/Backups/{name}", get(download_backup))
        .route("/Linlang/Backups/{name}/Restore", post(start_restore))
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

struct RestorePoint {
    root: PathBuf,
    directories: Vec<ReplacedDirectory>,
}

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
    let mut temp_guard = TempFileGuard::new(temporary_path.clone());
    let mut file = tokio::fs::File::create(&temporary_path).await?;
    let mut stream = body.into_data_stream();
    let mut size = 0_u64;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|error| {
            AppError::ValidationError(format!("Cannot receive backup upload: {error}"))
        })?;
        size = size.saturating_add(chunk.len() as u64);
        if size > MAX_UPLOAD_BYTES {
            return Err(AppError::ValidationError(
                "Backup upload exceeds the 100 GiB limit".into(),
            ));
        }
        file.write_all(&chunk).await?;
    }
    file.flush().await?;
    drop(file);
    validate_archive(&temporary_path).await?;
    tokio::fs::rename(&temporary_path, &final_path).await?;
    temp_guard.disarm();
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
    let mut response = Response::new(Body::from_stream(ReaderStream::with_capacity(
        file,
        crate::media_io::MEDIA_STREAM_BUFFER_BYTES,
    )));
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
    let name = format!("linlang-{stamp}-{}.tar.gz", Uuid::new_v4());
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
        info!(backup = %name, "Created Linlang backup");
    } else {
        let _ = tokio::fs::remove_file(&archive).await;
        let _ = tokio::fs::remove_file(&temporary_archive).await;
    }
    result
}

async fn run_restore(state: ApiState, name: String, guard: BackupOperationGuard) {
    let mut restart = false;
    let result = restore_backup(&state, &name, &mut restart).await;
    let success = if state.can_control_server() {
        "Restore completed. Server is restarting"
    } else {
        "Restore completed. Restart the server before serving requests"
    };
    guard.finish(result, success);
    if restart {
        state.request_server_control(ServerControl::Restart);
    }
}

async fn restore_backup(state: &ApiState, name: &str, restart: &mut bool) -> AppResult<()> {
    let archive = backup_path(state, name)?;
    set_message(state, "Validating backup archive").await;
    validate_archive(&archive).await?;
    let backups = backup_dir(state);
    let staging = backups.join(format!(".restore-{}", Uuid::new_v4()));
    let result = async {
        tokio::fs::create_dir(&staging).await?;
        extract_archive(&archive, &staging).await?;
        validate_extracted_backup(&staging).await?;
        let mut point = RestorePoint::create(&backups).await?;
        let config = &state.inner.config;
        let images = config.data_dir.join("images");
        let entries: [(&Path, &str); 3] = [
            (&config.config_dir, "config"),
            (&config.cache_dir, "cache"),
            (&images, "images"),
        ];

        // Pre-validate the extracted dump's table of contents while the DB pool
        // is still open, so corrupt dumps fail cleanly without stranding the
        // server in a closed-pool state.
        set_message(state, "Verifying PostgreSQL backup dump").await;
        verify_database_dump(&staging.join("database.dump")).await?;

        // Drain all writers before taking the rollback dump. If pg_restore
        // fails after resetting the public schema, we automatically restore
        // the freshly taken rollback dump so the previous database survives.
        set_message(state, "Entering restore maintenance window").await;
        state.db.close().await;
        *restart = true;
        set_message(state, "Creating a pre-restore database rollback point").await;
        run_database_dump(&config.database_url, &point.database()).await?;
        set_message(state, "Restoring PostgreSQL database").await;
        if let Err(error) =
            run_database_restore(&config.database_url, &staging.join("database.dump")).await
        {
            set_message(state, "Database restore failed. Rolling back database").await;
            let rollback = run_database_restore(&config.database_url, &point.database()).await;
            if let Err(rb_error) = rollback {
                *restart = false;
                return Err(AppError::InternalError(format!(
                    "{error}. Database rollback also failed: {rb_error}. Recovery files retained at {}",
                    point.root.display()
                )));
            }
            return Err(error);
        }

        // Keep the pool closed and require intervention unless the filesystem,
        // database and shared cache are known to be consistent.
        *restart = false;
        set_message(state, "Replacing configuration and durable artwork").await;
        if let Err(error) = point
            .replace_directories(&entries, &staging.join("data"))
            .await
        {
            set_message(state, "File replacement failed. Rolling back files and database").await;
            let files = point.rollback_directories().await;
            let database = run_database_restore(&config.database_url, &point.database()).await;
            point.check_rollback(&error, files, database)?;
            *restart = true;
            return Err(error);
        }

        set_message(state, "Invalidating shared caches").await;
        state.invalidate_all_caches().await.map_err(|_| {
            AppError::InternalError(format!(
                "Restore applied but Redis invalidation failed. Clear stale keys before restarting. Recovery files retained at {}",
                point.root.display()
            ))
        })?;
        *restart = true;
        info!(rollback = %point.root.display(), "Restored backup and retained previous files");
        Ok(())
    }
    .await;
    if let Err(error) = tokio::fs::remove_dir_all(&staging).await {
        warn!(path = %staging.display(), %error, "Cannot remove restore staging directory");
    }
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

/// Build `PG*` environment variables from a PostgreSQL connection URL so
/// passwords are NEVER passed on the OS command line (visible via `/proc/*/cmdline`).
fn pg_connection_env(database_url: &str) -> AppResult<Vec<(String, String)>> {
    let parsed = reqwest::Url::parse(database_url).map_err(|error| {
        AppError::InternalError(format!("Invalid PostgreSQL database URL: {error}"))
    })?;
    if !matches!(parsed.scheme(), "postgres" | "postgresql") {
        return Err(AppError::InternalError(
            "Unsupported PostgreSQL database URL scheme".into(),
        ));
    }
    let mut env = Vec::new();
    if let Some(host) = parsed.host_str() {
        let host = urlencoding::decode(host)
            .map(|v| v.into_owned())
            .unwrap_or_else(|_| host.to_string());
        if !host.is_empty() {
            env.push(("PGHOST".into(), host));
        }
    }
    if let Some(port) = parsed.port() {
        env.push(("PGPORT".into(), port.to_string()));
    }
    if !parsed.username().is_empty() {
        let user = urlencoding::decode(parsed.username())
            .map(|v| v.into_owned())
            .unwrap_or_else(|_| parsed.username().to_string());
        env.push(("PGUSER".into(), user));
    }
    if let Some(password) = parsed.password() {
        let password = urlencoding::decode(password)
            .map(|v| v.into_owned())
            .unwrap_or_else(|_| password.to_string());
        env.push(("PGPASSWORD".into(), password));
    }
    let db_name = parsed.path().trim_start_matches('/');
    if !db_name.is_empty() {
        let db_name = urlencoding::decode(db_name)
            .map(|v| v.into_owned())
            .unwrap_or_else(|_| db_name.to_string());
        env.push(("PGDATABASE".into(), db_name));
    }
    for (key, value) in parsed.query_pairs() {
        match key.as_ref() {
            "sslmode" => env.push(("PGSSLMODE".into(), value.into_owned())),
            "host" => env.push(("PGHOST".into(), value.into_owned())),
            "port" => env.push(("PGPORT".into(), value.into_owned())),
            "user" => env.push(("PGUSER".into(), value.into_owned())),
            "password" => env.push(("PGPASSWORD".into(), value.into_owned())),
            "dbname" => env.push(("PGDATABASE".into(), value.into_owned())),
            _ => {}
        }
    }
    Ok(env)
}

fn configure_pg_command<'a>(
    command: &'a mut Command,
    database_url: &str,
) -> AppResult<&'a mut Command> {
    let env = pg_connection_env(database_url)?;
    for (key, value) in env {
        command.env(key, value);
    }
    Ok(command)
}

async fn verify_database_dump(input: &Path) -> AppResult<()> {
    run_command(
        Command::new("pg_restore").arg("--list").arg(input),
        "pg_restore --list",
    )
    .await
    .map_err(|error| AppError::ValidationError(format!("Backup database dump is invalid: {error}")))
}

async fn run_database_dump(database_url: &str, output: &Path) -> AppResult<()> {
    let mut command = Command::new("pg_dump");
    command
        .arg("--format=custom")
        .arg("--no-owner")
        .arg("--no-privileges")
        .arg("--file")
        .arg(output);
    configure_pg_command(&mut command, database_url)?;
    run_command(&mut command, "pg_dump").await
}

async fn run_database_restore(database_url: &str, input: &Path) -> AppResult<()> {
    // Reset the `public` schema before restoring so cross-version dumps (e.g.
    // an older backup loaded onto a DB with newer FK-dependent tables) never
    // fail on non-cascading `DROP TABLE` statements.
    emby_db::pool::reset_public_schema(database_url)
        .await
        .map_err(|error| {
            AppError::InternalError(format!(
                "Cannot reset database schema before restore: {error}"
            ))
        })?;
    let mut command = Command::new("pg_restore");
    command
        .arg("--no-owner")
        .arg("--no-privileges")
        .arg("--exit-on-error")
        .arg("--single-transaction")
        .arg(input);
    configure_pg_command(&mut command, database_url)?;
    run_command(&mut command, "pg_restore").await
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

/// Extract a backup archive in-process using the exact same `MultiGzDecoder` +
/// `tar::Archive` parser and entry/size validator as `inspect_archive`,
/// eliminating any parser differential or TOCTOU gap with an external `tar` CLI.
async fn extract_archive(archive: &Path, target: &Path) -> AppResult<()> {
    let archive = archive.to_owned();
    let target = target.to_owned();
    tokio::task::spawn_blocking(move || extract_archive_verified(&archive, &target))
        .await
        .map_err(|error| {
            AppError::InternalError(format!("Backup archive extraction stopped: {error}"))
        })?
}

fn extract_archive_verified(archive_path: &Path, target: &Path) -> AppResult<()> {
    use std::io::Read;

    let file = std::fs::File::open(archive_path).map_err(|error| {
        AppError::ValidationError(format!("Cannot open backup archive: {error}"))
    })?;
    let decoder = MultiGzDecoder::new(file);
    let mut archive = tar::Archive::new(decoder);
    let mut manifest = false;
    let mut database = false;
    let mut entry_count = 0_usize;
    let mut uncompressed_bytes = 0_u64;
    let entries = archive.entries().map_err(|error| {
        AppError::ValidationError(format!("Backup is not a readable tar.gz archive: {error}"))
    })?;
    for entry in entries {
        let mut entry = entry.map_err(|error| {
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
        let path = entry.path().map_err(|error| {
            AppError::ValidationError(format!("Backup archive path is invalid: {error}"))
        })?;
        let path_str = path
            .to_str()
            .ok_or_else(|| {
                AppError::ValidationError("Backup archive contains non-UTF-8 file names".into())
            })?
            .to_owned();
        validate_archive_entry(&path_str)?;
        let entry_path = Path::new(&path_str);
        if entry_path.starts_with("data") {
            if entry_path.components().count() <= 2 && !entry_type.is_dir() {
                return Err(AppError::ValidationError(format!(
                    "Persistent path {path_str} must be a directory"
                )));
            }
        } else if !entry_type.is_file() || entry_path.components().count() != 1 {
            return Err(AppError::ValidationError(format!(
                "Invalid backup entry {path_str}"
            )));
        }
        if path_str == "manifest.json" {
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
        if path_str == "database.dump" {
            if database {
                return Err(AppError::ValidationError(
                    "Backup archive contains duplicate database.dump entries".into(),
                ));
            }
            database = true;
        }

        let dest = target.join(entry_path);
        if entry_type.is_dir() {
            std::fs::create_dir_all(&dest)?;
        } else {
            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let remaining = MAX_UNCOMPRESSED_BACKUP_BYTES.saturating_sub(uncompressed_bytes);
            let mut limited = (&mut entry).take(remaining.saturating_add(1));
            let mut out = std::fs::File::create(&dest)?;
            let copied = std::io::copy(&mut limited, &mut out)?;
            uncompressed_bytes = uncompressed_bytes.checked_add(copied).ok_or_else(|| {
                AppError::ValidationError("Backup archive uncompressed size overflows".into())
            })?;
            if uncompressed_bytes > MAX_UNCOMPRESSED_BACKUP_BYTES {
                return Err(AppError::ValidationError(
                    "Backup archive uncompressed size exceeds the 1 TiB limit".into(),
                ));
            }
        }
    }
    if manifest && database {
        ensure_no_trailing_archive_data(archive.into_inner())?;
        Ok(())
    } else {
        Err(AppError::ValidationError(
            "Backup archive is missing manifest.json or database.dump".into(),
        ))
    }
}

/// After `tar::Archive::entries()` stops at the first tar EOF zero-block pair,
/// drain the remaining decompressed gzip stream (across any concatenated gzip
/// members) and reject non-zero trailing payload or stream errors so smuggled
/// second-member tar archives are always caught.
fn ensure_no_trailing_archive_data<R: std::io::Read>(mut reader: R) -> AppResult<()> {
    let mut buf = [0u8; 8192];
    let mut trailing_zero_bytes = 0_u64;
    loop {
        let n = reader.read(&mut buf).map_err(|error| {
            AppError::ValidationError(format!("Backup archive has corrupt trailing data: {error}"))
        })?;
        if n == 0 {
            return Ok(());
        }
        if buf[..n].iter().any(|&b| b != 0) {
            return Err(AppError::ValidationError(
                "Backup archive contains unexpected trailing data after tar EOF".into(),
            ));
        }
        trailing_zero_bytes = trailing_zero_bytes.saturating_add(n as u64);
        if trailing_zero_bytes > 1024 * 1024 {
            return Err(AppError::ValidationError(
                "Backup archive contains excessive trailing padding".into(),
            ));
        }
    }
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
    let decoder = MultiGzDecoder::new(file);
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
        let entry_path = Path::new(path);
        if entry_path.starts_with("data") {
            if entry_path.components().count() <= 2 && !entry_type.is_dir() {
                return Err(AppError::ValidationError(format!(
                    "Persistent path {path} must be a directory"
                )));
            }
        } else if !entry_type.is_file() || entry_path.components().count() != 1 {
            return Err(AppError::ValidationError(format!(
                "Invalid backup entry {path}"
            )));
        }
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
        ensure_no_trailing_archive_data(archive.into_inner())?;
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
    if !database.is_file() || database.len() == 0 {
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
    if directory_exists(source).await? {
        copy_directory(source, destination).await?;
    }
    Ok(())
}

async fn copy_directory(source: &Path, destination: &Path) -> std::io::Result<()> {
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
            } else {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!(
                        "Cannot snapshot unsupported file {}",
                        entry.path().display()
                    ),
                ));
            }
        }
    }
    Ok(())
}

fn is_cross_device_or_busy(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::CrossesDevices | std::io::ErrorKind::ResourceBusy
    ) || matches!(error.raw_os_error(), Some(16 | 18))
}

async fn clear_directory_contents(dir: &Path) -> std::io::Result<()> {
    let mut entries = tokio::fs::read_dir(dir).await?;
    while let Some(entry) = entries.next_entry().await? {
        let kind = entry.file_type().await?;
        let path = entry.path();
        if kind.is_dir() {
            tokio::fs::remove_dir_all(&path).await?;
        } else {
            tokio::fs::remove_file(&path).await?;
        }
    }
    Ok(())
}

async fn directory_exists(path: &Path) -> std::io::Result<bool> {
    match tokio::fs::symlink_metadata(path).await {
        Ok(metadata) if metadata.is_dir() => Ok(true),
        Ok(_) => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("Expected a directory at {}", path.display()),
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

impl RestorePoint {
    async fn create(backups: &Path) -> AppResult<Self> {
        let root = backups.join(format!(".pre-restore-{}", Uuid::new_v4()));
        tokio::fs::create_dir(&root).await?;
        Ok(Self {
            root,
            directories: Vec::new(),
        })
    }

    fn database(&self) -> PathBuf {
        self.root.join("database-before-restore.dump")
    }

    async fn snapshot_directory(&mut self, live: &Path, name: &str) -> std::io::Result<()> {
        let previous = if directory_exists(live).await? {
            let previous = self.root.join(name);
            match tokio::fs::rename(live, &previous).await {
                Ok(()) => {}
                Err(error) if is_cross_device_or_busy(&error) => {
                    // A bind mount cannot move. Do not touch its contents until
                    // the copy is complete and the snapshot is registered.
                    copy_directory(live, &previous).await?;
                }
                Err(error) => return Err(error),
            }
            Some(previous)
        } else {
            None
        };
        self.directories.push(ReplacedDirectory {
            live: live.to_owned(),
            previous,
        });
        Ok(())
    }

    async fn replace_directories(
        &mut self,
        entries: &[(&Path, &str)],
        restored_data: &Path,
    ) -> AppResult<()> {
        for &(live, name) in entries {
            let restored = restored_data.join(name);
            // An explicit empty directory clears the destination. An omitted
            // directory carries no instruction to change existing data.
            if !directory_exists(&restored).await? {
                continue;
            }
            self.snapshot_directory(live, name).await.map_err(|error| {
                AppError::InternalError(format!("Cannot snapshot {}: {error}", live.display()))
            })?;
            install_directory(&restored, live).await.map_err(|error| {
                AppError::InternalError(format!("Cannot install {}: {error}", live.display()))
            })?;
        }
        Ok(())
    }

    async fn rollback_directories(&self) -> AppResult<()> {
        let mut failures = Vec::new();
        for directory in self.directories.iter().rev() {
            if let Err(error) = directory.rollback().await {
                warn!(path = %directory.live.display(), %error, "Cannot roll back persistent directory");
                failures.push(format!("{}: {error}", directory.live.display()));
            }
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(AppError::InternalError(failures.join(", ")))
        }
    }

    fn check_rollback(
        &self,
        original: &AppError,
        files: AppResult<()>,
        database: AppResult<()>,
    ) -> AppResult<()> {
        let mut failures = Vec::new();
        if let Err(error) = files {
            failures.push(format!("file rollback failed ({error})"));
        }
        if let Err(error) = database {
            failures.push(format!("database rollback failed ({error})"));
        }
        if failures.is_empty() {
            return Ok(());
        }
        let message = format!(
            "Restore failed ({original}). {}. Automatic restart disabled. Recovery files retained at {}",
            failures.join(", "),
            self.root.display()
        );
        tracing::error!("{message}");
        Err(AppError::InternalError(message))
    }
}

async fn install_directory(restored: &Path, live: &Path) -> std::io::Result<()> {
    if directory_exists(live).await? {
        clear_directory_contents(live).await?;
    } else {
        if let Some(parent) = live.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        match tokio::fs::rename(restored, live).await {
            Ok(()) => return Ok(()),
            Err(error) if is_cross_device_or_busy(&error) => {}
            Err(error) => return Err(error),
        }
    }
    copy_directory(restored, live).await
}

impl ReplacedDirectory {
    async fn rollback(&self) -> std::io::Result<()> {
        let exists = directory_exists(&self.live).await?;
        if let Some(previous) = &self.previous {
            // Never consume the recovery copy. Database rollback may still fail.
            let _ = tokio::fs::read_dir(previous).await?;
            if exists {
                clear_directory_contents(&self.live).await?;
            }
            copy_directory(previous, &self.live).await?;
        } else if exists {
            tokio::fs::remove_dir_all(&self.live).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archive_names_are_restricted_to_safe_base_names() {
        assert!(is_backup_name("linlang-20260809.tar.gz"));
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

    fn write_archive_with_file(archive_path: &Path, entry: &str) {
        let file = std::fs::File::create(archive_path).unwrap();
        let encoder = flate2::write::GzEncoder::new(file, flate2::Compression::default());
        let mut archive = tar::Builder::new(encoder);
        for (path, bytes) in [
            ("manifest.json", b"{}".as_slice()),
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
        let result = inspect_archive(&archive_path);
        assert!(result.is_ok(), "{result:?}");
        for path in ["data", "data/config", "data/images", "data/cache"] {
            write_archive_with_file(&archive_path, path);
            assert!(inspect_archive(&archive_path).is_err(), "{path}");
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

    #[tokio::test]
    async fn omitted_directories_survive_while_explicit_empty_directories_replace() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config");
        let cache = dir.path().join("cache");
        let restored = dir.path().join("data");
        for live in [&config, &cache] {
            std::fs::create_dir(live).unwrap();
            std::fs::write(live.join("old"), b"old").unwrap();
        }
        std::fs::create_dir_all(restored.join("cache")).unwrap();
        let mut point = RestorePoint::create(dir.path()).await.unwrap();
        point
            .replace_directories(&[(&config, "config"), (&cache, "cache")], &restored)
            .await
            .unwrap();

        assert!(config.join("old").exists());
        assert!(!restored.join("config").exists());
        assert!(!point.root.join("config").exists());
        assert!(cache.is_dir());
        assert!(!cache.join("old").exists());
        assert!(point.root.join("cache/old").exists());
    }

    #[tokio::test]
    async fn failed_database_rollback_survives_staging_cleanup_with_previous_files() {
        let dir = tempfile::tempdir().unwrap();
        let staging = dir.path().join(".restore-test");
        let config = dir.path().join("config");
        std::fs::create_dir_all(staging.join("data/config")).unwrap();
        std::fs::create_dir(&config).unwrap();
        std::fs::write(config.join("old"), b"old").unwrap();
        let mut point = RestorePoint::create(dir.path()).await.unwrap();
        std::fs::write(point.database(), b"rollback dump").unwrap();
        point
            .replace_directories(&[(&config, "config")], &staging.join("data"))
            .await
            .unwrap();
        let error = point
            .check_rollback(
                &AppError::InternalError("install failed".into()),
                point.rollback_directories().await,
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

    #[tokio::test]
    async fn rollback_reports_every_failure_and_continues_in_reverse_order() {
        let dir = tempfile::tempdir().unwrap();
        let mut point = RestorePoint::create(dir.path()).await.unwrap();
        let new_dir = dir.path().join("new");
        point.snapshot_directory(&new_dir, "images").await.unwrap();
        std::fs::create_dir(&new_dir).unwrap();
        for name in ["config", "cache"] {
            let live = dir.path().join(name);
            std::fs::create_dir(&live).unwrap();
            point.snapshot_directory(&live, name).await.unwrap();
            std::fs::write(live, b"blocked").unwrap();
        }
        let error = point.rollback_directories().await.unwrap_err().to_string();
        assert!(error.contains("config") && error.contains("cache"));
        assert!(!new_dir.exists());
        assert!(point.root.join("config").is_dir());
        assert!(point.root.join("cache").is_dir());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn cross_device_snapshot_is_registered_before_live_contents_are_cleared() {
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
        let mut point = RestorePoint::create(dir.path()).await.unwrap();
        point.snapshot_directory(&live, "cache").await.unwrap();
        // Simulate failure halfway through clearing a mounted directory.
        std::fs::remove_file(live.join("first")).unwrap();
        point.rollback_directories().await.unwrap();
        assert_eq!(std::fs::read(live.join("first")).unwrap(), b"original");
        assert_eq!(std::fs::read(live.join("second")).unwrap(), b"keep");
        assert!(point.root.join("cache/first").exists());
    }

    #[tokio::test]
    async fn replace_persistent_directories_rolls_back_earlier_dirs_on_mid_loop_failure() {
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

        let mut point = RestorePoint::create(dir.path()).await.unwrap();
        let entries: [(&Path, &str); 2] =
            [(&live_config, "config"), (&impossible_live_cache, "cache")];
        let result = point.replace_directories(&entries, &restored_root).await;
        assert!(
            result.is_err(),
            "Expected mid-loop failure on invalid target"
        );
        point.rollback_directories().await.unwrap();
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

        assert!(
            inspect_archive(&combined).is_err(),
            "Multi-member gzip archive with smuggled second member must be rejected by inspect_archive"
        );
        let extract_dir = dir.path().join("out");
        std::fs::create_dir_all(&extract_dir).unwrap();
        assert!(
            extract_archive_verified(&combined, &extract_dir).is_err(),
            "In-process extraction must also reject multi-member smuggled entries"
        );
        assert!(
            !extract_dir.join("data/smuggled.txt").exists(),
            "Smuggled file must never be written to staging"
        );
    }

    #[test]
    fn pg_connection_env_extracts_credentials_without_exposing_password_in_argv() {
        let env = pg_connection_env(
            "postgres://linlang:s3cr%40t@db.internal:5433/linlang_prod?sslmode=require",
        )
        .unwrap();
        let map: std::collections::HashMap<String, String> = env.into_iter().collect();
        assert_eq!(map.get("PGHOST").map(String::as_str), Some("db.internal"));
        assert_eq!(map.get("PGPORT").map(String::as_str), Some("5433"));
        assert_eq!(map.get("PGUSER").map(String::as_str), Some("linlang"));
        assert_eq!(map.get("PGPASSWORD").map(String::as_str), Some("s3cr@t"));
        assert_eq!(
            map.get("PGDATABASE").map(String::as_str),
            Some("linlang_prod")
        );
        assert_eq!(map.get("PGSSLMODE").map(String::as_str), Some("require"));
    }
}
