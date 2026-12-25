//! Administrator-only portable backup and recovery.
//!
//! A backup is a single `tar.gz` archive containing a PostgreSQL custom-format
//! logical dump plus Linlang's configuration, artwork and managed subtitles.
//! Media roots, STRM targets, transcoding work files, logs and Redis are never
//! copied.  Restore only accepts an archive made by this service, validates its
//! paths before extraction, and asks the hosting server to restart afterwards.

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

/// Keep the original URL for the pool only. Never pass it to a child process.
struct PgConnectionParams<'a> {
    database_url: &'a str,
    host: Option<String>,
    hostaddr: Option<String>,
    port: Option<String>,
    user: Option<String>,
    password: Option<String>,
    database: String,
    sslmode: Option<String>,
}

impl<'a> PgConnectionParams<'a> {
    fn parse(database_url: &'a str) -> AppResult<Self> {
        let parsed = reqwest::Url::parse(database_url).map_err(|error| {
            AppError::InternalError(format!("Invalid PostgreSQL database URL: {error}"))
        })?;
        if !matches!(parsed.scheme(), "postgres" | "postgresql") {
            return Err(AppError::InternalError(
                "Unsupported PostgreSQL database URL scheme".into(),
            ));
        }
        let decode = |value: &str| {
            urlencoding::decode(value)
                .map(|v| v.into_owned())
                .unwrap_or_else(|_| value.to_owned())
        };
        let mut params = Self {
            database_url,
            host: None,
            hostaddr: None,
            port: parsed.port().map(|port| port.to_string()),
            user: (!parsed.username().is_empty()).then(|| decode(parsed.username())),
            password: parsed.password().map(decode),
            database: decode(parsed.path().trim_start_matches('/')),
            sslmode: None,
        };
        if let Some(host) = parsed.host_str().filter(|s| !s.is_empty()) {
            params.set_host(decode(host), false)?;
        }
        // SQLx applies host and hostaddr in query order, with an explicit
        // Unix socket taking precedence over either TCP setting.
        for (key, value) in parsed.query_pairs() {
            match key.as_ref() {
                "host" | "hostaddr" => params.set_host(value.into_owned(), key == "hostaddr")?,
                "port" => params.port = Some(Self::parse_port(&value)?),
                "user" => params.user = Some(value.into_owned()),
                "password" => params.password = Some(value.into_owned()),
                "dbname" => params.database = value.into_owned(),
                "sslmode" | "ssl-mode" => params.sslmode = Some(value.into_owned()),
                _ => {}
            }
        }
        params.resolve_endpoint_defaults()?;
        if params.database.is_empty() {
            params.database = std::env::var("PGDATABASE")
                .ok()
                .filter(|name| !name.is_empty())
                .or_else(|| params.user.clone())
                .or_else(|| std::env::var("PGUSER").ok())
                .unwrap_or_default();
        }
        // --dbname also interprets connection strings. Only a plain database
        // name may enter argv, even when the URL contains a dbname override.
        let name = &params.database;
        if name.is_empty()
            || name.contains('=')
            || name.starts_with("postgres://")
            || name.starts_with("postgresql://")
            || params.environment().any(|(_, value)| value.contains('\0'))
        {
            return Err(AppError::InternalError(
                "Invalid PostgreSQL connection parameters or database name".into(),
            ));
        }
        Ok(params)
    }

    fn set_host(&mut self, value: String, is_address: bool) -> AppResult<()> {
        if value.is_empty() || value.contains(',') {
            return Err(AppError::InternalError(
                "Backup requires a single PostgreSQL host".into(),
            ));
        }
        if is_address && value.parse::<std::net::IpAddr>().is_err() {
            return Err(AppError::InternalError(
                "Invalid PostgreSQL hostaddr".into(),
            ));
        }
        if !value.starts_with('/') && self.host.as_deref().is_some_and(|h| h.starts_with('/')) {
            return Ok(());
        }
        self.hostaddr = is_address.then(|| value.clone());
        self.host = Some(value);
        Ok(())
    }

    fn parse_port(value: &str) -> AppResult<String> {
        value
            .parse::<u16>()
            .map(|port| port.to_string())
            .map_err(|_| AppError::InternalError("Invalid PostgreSQL port".into()))
    }

    fn resolve_endpoint_defaults(&mut self) -> AppResult<()> {
        if self.host.is_none() {
            if let Ok(addr) = std::env::var("PGHOSTADDR") {
                self.set_host(addr, true)?;
            } else if let Ok(host) = std::env::var("PGHOST") {
                self.set_host(host, false)?;
            }
        }
        if self.port.is_none()
            && let Ok(port) = std::env::var("PGPORT")
        {
            self.port = Some(Self::parse_port(&port)?);
        }
        Ok(())
    }

    fn environment(&self) -> impl Iterator<Item = (&'static str, &str)> {
        [
            ("PGHOST", self.host.as_deref()),
            ("PGHOSTADDR", self.hostaddr.as_deref()),
            ("PGPORT", self.port.as_deref()),
            ("PGUSER", self.user.as_deref()),
            ("PGPASSWORD", self.password.as_deref()),
            ("PGDATABASE", Some(self.database.as_str())),
            ("PGSSLMODE", self.sslmode.as_deref()),
        ]
        .into_iter()
        .filter_map(|(key, value)| value.map(|value| (key, value)))
    }

    fn command(&self, tool: &str) -> Command {
        let mut command = Command::new(tool);
        // Never let an inherited libpq address override SQLx's final host.
        // Both tools must target exactly the database and schema reset below,
        // including when restoring older dumps that contain other schemas.
        command
            .env_remove("PGHOSTADDR")
            .envs(self.environment())
            .arg("--dbname")
            .arg(&self.database)
            .arg("--schema=public");
        command
    }
}

fn build_pg_dump_command(params: &PgConnectionParams<'_>, output: &Path) -> Command {
    let mut command = params.command("pg_dump");
    command
        .arg("--format=custom")
        .arg("--no-owner")
        .arg("--no-privileges")
        .arg("--file")
        .arg(output);
    command
}

fn build_pg_restore_command(params: &PgConnectionParams<'_>, input: &Path) -> Command {
    let mut command = params.command("pg_restore");
    command
        .arg("--no-owner")
        .arg("--no-privileges")
        .arg("--exit-on-error")
        .arg("--single-transaction")
        .arg(input);
    command
}

fn build_pg_restore_list_command(input: &Path) -> Command {
    let mut command = Command::new("pg_restore");
    command.arg("--list").arg(input).stdout(Stdio::null());
    command
}

/// Both the incoming dump and the rollback dump must pass preflight before
/// the first schema reset. Keep the files in private staging until consumed.
struct VerifiedDump(PathBuf);

async fn verify_database_dump(input: &Path) -> AppResult<VerifiedDump> {
    let mut command = build_pg_restore_list_command(input);
    let list = run_command(&mut command, "pg_restore --list");
    tokio::time::timeout(DUMP_LIST_TIMEOUT, list)
        .await
        .map_err(|_| AppError::ValidationError("PostgreSQL dump verification timed out".into()))?
        .map_err(|error| {
            AppError::ValidationError(format!("Backup database dump is invalid: {error}"))
        })?;
    Ok(VerifiedDump(input.to_owned()))
}

async fn create_database_dump(
    params: &PgConnectionParams<'_>,
    output: &Path,
) -> AppResult<VerifiedDump> {
    run_command(&mut build_pg_dump_command(params, output), "pg_dump").await?;
    verify_database_dump(output).await
}

async fn run_database_restore(
    params: &PgConnectionParams<'_>,
    input: &VerifiedDump,
) -> AppResult<()> {
    let mut command = build_pg_restore_command(params, &input.0);
    // A clean schema avoids foreign-key conflicts with newer tables when
    // restoring a backup from an older version.
    emby_db::pool::reset_public_schema(params.database_url)
        .await
        .map_err(|error| {
            AppError::InternalError(format!(
                "Cannot reset database schema before restore: {error}"
            ))
        })?;
    run_command(&mut command, "pg_restore").await?;

    // Verify migration checksums and schema compatibility inside the rollback window.
    let verify_pool = emby_db::pool::create_pool(params.database_url, 2)
        .await
        .map_err(|error| {
            AppError::InternalError(format!(
                "Cannot open restored database for schema verification: {error}"
            ))
        })?;
    let migrate_result = emby_db::pool::run_migrations(&verify_pool).await;
    verify_pool.close().await;
    migrate_result.map_err(|error| {
        AppError::ValidationError(format!(
            "Restored backup schema is incompatible with this server version: {error}"
        ))
    })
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

pub async fn inspect_archive(archive: &Path) -> AppResult<()> {
    let archive = archive.to_owned();
    tokio::task::spawn_blocking(move || process_archive(&archive, None))
        .await
        .map_err(|error| {
            AppError::InternalError(format!("Backup archive inspection stopped: {error}"))
        })?
}

/// Extract a backup archive in-process using the exact same `MultiGzDecoder` +
/// `tar::Archive` parser and entry/size validator as `inspect_archive`,
/// eliminating any parser differential or TOCTOU gap with an external `tar` CLI.
pub async fn extract_archive(archive: &Path, target: &Path) -> AppResult<()> {
    let archive = archive.to_owned();
    let target = target.to_owned();
    tokio::task::spawn_blocking(move || process_archive(&archive, Some(&target)))
        .await
        .map_err(|error| {
            AppError::InternalError(format!("Backup archive extraction stopped: {error}"))
        })?
}

/// Inspect (and optionally extract) structured tar headers rather than parsing
/// `tar --verbose` output. That output cannot safely distinguish spaces in a
/// file name from owner and timestamp columns. Bounds protect the persistent
/// volume from compressed bombs before the archive is extracted.
// runtime-guard: allow-blocking(spawn_blocking-archive-validation-and-extraction)
fn process_archive(archive_path: &Path, extract_to: Option<&Path>) -> AppResult<()> {
    use std::io::Read;

    let open_verb = if extract_to.is_some() {
        "open"
    } else {
        "inspect"
    };
    let file = std::fs::File::open(archive_path).map_err(|error| {
        AppError::ValidationError(format!("Cannot {open_verb} backup archive: {error}"))
    })?;
    let decoder = MultiGzDecoder::new(file);
    let mut archive = tar::Archive::new(decoder);
    let mut contents = ArchiveContents::default();
    let entries = archive.entries().map_err(|error| {
        AppError::ValidationError(format!("Backup is not a readable tar.gz archive: {error}"))
    })?;
    for entry in entries {
        let entry = entry.map_err(|error| {
            AppError::ValidationError(format!("Backup archive entry is invalid: {error}"))
        })?;
        let entry_type = entry.header().entry_type();
        if !(entry_type.is_file() || entry_type.is_dir()) {
            return Err(AppError::ValidationError(
                "Backup archives may contain only regular files and directories".into(),
            ));
        }
        let path = entry.path().map_err(|error| {
            AppError::ValidationError(format!("Backup archive path is invalid: {error}"))
        })?;
        let path_str = path.to_str().ok_or_else(|| {
            AppError::ValidationError("Backup archive contains non-UTF-8 file names".into())
        })?;
        let size = entry.size();
        contents.validate_path(path_str, entry_type.is_file(), size)?;

        let Some(target) = extract_to else {
            continue;
        };
        let dest = target.join(path_str);
        if entry_type.is_dir() {
            std::fs::create_dir_all(&dest)?;
            continue;
        }
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // Only write the bytes already charged against the archive limit.
        let mut out = std::fs::File::create(&dest)?;
        if std::io::copy(&mut entry.take(size + 1), &mut out)? != size {
            return Err(AppError::ValidationError(
                "Backup entry size does not match its header".into(),
            ));
        }
    }
    contents.finish()?;
    ensure_no_trailing_archive_data(archive.into_inner())
}

#[derive(Default)]
struct ArchiveLimits {
    entries: usize,
    uncompressed_bytes: u64,
}

impl ArchiveLimits {
    fn record_entry(&mut self, size: u64) -> AppResult<()> {
        if self.entries >= MAX_ARCHIVE_ENTRIES {
            return Err(AppError::ValidationError(
                "Backup archive contains too many entries".into(),
            ));
        }
        if size > MAX_UNCOMPRESSED_BACKUP_BYTES - self.uncompressed_bytes {
            return Err(AppError::ValidationError(
                "Backup archive uncompressed size exceeds the 1 TiB limit".into(),
            ));
        }
        self.entries += 1;
        self.uncompressed_bytes += size;
        Ok(())
    }
}

#[derive(Default)]
struct ArchiveContents {
    manifest: bool,
    database: bool,
    limits: ArchiveLimits,
}

impl ArchiveContents {
    fn validate_path(&mut self, path: &str, is_file: bool, size: u64) -> AppResult<()> {
        self.limits.record_entry(size)?;
        match (path, is_file) {
            ("manifest.json", true) if size > MAX_MANIFEST_BYTES => {
                return Err(AppError::ValidationError(
                    "Backup manifest exceeds the 64 KiB limit".into(),
                ));
            }
            ("manifest.json", true) if !self.manifest => self.manifest = true,
            ("database.dump", true) if !self.database && size > 0 => self.database = true,
            ("manifest.json" | "database.dump", _) => {
                return Err(AppError::ValidationError(format!(
                    "Duplicate or invalid backup entry {path}"
                )));
            }
            _ => Self::validate_persistent_path(path, is_file)?,
        }
        Ok(())
    }

    fn validate_persistent_path(value: &str, is_file: bool) -> AppResult<()> {
        let path = Path::new(value);
        if path
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
        {
            return Err(AppError::ValidationError(
                "Backup archive contains an unsafe path".into(),
            ));
        }
        let relative = path.strip_prefix("data").map_err(|_| {
            AppError::ValidationError("Backup archive contains an unsupported path".into())
        })?;
        if is_file && relative.components().count() <= 1 {
            return Err(AppError::ValidationError(format!(
                "Persistent path {value} must be a directory"
            )));
        }
        let Some(directory) = relative.iter().next() else {
            return Ok(()); // The data/ directory itself.
        };
        if !BACKUP_DIRECTORIES.iter().any(|spec| directory == spec.name) {
            return Err(AppError::ValidationError(
                "Backup archive contains an unsupported persistent directory".into(),
            ));
        }
        Ok(())
    }

    fn finish(&self) -> AppResult<()> {
        if !self.manifest || !self.database {
            return Err(AppError::ValidationError(
                "Backup archive is missing manifest.json or database.dump".into(),
            ));
        }
        Ok(())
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

/// Only new archives have limits. Recovery copies must preserve the entire
/// previous tree even if it is larger than the incoming archive. During online
/// backup of `cache`, transient files/subdirectories that disappear concurrently
/// with `ErrorKind::NotFound` are skipped at `debug!` instead of aborting.
async fn copy_directory(
    source: &Path,
    destination: &Path,
    mut limits: Option<&mut ArchiveLimits>,
    allow_transient_missing: bool,
) -> AppResult<()> {
    let mut pending = vec![(source.to_owned(), destination.to_owned())];
    while let Some((from, to)) = pending.pop() {
        let mut entries = match tokio::fs::read_dir(&from).await {
            Ok(entries) => entries,
            Err(error)
                if allow_transient_missing
                    && from != source
                    && error.kind() == std::io::ErrorKind::NotFound =>
            {
                debug!(
                    path = %from.display(),
                    "Skipping transient cache directory removed during online backup"
                );
                continue;
            }
            Err(error) => return Err(error.into()),
        };
        if let Some(budget) = limits.as_deref_mut() {
            budget.record_entry(0)?;
        }
        tokio::fs::create_dir_all(&to).await?;
        while let Some(entry) = entries.next_entry().await? {
            copy_directory_entry(
                entry,
                &to,
                &mut pending,
                limits.as_deref_mut(),
                allow_transient_missing,
            )
            .await?;
        }
    }
    Ok(())
}

async fn copy_directory_entry(
    entry: tokio::fs::DirEntry,
    to: &Path,
    pending: &mut Vec<(PathBuf, PathBuf)>,
    mut limits: Option<&mut ArchiveLimits>,
    allow_transient_missing: bool,
) -> AppResult<()> {
    let entry_path = entry.path();
    let kind = match entry.file_type().await {
        Ok(kind) => kind,
        Err(error) if allow_transient_missing && error.kind() == std::io::ErrorKind::NotFound => {
            debug!(
                path = %entry_path.display(),
                "Skipping transient cache file removed during online backup"
            );
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };
    let destination = to.join(entry.file_name());
    if kind.is_dir() {
        pending.push((entry_path, destination));
        return Ok(());
    }
    if !kind.is_file() {
        return Err(AppError::ValidationError(format!(
            "Cannot snapshot unsupported file {}",
            entry_path.display()
        )));
    }
    let recorded_len = if let Some(budget) = limits.as_deref_mut() {
        let len = match entry.metadata().await {
            Ok(meta) => meta.len(),
            Err(error)
                if allow_transient_missing && error.kind() == std::io::ErrorKind::NotFound =>
            {
                debug!(
                    path = %entry_path.display(),
                    "Skipping transient cache file removed during online backup"
                );
                return Ok(());
            }
            Err(error) => return Err(error.into()),
        };
        budget.record_entry(len)?;
        Some(len)
    } else {
        None
    };
    if let Err(error) = tokio::fs::copy(&entry_path, &destination).await {
        if allow_transient_missing && error.kind() == std::io::ErrorKind::NotFound {
            if let (Some(budget), Some(len)) = (limits, recorded_len) {
                budget.entries = budget.entries.saturating_sub(1);
                budget.uncompressed_bytes = budget.uncompressed_bytes.saturating_sub(len);
            }
            let _ = tokio::fs::remove_file(&destination).await;
            debug!(
                path = %entry_path.display(),
                "Skipping transient cache file removed during online backup"
            );
            return Ok(());
        }
        return Err(error.into());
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

    async fn snapshot_directory(&mut self, live: &Path, name: &str) -> AppResult<()> {
        let previous = if directory_exists(live).await? {
            let previous = self.root.join(name);
            match tokio::fs::rename(live, &previous).await {
                Ok(()) => {}
                Err(error) if is_cross_device_or_busy(&error) => {
                    // A bind mount cannot move. Do not touch its contents until
                    // the copy is complete and the snapshot is registered.
                    copy_directory(live, &previous, None, false).await?;
                }
                Err(error) => return Err(error.into()),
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
        config: &AppConfig,
        restored_data: &Path,
    ) -> AppResult<()> {
        for spec in &BACKUP_DIRECTORIES {
            let restored = restored_data.join(spec.name);
            // Legacy v1 omitted absent trees. Materialize an empty snapshot in
            // staging so clearing stale live files uses the usual rollback path.
            let present = directory_exists(&restored).await?;
            if !present && spec.preserve_if_missing {
                continue;
            }
            if !present {
                tokio::fs::create_dir_all(&restored).await?;
            }
            let live = (spec.live_path)(config);
            self.snapshot_directory(&live, spec.name)
                .await
                .map_err(|error| {
                    AppError::InternalError(format!("Cannot snapshot {}: {error}", live.display()))
                })?;
            install_directory(&restored, &live).await.map_err(|error| {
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

async fn install_directory(restored: &Path, live: &Path) -> AppResult<()> {
    if directory_exists(live).await? {
        clear_directory_contents(live).await?;
        return copy_directory(restored, live, None, false).await;
    }
    if let Some(parent) = live.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    match tokio::fs::rename(restored, live).await {
        Ok(()) => Ok(()),
        Err(error) if is_cross_device_or_busy(&error) => {
            copy_directory(restored, live, None, false).await
        }
        Err(error) => Err(error.into()),
    }
}

impl ReplacedDirectory {
    async fn rollback(&self) -> AppResult<()> {
        let exists = directory_exists(&self.live).await?;
        let Some(previous) = &self.previous else {
            if exists {
                tokio::fs::remove_dir_all(&self.live).await?;
            }
            return Ok(());
        };
        // Never consume the recovery copy. Database rollback may still fail.
        let _ = tokio::fs::read_dir(previous).await?;
        if exists {
            clear_directory_contents(&self.live).await?;
        }
        copy_directory(previous, &self.live, None, false).await
    }
}

#[cfg(test)]
mod tests {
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
            BackupOperationGuard::begin(&status, "restore", Some(name.clone()), "Validating")
                .unwrap();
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
}
