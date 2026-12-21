use serde::Deserialize;
use std::io::Write;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Deserialize)]
pub struct AppConfig {
    /// 数据库连接 URL
    pub database_url: String,

    /// PostgreSQL 连接池最大连接数
    #[serde(default = "default_database_max_connections")]
    pub database_max_connections: u32,

    /// 可选的共享 Redis 缓存。留空时仅使用进程内和磁盘缓存。
    #[serde(default)]
    pub redis_url: Option<String>,

    /// Redis 键命名空间，用于同一个 Redis 实例隔离不同 Linger 部署。
    #[serde(default = "default_redis_key_prefix")]
    pub redis_key_prefix: String,

    /// 服务监听地址
    #[serde(default = "default_host")]
    pub server_host: String,

    /// 服务监听端口
    #[serde(default = "default_port")]
    pub server_port: u16,

    /// FFmpeg 可执行文件路径
    #[serde(default = "default_ffmpeg_path")]
    pub ffmpeg_path: PathBuf,

    /// FFprobe 可执行文件路径
    #[serde(default = "default_ffprobe_path")]
    pub ffprobe_path: PathBuf,

    /// 转码临时文件目录
    #[serde(default = "default_transcode_dir")]
    pub transcode_dir: PathBuf,

    /// 图片缓存目录
    #[serde(default = "default_cache_dir")]
    pub cache_dir: PathBuf,

    /// 配置文件目录
    #[serde(default = "default_config_dir")]
    pub config_dir: PathBuf,

    /// 数据目录
    #[serde(default = "default_data_dir")]
    pub data_dir: PathBuf,

    /// 文件 I/O 并发信号量上限
    #[serde(default = "default_io_semaphore")]
    pub io_semaphore_limit: usize,

    /// 媒体探测并发上限。未设置时按可用逻辑核数自动决定。
    #[serde(default = "default_probe_semaphore")]
    pub probe_semaphore_limit: usize,

    /// 进程级后台重任务共享并发预算（扫库探测、缩略图/BIF 提取、片头音频指纹）。
    /// 前台浏览、直放、按需 PlaybackInfo 探测与图片请求不占此预算，防止后台管线叠加打满 CPU。
    #[serde(default)]
    pub background_work_budget: usize,

    /// 是否启用 Emby 局域网 UDP 自动发现（默认 0.0.0.0:7359）
    #[serde(default = "default_discovery_enabled")]
    pub discovery_enabled: bool,

    /// UDP 局域网自动发现绑定地址
    #[serde(default = "default_discovery_bind_addr")]
    pub discovery_bind_addr: String,

    /// 局域网自动发现通告地址（留空时自动推导本机局域网 IP + 服务端口）
    #[serde(default)]
    pub discovery_advertise_url: Option<String>,

    /// 最大并发转码数
    #[serde(default = "default_max_transcodes")]
    pub max_concurrent_transcodes: usize,

    /// Hardware backend preference: none, auto, vaapi, qsv, or nvenc.
    /// Actual use still requires the startup FFmpeg/device self-test to pass.
    #[serde(default = "default_hardware_acceleration")]
    pub hardware_acceleration: String,

    /// 文件系统事件去抖动窗口（秒）
    #[serde(default = "default_debounce_secs")]
    pub fs_watcher_debounce_secs: u64,

    /// 文件系统轮询间隔（秒，用于 NFS/SMB）
    #[serde(default = "default_poll_interval")]
    pub fs_watcher_poll_interval_secs: u64,

    /// 文件系统事件通道缓冲大小
    #[serde(default = "default_channel_buffer")]
    pub fs_watcher_channel_buffer: usize,

    /// 全局控制扫描期间是否执行本地媒体探测（ffmpeg-next）。
    /// 对 CloudDrive2/FUSE 挂载的真实大媒体库设为 false，可避免扫描期触发海量网盘读取，
    /// 改为播放时通过 PlaybackInfo 按需单文件探测或由 Emby 迁移导入媒体流信息。
    #[serde(default = "default_scan_extract_media_info")]
    pub scan_extract_media_info: bool,

    /// 挂载异常/大批量误删保护的最小基线条目数。库内非合成条目低于该值时不做比例熔断。
    #[serde(default = "default_scan_delete_protect_min_items")]
    pub scan_delete_protect_min_items: usize,

    /// 单次全量扫描允许自动删除的最大占比（百分比，0-100；设为 100 关闭比例限制）。
    #[serde(default = "default_scan_delete_protect_max_ratio_percent")]
    pub scan_delete_protect_max_ratio_percent: u8,

    /// Application-level TMDB credential used when no user override is configured.
    #[serde(default)]
    pub tmdb_api_key: Option<String>,

    /// Application-level TVDB credential used when no user override is configured.
    #[serde(default)]
    pub tvdb_api_key: Option<String>,

    /// Application-level fanart.tv credential used when no user override is configured.
    #[serde(default)]
    pub fanart_api_key: Option<String>,

    /// OpenSubtitles API Key
    #[serde(default)]
    pub opensubtitles_api_key: Option<String>,

    /// OpenSubtitles 用户名（可选，用于提升下载额度）
    #[serde(default)]
    pub opensubtitles_username: Option<String>,

    /// OpenSubtitles 密码（可选，用于提升下载额度）
    #[serde(default)]
    pub opensubtitles_password: Option<String>,

    /// 服务器唯一 ID（用于 API 响应）
    #[serde(default = "default_server_id")]
    pub server_id: String,

    /// 服务器名称
    #[serde(default = "default_server_name")]
    pub server_name: String,

    /// Web UI 静态文件目录（留空则禁用 Web UI）
    /// 可以指向 Jellyfin Web 或 Emby Web 的 dashboard-ui 目录
    #[serde(default)]
    pub web_dir: Option<PathBuf>,
}

impl AppConfig {
    /// 从环境变量加载配置
    pub fn from_env() -> Result<Self, config::ConfigError> {
        let _ = dotenvy::dotenv();
        let probe_limit_is_configured = std::env::var_os("PROBE_SEMAPHORE_LIMIT").is_some();
        let background_budget_is_configured = std::env::var_os("BACKGROUND_WORK_BUDGET").is_some();

        let mut config: Self = config::Config::builder()
            .add_source(
                config::Environment::default()
                    .separator("__")
                    .try_parsing(true),
            )
            .build()?
            .try_deserialize()?;
        config.database_max_connections = config.database_max_connections.clamp(2, 200);
        config.scan_delete_protect_max_ratio_percent =
            config.scan_delete_protect_max_ratio_percent.min(100);
        config.hardware_acceleration =
            normalize_hardware_acceleration(&config.hardware_acceleration);
        let available_cpus = available_logical_cpus();
        config.probe_semaphore_limit = effective_probe_semaphore_limit(
            probe_limit_is_configured.then_some(config.probe_semaphore_limit),
            available_cpus,
        );
        config.background_work_budget = effective_background_work_budget(
            background_budget_is_configured.then_some(config.background_work_budget),
            available_cpus,
        );
        config.discovery_advertise_url = config
            .discovery_advertise_url
            .map(|url| url.trim().trim_end_matches('/').to_string())
            .filter(|url| !url.is_empty());
        if !server_id_is_configured()
            && let Some(server_id) = load_or_create_server_id(&config.config_dir)
        {
            config.server_id = server_id;
        }
        config.server_id = canonical_server_id(config.server_id);
        Ok(config)
    }
}

fn server_id_is_configured() -> bool {
    std::env::var("SERVER_ID")
        .ok()
        .map(|value| !value.trim().is_empty())
        .unwrap_or(false)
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
    "linger:v1".to_string()
}
fn default_ffmpeg_path() -> PathBuf {
    PathBuf::from("/usr/local/bin/ffmpeg")
}
fn default_ffprobe_path() -> PathBuf {
    PathBuf::from("/usr/local/bin/ffprobe")
}
fn default_transcode_dir() -> PathBuf {
    PathBuf::from("/tmp/linger/transcodes")
}
fn default_cache_dir() -> PathBuf {
    PathBuf::from("/tmp/linger/cache")
}
fn default_config_dir() -> PathBuf {
    PathBuf::from("/tmp/linger/config")
}
fn default_data_dir() -> PathBuf {
    PathBuf::from("/tmp/linger/data")
}
fn default_io_semaphore() -> usize {
    50
}
fn default_probe_semaphore() -> usize {
    10
}

/// Return the CPU capacity available to this process. `available_parallelism`
/// accounts for container CPU quotas where the platform exposes them.
pub fn available_logical_cpus() -> usize {
    std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(1)
}

/// Media probing can briefly use a full CPU while libavformat inspects a
/// container. The automatic default uses half the CPUs. An administrator who
/// explicitly configures a ceiling can use more capacity, while one logical
/// CPU remains reserved for the database, request handling, and playback.
pub fn effective_probe_semaphore_limit(
    configured_limit: Option<usize>,
    available_cpus: usize,
) -> usize {
    let available_cpus = available_cpus.max(1);
    match configured_limit.filter(|limit| *limit > 0) {
        Some(configured_limit) => configured_limit
            .max(1)
            .min(available_cpus.saturating_sub(1).max(1)),
        None => (available_cpus / 2).max(1),
    }
}

/// Shared concurrency budget across heavy background pipelines (library scan
/// probes, preview/chapter extraction, and intro marker fingerprinting).
/// Defaults to half the available CPUs so foreground browsing and playback
/// always retain headroom; explicit values stay capped at `cpus - 1`.
pub fn effective_background_work_budget(
    configured_budget: Option<usize>,
    available_cpus: usize,
) -> usize {
    effective_probe_semaphore_limit(configured_budget, available_cpus)
}

fn default_discovery_enabled() -> bool {
    true
}
fn default_discovery_bind_addr() -> String {
    "0.0.0.0:7359".to_string()
}
fn default_max_transcodes() -> usize {
    5
}
fn default_hardware_acceleration() -> String {
    "none".to_string()
}

fn normalize_hardware_acceleration(value: &str) -> String {
    match value.trim().to_ascii_lowercase().as_str() {
        "auto" | "none" | "vaapi" | "qsv" | "nvenc" => value.trim().to_ascii_lowercase(),
        _ => "none".to_string(),
    }
}
fn default_debounce_secs() -> u64 {
    5
}
fn default_poll_interval() -> u64 {
    300
}
fn default_channel_buffer() -> usize {
    1000
}
fn default_scan_extract_media_info() -> bool {
    true
}
fn default_scan_delete_protect_min_items() -> usize {
    50
}
fn default_scan_delete_protect_max_ratio_percent() -> u8 {
    20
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
fn default_server_name() -> String {
    "Linger".to_string()
}

#[cfg(test)]
mod tests {
    use super::{
        default_hardware_acceleration, effective_background_work_budget,
        effective_probe_semaphore_limit, load_or_create_server_id, normalize_hardware_acceleration,
    };
    use std::sync::{Arc, Barrier};

    #[test]
    fn concurrent_first_start_publishes_one_stable_server_id() {
        let directory = std::env::temp_dir().join(format!(
            "linger-server-id-test-{}",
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
    fn probe_limit_uses_a_conservative_default_and_respects_explicit_ceiling() {
        assert_eq!(effective_probe_semaphore_limit(None, 1), 1);
        assert_eq!(effective_probe_semaphore_limit(None, 4), 2);
        assert_eq!(effective_probe_semaphore_limit(None, 8), 4);
        assert_eq!(effective_probe_semaphore_limit(Some(0), 8), 4);
        assert_eq!(effective_probe_semaphore_limit(Some(10), 4), 3);
        assert_eq!(effective_probe_semaphore_limit(Some(2), 32), 2);
        assert_eq!(effective_probe_semaphore_limit(Some(20), 8), 7);
        assert_eq!(effective_background_work_budget(None, 6), 3);
        assert_eq!(effective_background_work_budget(Some(10), 6), 5);
        assert_eq!(effective_background_work_budget(Some(2), 6), 2);
    }

    #[test]
    fn hardware_acceleration_is_opt_in() {
        assert_eq!(default_hardware_acceleration(), "none");
        assert_eq!(normalize_hardware_acceleration("unexpected"), "none");
        assert_eq!(normalize_hardware_acceleration("auto"), "auto");
    }
}
