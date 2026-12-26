//! Shared thumbnail filters and Vulkan fallback cooldown.

use std::path::Path;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};

pub(crate) const VULKAN_RETRY_COOLDOWN_SECS: u64 = 300;

static VULKAN_CLOCK_START: LazyLock<std::time::Instant> = LazyLock::new(std::time::Instant::now);

pub(crate) struct VulkanCooldown {
    retry_after_secs: AtomicU64,
}

impl VulkanCooldown {
    pub(crate) const fn new() -> Self {
        Self {
            retry_after_secs: AtomicU64::new(0),
        }
    }

    pub(crate) fn is_in_cooldown_at(&self, now_secs: u64) -> bool {
        now_secs < self.retry_after_secs.load(Ordering::Relaxed)
    }

    pub(crate) fn record_failure_at(&self, now_secs: u64) {
        self.retry_after_secs.store(
            now_secs.saturating_add(VULKAN_RETRY_COOLDOWN_SECS),
            Ordering::Relaxed,
        );
    }
}

static VULKAN_TONEMAP_COOLDOWN: VulkanCooldown = VulkanCooldown::new();

fn vulkan_monotonic_now_secs() -> u64 {
    // Offset by 1 so `0` always represents "no active failure cooldown".
    VULKAN_CLOCK_START.elapsed().as_secs().saturating_add(1)
}

pub(crate) fn is_vulkan_tonemap_disabled() -> bool {
    VULKAN_TONEMAP_COOLDOWN.is_in_cooldown_at(vulkan_monotonic_now_secs())
}

pub(crate) fn mark_vulkan_tonemap_disabled() {
    VULKAN_TONEMAP_COOLDOWN.record_failure_at(vulkan_monotonic_now_secs());
}

pub(crate) async fn has_vulkan_gpu_node_at(nvidiactl: &Path, dri_dir: &Path) -> bool {
    if tokio::fs::try_exists(nvidiactl).await.unwrap_or(false) {
        return true;
    }
    let Ok(mut entries) = tokio::fs::read_dir(dri_dir).await else {
        return false;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        if entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with("renderD") && name.len() > "renderD".len())
        {
            return true;
        }
    }
    false
}

pub(crate) async fn can_attempt_vulkan_tonemap() -> bool {
    !is_vulkan_tonemap_disabled()
        && has_vulkan_gpu_node_at(Path::new("/dev/nvidiactl"), Path::new("/dev/dri")).await
}

pub(crate) fn is_hdr_video_stream_json(stream: &serde_json::Value) -> bool {
    let field_matches = |key: &str, pred: fn(&str) -> bool| -> bool {
        stream
            .get(key)
            .and_then(serde_json::Value::as_str)
            .is_some_and(|val| pred(&val.to_ascii_lowercase()))
    };

    if field_matches("color_transfer", |trc| {
        matches!(trc, "smpte2084" | "smpte428" | "arib-std-b67")
    }) {
        return true;
    }
    if field_matches("color_primaries", |pri| pri.starts_with("bt2020"))
        || field_matches("color_space", |spc| spc.starts_with("bt2020"))
    {
        return true;
    }
    if field_matches("codec_tag_string", |tag| {
        matches!(tag, "dvh1" | "dvhe" | "dvav" | "dav1")
    }) {
        return true;
    }
    if let Some(side_data) = stream
        .get("side_data_list")
        .and_then(serde_json::Value::as_array)
    {
        for entry in side_data {
            if entry.get("dv_profile").is_some() {
                return true;
            }
            if entry
                .get("side_data_type")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|kind| kind.to_ascii_lowercase().contains("dovi"))
            {
                return true;
            }
        }
    }
    false
}

pub(crate) fn ffprobe_json_has_hdr_video(json: &serde_json::Value) -> bool {
    json.get("streams")
        .and_then(serde_json::Value::as_array)
        .is_some_and(|streams| streams.iter().any(is_hdr_video_stream_json))
}

pub(crate) fn vulkan_libplacebo_tonemap_filter(width: i32, prefix: Option<&str>) -> String {
    let core = format!(
        "libplacebo=w={width}:h=-2:colorspace=bt709:color_primaries=bt709:color_trc=iec61966-2-1:range=pc:tonemapping=hable:apply_dolbyvision=1:format=yuvj420p"
    );
    match prefix {
        Some(pre) if !pre.is_empty() => format!("{pre},{core}"),
        _ => core,
    }
}

pub(crate) fn software_zscale_tonemap_filter(width: i32, prefix: Option<&str>) -> String {
    let core = format!(
        "zscale=t=linear:npl=100,format=gbrpf32le,zscale=p=bt709,tonemap=tonemap=hable:desat=0,zscale=t=bt709:m=bt709:r=pc,format=yuvj420p,scale={width}:-2:in_range=pc:out_range=pc"
    );
    match prefix {
        Some(pre) if !pre.is_empty() => format!("{pre},{core}"),
        _ => core,
    }
}

pub(crate) fn configure_vulkan(command: &mut tokio::process::Command, enabled: bool) {
    if enabled {
        command.args(["-init_hw_device", "vulkan=vk", "-filter_hw_device", "vk"]);
    }
}

/// A failed Vulkan attempt only triggers cooldown if a fallback actually succeeds.
pub(crate) async fn extract<F, Fut>(
    hdr: bool,
    width: i32,
    prefix: Option<&str>,
    plain: String,
    mut attempt: F,
) -> emby_core::error::AppResult<bool>
where
    F: FnMut(String, bool, bool) -> Fut,
    Fut: std::future::Future<Output = emby_core::error::AppResult<bool>>,
{
    let vulkan = hdr && can_attempt_vulkan_tonemap().await;
    if vulkan && attempt(vulkan_libplacebo_tonemap_filter(width, prefix), true, false).await? {
        return Ok(true);
    }
    let tonemapped =
        hdr && attempt(software_zscale_tonemap_filter(width, prefix), false, false).await?;
    let success = tonemapped || attempt(plain, false, true).await?;
    if vulkan && success {
        mark_vulkan_tonemap_disabled();
    }
    Ok(success)
}
