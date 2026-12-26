use super::*;

/// Return candidate sibling `-mediainfo.json` sidecar paths for any media file
/// (`.strm` or local/mounted video file).
pub fn mediainfo_sidecar_candidates(media_path: &Path) -> Vec<PathBuf> {
    let Some(parent) = media_path.parent() else {
        return Vec::new();
    };
    let mut candidates = Vec::with_capacity(3);
    if let Some(stem) = media_path.file_stem().and_then(|s| s.to_str())
        && !stem.is_empty()
    {
        candidates.push(parent.join(format!("{stem}-mediainfo.json")));
        candidates.push(parent.join(format!("{stem}.mediainfo.json")));
    }
    if let Some(file_name) = media_path.file_name().and_then(|s| s.to_str())
        && !file_name.is_empty()
    {
        candidates.push(parent.join(format!("{file_name}-mediainfo.json")));
    }
    candidates
}

fn is_strm_path(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("strm"))
}

/// Build the central mirrored `-mediainfo.json` path under `{data_dir}/mediainfo/...`
/// for a media or `.strm` path, stripping root/parent traversal segments.
pub fn central_mediainfo_sidecar_path(data_dir: &Path, media_path: &Path) -> Option<PathBuf> {
    let stem = media_path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())?;
    let mut out = data_dir.join("mediainfo");
    if let Some(parent) = media_path.parent() {
        for component in parent.components() {
            if let std::path::Component::Normal(segment) = component {
                out.push(segment);
            }
        }
    }
    out.push(format!("{stem}-mediainfo.json"));
    Some(out)
}

/// Attempt to load pre-computed technical media info from a sibling
/// `-mediainfo.json` sidecar or the central `{data_dir}/mediainfo/...` mirror
/// without opening or probing the media target.
///
/// Supports StrmAssistant root-array `[ { "MediaSourceInfo": ... } ]`,
/// Emby `MediaSources` / `MediaSourceInfo` JSON, and raw `ffprobe` JSON.
/// For local non-`.strm` video files, verifies that the cached byte size matches
/// the current file size on disk so replaced files are automatically re-probed.
pub async fn probe_mediainfo_sidecar(
    media_path: &Path,
    resolved_target: &str,
    central_data_dir: Option<&Path>,
) -> Option<ProbeResult> {
    probe_mediainfo_sidecar_with_hints(media_path, resolved_target, central_data_dir, None, None)
        .await
}

async fn sidecar_io<T>(operation: impl Future<Output = std::io::Result<T>>) -> std::io::Result<T> {
    tokio::time::timeout(std::time::Duration::from_secs(15), operation)
        .await
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "MediaInfo I/O timed out"))?
}

async fn read_mediainfo_sidecar(candidate: &Path) -> std::io::Result<Option<Vec<u8>>> {
    use tokio::io::AsyncReadExt;

    let meta = tokio::fs::metadata(candidate).await?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_MEDIAINFO_SIDECAR_BYTES {
        tracing::warn!(
            path = %candidate.display(),
            bytes = meta.len(),
            "Ignoring invalid mediainfo sidecar file"
        );
        return Ok(None);
    }
    let file = tokio::fs::File::open(candidate).await?;
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(MAX_MEDIAINFO_SIDECAR_BYTES + 1)
        .read_to_end(&mut bytes)
        .await?;
    Ok((bytes.len() as u64 <= MAX_MEDIAINFO_SIDECAR_BYTES).then_some(bytes))
}

async fn local_media_size(path: &Path) -> std::io::Result<Option<i64>> {
    let meta = tokio::fs::metadata(path).await?;
    Ok(i64::try_from(meta.len())
        .ok()
        .filter(|size| meta.is_file() && *size > 0))
}

fn collect_mediainfo_candidates(
    media_path: &Path,
    central_data_dir: Option<&Path>,
    known_sibling_sidecar: Option<Option<&Path>>,
) -> Vec<std::path::PathBuf> {
    let mut candidates = match known_sibling_sidecar {
        Some(Some(path)) => vec![path.to_path_buf()],
        Some(None) => Vec::new(),
        None => mediainfo_sidecar_candidates(media_path),
    };
    if let Some(data_dir) = central_data_dir
        && let Some(central) = central_mediainfo_sidecar_path(data_dir, media_path)
        && !candidates.contains(&central)
    {
        candidates.push(central);
    }
    candidates
}

enum SidecarReadOutcome {
    Bytes(Vec<u8>),
    Skip,
    Retry,
    TimedOut,
}

async fn read_mediainfo_candidate(candidate: &Path) -> SidecarReadOutcome {
    match sidecar_io(read_mediainfo_sidecar(candidate)).await {
        Ok(Some(bytes)) => SidecarReadOutcome::Bytes(bytes),
        Ok(None) => SidecarReadOutcome::Skip,
        Err(error) if error.kind() == std::io::ErrorKind::TimedOut => {
            tracing::warn!(path = %candidate.display(), %error, "Sidecar read timed out");
            SidecarReadOutcome::TimedOut
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => SidecarReadOutcome::Skip,
        Err(error) => {
            tracing::warn!(
                path = %candidate.display(),
                %error,
                "Failed to read mediainfo sidecar"
            );
            SidecarReadOutcome::Retry
        }
    }
}

/// Hint-aware variant of [`probe_mediainfo_sidecar`] used by directory scanners
/// to avoid redundant `stat` syscalls on FUSE / cloud-drive mounts when the
/// directory walk already determined which sibling sidecar (if any) exists.
pub async fn probe_mediainfo_sidecar_with_hints(
    media_path: &Path,
    resolved_target: &str,
    central_data_dir: Option<&Path>,
    known_sibling_sidecar: Option<Option<&Path>>,
    known_local_file_size: Option<i64>,
) -> Option<ProbeResult> {
    match lookup_sidecar(
        media_path,
        resolved_target,
        central_data_dir,
        known_sibling_sidecar,
        known_local_file_size,
    )
    .await
    {
        SidecarLookup::Found(result) => Some(*result),
        SidecarLookup::Missing | SidecarLookup::Retry => None,
    }
}

pub enum SidecarLookup {
    Found(Box<ProbeResult>),
    Missing,
    Retry,
}

pub async fn lookup_sidecar(
    media_path: &Path,
    resolved_target: &str,
    central_data_dir: Option<&Path>,
    known_sibling_sidecar: Option<Option<&Path>>,
    known_local_file_size: Option<i64>,
) -> SidecarLookup {
    let candidates =
        collect_mediainfo_candidates(media_path, central_data_dir, known_sibling_sidecar);
    if candidates.is_empty() {
        return SidecarLookup::Missing;
    }

    let is_strm = is_strm_path(media_path);
    let mut local_disk_size = known_local_file_size.filter(|size| *size > 0);
    let mut local_size_checked = is_strm || local_disk_size.is_some();

    let mut retry = false;
    for candidate in candidates {
        let raw = match read_mediainfo_candidate(&candidate).await {
            SidecarReadOutcome::Bytes(bytes) => bytes,
            SidecarReadOutcome::Skip => continue,
            SidecarReadOutcome::Retry => {
                retry = true;
                continue;
            }
            SidecarReadOutcome::TimedOut => return SidecarLookup::Retry,
        };
        let result = match parse_mediainfo_sidecar(&raw, resolved_target) {
            Ok(result) => result,
            Err(reason) => {
                tracing::warn!(
                    path = %candidate.display(),
                    %reason,
                    "Ignoring invalid mediainfo sidecar; falling back to probe"
                );
                continue;
            }
        };
        if !local_size_checked {
            local_size_checked = true;
            local_disk_size = match sidecar_io(local_media_size(media_path)).await {
                Ok(size) => size,
                Err(error) if error.kind() == std::io::ErrorKind::TimedOut => {
                    return SidecarLookup::Retry;
                }
                Err(_) => None,
            };
        }
        if let (Some(disk_size), Some(cached_size)) = (
            local_disk_size,
            result.source_info.size.filter(|size| *size > 0),
        ) && disk_size != cached_size
        {
            tracing::debug!(
                path = %candidate.display(),
                disk_size,
                cached_size,
                "Ignoring stale mediainfo sidecar after local file size change"
            );
            continue;
        }
        return SidecarLookup::Found(Box::new(result));
    }
    if retry {
        SidecarLookup::Retry
    } else {
        SidecarLookup::Missing
    }
}

/// Remove any centrally mirrored `-mediainfo.json` sidecar for `media_path`
/// under `{data_dir}/mediainfo/...` (e.g. when a file is replaced or deleted).
pub async fn delete_central_mediainfo_sidecar(data_dir: &Path, media_path: &Path) {
    let Some(path) = central_mediainfo_sidecar_path(data_dir, media_path) else {
        return;
    };
    if let Err(error) = sidecar_io(tokio::fs::remove_file(&path)).await
        && error.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(
            path = %path.display(),
            %error,
            "Failed to remove stale central mediainfo sidecar"
        );
    }
}

/// Atomically persist a probed `ProbeResult` as a StrmAssistant-compatible
/// `-mediainfo.json` file (`[{ "MediaSourceInfo": { ... } }]`).
pub async fn persist_mediainfo_sidecar(
    mode: emby_core::state::MediaInfoPersistMode,
    data_dir: &Path,
    media_path: &Path,
    probe_result: &ProbeResult,
) -> Result<Option<PathBuf>, std::io::Error> {
    use emby_core::state::MediaInfoPersistMode;
    use tokio::io::AsyncWriteExt;

    if mode == MediaInfoPersistMode::Off {
        return Ok(None);
    }

    if !probe_result.has_av_stream() {
        return Ok(None);
    }

    let target = match mode {
        MediaInfoPersistMode::Off => return Ok(None),
        MediaInfoPersistMode::Central => {
            let Some(path) = central_mediainfo_sidecar_path(data_dir, media_path) else {
                return Ok(None);
            };
            if let Some(parent) = path.parent() {
                sidecar_io(tokio::fs::create_dir_all(parent)).await?;
            }
            path
        }
        MediaInfoPersistMode::Alongside => {
            let Some(parent) = media_path.parent() else {
                return Ok(None);
            };
            let Some(stem) = media_path
                .file_stem()
                .and_then(|s| s.to_str())
                .filter(|s| !s.is_empty())
            else {
                return Ok(None);
            };
            parent.join(format!("{stem}-mediainfo.json"))
        }
    };

    // Never persist raw remote STRM URLs (which may contain expiring signed
    // query tokens or embedded credentials) into `-mediainfo.json` files.
    // On read, `parse_emby_media_source_sidecar` always binds `path` and
    // `protocol` from the live `resolved_target`.
    let mut sanitized_source = probe_result.source_info.clone();
    sanitized_source.path = Some(media_path.to_string_lossy().into_owned());
    sanitized_source.protocol = Some(MediaProtocol::File);
    sanitized_source.is_remote = is_strm_path(media_path);

    let payload = serde_json::json!([{
        "MediaSourceInfo": &sanitized_source
    }]);
    let bytes = serde_json::to_vec_pretty(&payload)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;

    let file_name = target
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("mediainfo.json");
    let temporary_path = target.with_file_name(format!(
        ".{file_name}.linlang-{}.tmp",
        uuid::Uuid::new_v4().simple()
    ));

    let write_result = sidecar_io(async {
        let mut file = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary_path)
            .await?;
        file.write_all(&bytes).await?;
        file.flush().await?;
        drop(file);
        tokio::fs::rename(&temporary_path, &target).await
    })
    .await;

    if let Err(error) = write_result {
        let _ = sidecar_io(tokio::fs::remove_file(&temporary_path)).await;
        return Err(error);
    }

    Ok(Some(target))
}
