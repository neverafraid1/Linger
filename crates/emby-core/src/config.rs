use std::io::Write;
use std::path::{Path, PathBuf};

pub const DEFAULT_SERVER_NAME: &str = "Linlang";
pub const DEFAULT_MAX_CONCURRENT_TRANSCODES: usize = 5;
pub const MAX_CONCURRENT_TRANSCODES_LIMIT: usize = 256;
pub const DEFAULT_DATABASE_MAX_CONNECTIONS: u32 = 20;
pub const MIN_DATABASE_MAX_CONNECTIONS: u32 = 2;
pub const MAX_DATABASE_MAX_CONNECTIONS: u32 = 200;
pub const DEFAULT_ITEM_DETAIL_CACHE_LIMIT: usize = 1024;
pub const MIN_ITEM_DETAIL_CACHE_LIMIT: usize = 256;
pub const MAX_ITEM_DETAIL_CACHE_LIMIT: usize = 65_536;
pub const MAX_IMAGE_RENDER_CONCURRENCY: usize = 32;
pub const DEFAULT_RENDERED_IMAGE_MEM_CACHE_MB: usize = 64;
pub const MAX_RENDERED_IMAGE_MEM_CACHE_MB: usize = 512;
pub const DEFAULT_RENDERED_IMAGE_MEM_CACHE_BYTES: usize =
    DEFAULT_RENDERED_IMAGE_MEM_CACHE_MB * 1024 * 1024;
pub const MAX_RENDERED_IMAGE_MEM_ENTRY_BYTES: usize = 512 * 1024;
pub const MAX_ITEM_DTO_CONCURRENCY: usize = 64;
pub const MAX_PASSWORD_VERIFICATION_CONCURRENCY: usize = 32;
pub const DEFAULT_IO_SEMAPHORE_LIMIT: usize = 50;
pub const DEFAULT_FS_WATCHER_DEBOUNCE_SECS: u64 = 5;
pub const DEFAULT_FS_WATCHER_POLL_INTERVAL_SECS: u64 = 300;
pub const DEFAULT_FS_WATCHER_CHANNEL_BUFFER: usize = 1000;
pub const DEFAULT_SCAN_DELETE_PROTECT_MIN_ITEMS: usize = 50;
pub const DEFAULT_SCAN_DELETE_PROTECT_MAX_RATIO_PERCENT: u8 = 20;
pub const DEFAULT_DISCOVERY_BIND_ADDR: &str = "0.0.0.0:7359";

/// Process-startup infrastructure configuration loaded from environment variables.
///
/// Runtime and media-server preferences (hardware acceleration, transcode
/// limits, library scan behavior, LAN discovery, metadata credentials, etc.)
/// live in the database and are managed through the Web admin UI.
#[derive(Debug, Clone)]
pub struct AppConfig {
    /// PostgreSQL connection URL
    pub database_url: String,

    /// Maximum connections in the PostgreSQL pool
    pub database_max_connections: u32,

    /// Optional shared Redis cache. When empty, only local in-memory and disk caches are used.
    pub redis_url: Option<String>,

    /// Redis key namespace prefix for sharing one Redis instance across deployments.
    pub redis_key_prefix: String,

    /// HTTP listen host
    pub server_host: String,

    /// HTTP listen port
    pub server_port: u16,

    /// Default FFmpeg executable path
    pub ffmpeg_path: PathBuf,

    /// Default FFprobe executable path
    pub ffprobe_path: PathBuf,

    /// Temporary transcode output directory
    pub transcode_dir: PathBuf,

    /// Image and response cache directory
    pub cache_dir: PathBuf,

    /// Persistent configuration directory (stores `server-id`, etc.)
    pub config_dir: PathBuf,

    /// Persistent server data directory
    pub data_dir: PathBuf,

    /// Unique server ID (auto-generated and persisted to `config_dir/server-id` when unset)
    pub server_id: String,

    /// Static Web UI directory (disabled when unset)
    pub web_dir: Option<PathBuf>,
}

fn env_string(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn env_parsed<T: std::str::FromStr>(key: &str, default: T) -> Result<T, String>
where
    T::Err: std::fmt::Display,
{
    match env_string(key) {
        Some(raw) => raw
            .parse::<T>()
            .map_err(|err| format!("invalid {key}={raw:?}: {err}")),
        None => Ok(default),
    }
}

fn percent_encode_uri_component(input: &str) -> String {
    let mut encoded = String::with_capacity(input.len());
    for byte in input.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            encoded.push(*byte as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(encoded, "%{byte:02X}");
        }
    }
    encoded
}

fn build_database_url(
    explicit_url: Option<String>,
    host: Option<String>,
    port: Option<String>,
    user: Option<String>,
    password: Option<String>,
    db: Option<String>,
) -> Result<String, String> {
    if let Some(url) = explicit_url {
        return Ok(url);
    }
    let password = password.ok_or_else(|| {
        "missing required environment variable DATABASE_URL (or POSTGRES_PASSWORD)".to_string()
    })?;
    let host = host.unwrap_or_else(|| "db".to_string());
    let port = port.unwrap_or_else(|| "5432".to_string());
    let user = user.unwrap_or_else(|| "linlang".to_string());
    let db = db.unwrap_or_else(|| "linlang".to_string());
    let encoded_user = percent_encode_uri_component(&user);
    let encoded_password = percent_encode_uri_component(&password);
    let encoded_db = percent_encode_uri_component(&db);
    Ok(format!(
        "postgres://{encoded_user}:{encoded_password}@{host}:{port}/{encoded_db}"
    ))
}

impl AppConfig {
    /// Load startup infrastructure configuration from environment variables.
    pub fn from_env() -> Result<Self, String> {
        let _ = dotenvy::dotenv();

        let database_url = build_database_url(
            env_string("DATABASE_URL"),
            env_string("POSTGRES_HOST"),
            env_string("POSTGRES_PORT"),
            env_string("POSTGRES_USER"),
            env_string("POSTGRES_PASSWORD"),
            env_string("POSTGRES_DB"),
        )?;
        let database_max_connections =
            env_parsed("DATABASE_MAX_CONNECTIONS", DEFAULT_DATABASE_MAX_CONNECTIONS)?
                .clamp(MIN_DATABASE_MAX_CONNECTIONS, MAX_DATABASE_MAX_CONNECTIONS);
        let redis_url = env_string("REDIS_URL");
        let redis_key_prefix =
            env_string("REDIS_KEY_PREFIX").unwrap_or_else(default_redis_key_prefix);
        let server_host = env_string("SERVER_HOST").unwrap_or_else(default_host);
        let server_port = env_parsed("SERVER_PORT", default_port())?;
        let ffmpeg_path = env_string("FFMPEG_PATH")
            .map(PathBuf::from)
            .unwrap_or_else(default_ffmpeg_path);
        let ffprobe_path = env_string("FFPROBE_PATH")
            .map(PathBuf::from)
            .unwrap_or_else(default_ffprobe_path);
        let transcode_dir = env_string("TRANSCODE_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(default_transcode_dir);
        let cache_dir = env_string("CACHE_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(default_cache_dir);
        let config_dir = env_string("CONFIG_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(default_config_dir);
        let data_dir = env_string("DATA_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(default_data_dir);
        let server_id = env_string("SERVER_ID")
            .or_else(|| load_or_create_server_id(&config_dir))
            .unwrap_or_else(default_server_id);
        let web_dir = env_string("WEB_DIR").map(PathBuf::from);

        Ok(Self {
            database_url,
            database_max_connections,
            redis_url,
            redis_key_prefix,
            server_host,
            server_port,
            ffmpeg_path,
            ffprobe_path,
            transcode_dir,
            cache_dir,
            config_dir,
            data_dir,
            server_id: canonical_server_id(server_id),
            web_dir,
        })
    }
}

// runtime-guard: allow-blocking(boot-server-id)
fn load_or_create_server_id(config_dir: &Path) -> Option<String> {
    let path = config_dir.join("server-id");
    if let Some(existing) = read_server_id(&path) {
        return Some(existing);
    }

    if let Err(error) = std::fs::create_dir_all(config_dir) {
        eprintln!(
            "WARN: Cannot create config directory {} for server-id persistence: {error}",
            config_dir.display()
        );
        return None;
    }
    let server_id = uuid::Uuid::new_v4().simple().to_string();
    // Write the complete value under a unique name, then publish it with a
    // no-overwrite hard link. Unlike `write(path, ...)`, this guarantees that
    // simultaneous first starts all adopt the one ID that won the race and no
    // process advertises an ID that another process immediately replaced.
    let temporary_path =
        config_dir.join(format!(".server-id-{}.tmp", uuid::Uuid::new_v4().simple()));
    let mut temporary = match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary_path)
    {
        Ok(file) => file,
        Err(error) => {
            eprintln!(
                "WARN: Cannot create temporary server-id file {}: {error}",
                temporary_path.display()
            );
            return None;
        }
    };
    if let Err(error) = temporary
        .write_all(server_id.as_bytes())
        .and_then(|()| temporary.sync_all())
    {
        eprintln!(
            "WARN: Cannot write temporary server-id file {}: {error}",
            temporary_path.display()
        );
        let _ = std::fs::remove_file(&temporary_path);
        return None;
    }
    drop(temporary);

    let result = match std::fs::hard_link(&temporary_path, &path) {
        Ok(()) => Some(server_id),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => read_server_id(&path),
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied
            ) =>
        {
            // Some FUSE / CIFS / overlay mounts disallow hard links. Fall back
            // to atomic `create_new` so the server still persists a stable ID
            // across restarts instead of silently regenerating a random UUID.
            persist_server_id_create_new(&path, &server_id)
        }
        Err(error) => {
            eprintln!(
                "WARN: Cannot persist server-id to {}: {error}",
                path.display()
            );
            None
        }
    };
    let _ = std::fs::remove_file(temporary_path);
    result
}

// runtime-guard: allow-blocking(boot-server-id)
fn persist_server_id_create_new(path: &Path, server_id: &str) -> Option<String> {
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
    {
        Ok(mut file) => {
            if let Err(error) = file
                .write_all(server_id.as_bytes())
                .and_then(|()| file.sync_all())
            {
                eprintln!(
                    "WARN: Cannot write fallback server-id to {}: {error}",
                    path.display()
                );
                let _ = std::fs::remove_file(path);
                return None;
            }
            Some(server_id.to_owned())
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => read_server_id(path),
        Err(error) => {
            eprintln!(
                "WARN: Cannot persist fallback server-id to {}: {error}",
                path.display()
            );
            None
        }
    }
}

// runtime-guard: allow-blocking(boot-server-id)
fn read_server_id(path: &Path) -> Option<String> {
    let existing = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => {
            eprintln!(
                "WARN: Cannot read persisted server-id from {}: {error}",
                path.display()
            );
            return None;
        }
    };
    let existing = existing.trim();
    (!existing.is_empty()).then(|| canonical_server_id(existing.to_string()))
}

fn default_host() -> String {
    "0.0.0.0".to_string()
}
fn default_port() -> u16 {
    8096
}
pub fn database_max_connections_env_override() -> Option<u32> {
    env_string("DATABASE_MAX_CONNECTIONS")
        .and_then(|raw| raw.parse::<u32>().ok())
        .map(|value| value.clamp(MIN_DATABASE_MAX_CONNECTIONS, MAX_DATABASE_MAX_CONNECTIONS))
}

pub fn default_image_render_concurrency() -> usize {
    available_logical_cpus().clamp(1, 2)
}

pub fn parse_rendered_image_memory_cache_bytes(raw: Option<&str>) -> usize {
    let Some(mb) = raw.and_then(|value| value.trim().parse::<i64>().ok()) else {
        return DEFAULT_RENDERED_IMAGE_MEM_CACHE_BYTES;
    };
    mb.clamp(0, MAX_RENDERED_IMAGE_MEM_CACHE_MB as i64) as usize * 1024 * 1024
}

pub fn rendered_image_memory_cache_bytes() -> usize {
    let raw = env_string("RENDERED_IMAGE_MEMORY_CACHE_MB");
    parse_rendered_image_memory_cache_bytes(raw.as_deref())
}

pub fn default_item_dto_concurrency() -> usize {
    available_logical_cpus().clamp(2, 8)
}

pub fn default_password_verification_concurrency() -> usize {
    available_logical_cpus().clamp(1, 4)
}
fn default_redis_key_prefix() -> String {
    "linlang:v1".to_string()
}
fn resolve_default_binary(name: &str) -> PathBuf {
    for dir in ["/usr/local/bin", "/opt/homebrew/bin", "/usr/bin"] {
        let candidate = Path::new(dir).join(name);
        // runtime-guard: allow-blocking(boot-ffmpeg-binary-lookup)
        if candidate.is_file() {
            return candidate;
        }
    }
    PathBuf::from(name)
}
fn default_ffmpeg_path() -> PathBuf {
    resolve_default_binary("ffmpeg")
}
fn default_ffprobe_path() -> PathBuf {
    resolve_default_binary("ffprobe")
}
fn default_transcode_dir() -> PathBuf {
    PathBuf::from("/tmp/linlang/transcodes")
}
fn default_cache_dir() -> PathBuf {
    PathBuf::from("/tmp/linlang/cache")
}
fn default_config_dir() -> PathBuf {
    PathBuf::from("/tmp/linlang/config")
}
fn default_data_dir() -> PathBuf {
    PathBuf::from("/tmp/linlang/data")
}

/// Return the CPU capacity available to this process. `available_parallelism`
/// accounts for container CPU quotas where the platform exposes them.
pub fn available_logical_cpus() -> usize {
    std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(1)
}

/// Default concurrency for CPU-heavy media probing and background pipelines:
/// half of the available logical CPUs so foreground browsing and playback
/// always retain headroom.
pub fn auto_worker_concurrency_for_cpus(available_cpus: usize) -> usize {
    (available_cpus.max(1) / 2).max(1)
}

pub fn auto_probe_concurrency() -> usize {
    auto_worker_concurrency_for_cpus(available_logical_cpus())
}

pub fn normalize_hardware_acceleration(value: &str) -> &'static str {
    match value.trim().to_ascii_lowercase().as_str() {
        "auto" => "auto",
        "vaapi" => "vaapi",
        "qsv" => "qsv",
        "nvenc" => "nvenc",
        "videotoolbox" => "videotoolbox",
        _ => "none",
    }
}

fn default_server_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

fn canonical_server_id(value: String) -> String {
    value
        .parse::<uuid::Uuid>()
        .map(|uuid| uuid.simple().to_string())
        .unwrap_or(value)
}

#[cfg(test)]
mod tests {
    use super::{
        auto_worker_concurrency_for_cpus, build_database_url, load_or_create_server_id,
        normalize_hardware_acceleration, parse_rendered_image_memory_cache_bytes,
    };
    use std::sync::{Arc, Barrier};

    #[test]
    fn rendered_image_memory_cache_budget_parses_defaults_zero_and_clamps() {
        for (raw, expected_mb) in [
            (None, 64_usize),
            (Some(""), 64),
            (Some("   "), 64),
            (Some("invalid"), 64),
            (Some("-1"), 0),
            (Some("0"), 0),
            (Some("128"), 128),
            (Some(" 128 "), 128),
            (Some("9999"), 512),
        ] {
            assert_eq!(
                parse_rendered_image_memory_cache_bytes(raw),
                expected_mb * 1024 * 1024,
                "input = {raw:?}"
            );
        }
    }

    #[test]
    fn concurrent_first_start_publishes_one_stable_server_id() {
        let directory = std::env::temp_dir().join(format!(
            "linlang-server-id-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let barrier = Arc::new(Barrier::new(16));
        let handles = (0..16)
            .map(|_| {
                let directory = directory.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    load_or_create_server_id(&directory).unwrap()
                })
            })
            .collect::<Vec<_>>();
        let ids = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect::<Vec<_>>();

        assert!(ids.iter().all(|id| id == &ids[0]));
        assert_eq!(
            std::fs::read_to_string(directory.join("server-id")).unwrap(),
            ids[0]
        );
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn auto_worker_concurrency_reserves_headroom() {
        assert_eq!(auto_worker_concurrency_for_cpus(1), 1);
        assert_eq!(auto_worker_concurrency_for_cpus(2), 1);
        assert_eq!(auto_worker_concurrency_for_cpus(4), 2);
        assert_eq!(auto_worker_concurrency_for_cpus(6), 3);
        assert_eq!(auto_worker_concurrency_for_cpus(8), 4);
    }

    #[test]
    fn hardware_acceleration_normalizes_known_modes() {
        assert_eq!(normalize_hardware_acceleration("unexpected"), "none");
        assert_eq!(normalize_hardware_acceleration("AUTO"), "auto");
        assert_eq!(normalize_hardware_acceleration("vaapi"), "vaapi");
        assert_eq!(normalize_hardware_acceleration("qsv"), "qsv");
        assert_eq!(normalize_hardware_acceleration("nvenc"), "nvenc");
        assert_eq!(
            normalize_hardware_acceleration("VideoToolbox"),
            "videotoolbox"
        );
    }

    #[test]
    fn build_database_url_prefers_explicit_url_and_encodes_postgres_parts() {
        assert_eq!(
            build_database_url(
                Some("postgres://custom@host/db".into()),
                None,
                None,
                None,
                Some("ignored".into()),
                None,
            )
            .unwrap(),
            "postgres://custom@host/db"
        );
        assert_eq!(
            build_database_url(
                None,
                Some("db".into()),
                None,
                Some("linlang".into()),
                Some("p@ss/w:rd#1%".into()),
                Some("linlang".into()),
            )
            .unwrap(),
            "postgres://linlang:p%40ss%2Fw%3Ard%231%25@db:5432/linlang"
        );
        assert!(build_database_url(None, None, None, None, None, None).is_err());
    }
}
