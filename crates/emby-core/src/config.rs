use std::io::Write;
use std::path::{Path, PathBuf};

pub const DEFAULT_SERVER_NAME: &str = "Linlang";
pub const DEFAULT_MAX_CONCURRENT_TRANSCODES: usize = 5;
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

impl AppConfig {
    /// Load startup infrastructure configuration from environment variables.
    pub fn from_env() -> Result<Self, String> {
        let _ = dotenvy::dotenv();

        let database_url = env_string("DATABASE_URL")
            .ok_or_else(|| "missing required environment variable DATABASE_URL".to_string())?;
        let database_max_connections = env_parsed(
            "DATABASE_MAX_CONNECTIONS",
            default_database_max_connections(),
        )?
        .clamp(2, 200);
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
fn default_database_max_connections() -> u32 {
    20
}
fn default_redis_key_prefix() -> String {
    "linlang:v1".to_string()
}
fn resolve_default_binary(name: &str) -> PathBuf {
    for dir in ["/usr/local/bin", "/opt/homebrew/bin", "/usr/bin"] {
        let candidate = Path::new(dir).join(name);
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
        auto_worker_concurrency_for_cpus, load_or_create_server_id, normalize_hardware_acceleration,
    };
    use std::sync::{Arc, Barrier};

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
}
