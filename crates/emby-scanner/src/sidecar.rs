//! Publish NFO and artwork sidecars and suppress the matching watcher echoes.
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use emby_core::concurrency::lock_unpoisoned;
use tokio::io::AsyncWriteExt;

const RECENT_SELF_WRITE_TTL: Duration = Duration::from_secs(45);
const FULL_DIGEST_MAX_BYTES: usize = 256 * 1024;
const SAMPLE_SLICE_BYTES: usize = 64 * 1024;
static NEXT_SELF_WRITE_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy)]
struct SelfWriteRecord {
    write_id: u64,
    byte_len: u64,
    digest: u64,
    recorded_at: Instant,
}

#[derive(Default)]
struct RecentWrites {
    records: HashMap<PathBuf, SelfWriteRecord>,
    next_sweep: Option<Instant>,
}

impl RecentWrites {
    fn active(&mut self, now: Instant) -> &mut HashMap<PathBuf, SelfWriteRecord> {
        // Avoid scanning the entire library's write burst on each new file.
        if self.next_sweep.is_none_or(|deadline| now >= deadline) {
            self.records.retain(|_, record| {
                now.duration_since(record.recorded_at) <= RECENT_SELF_WRITE_TTL
            });
            self.next_sweep = Some(now + RECENT_SELF_WRITE_TTL);
        }
        &mut self.records
    }
}

static RECENT_LINLANG_WRITES: LazyLock<Mutex<RecentWrites>> = LazyLock::new(Default::default);

/// Returns `true` for temporary atomic-write staging files created by
/// [`atomic_write_bytes`] (e.g. `.movie.nfo.linlang-<uuid>.tmp` or `.linlang-*.tmp`).
pub fn is_linlang_atomic_temp_path(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            name.ends_with(".tmp")
                && (name.starts_with(".linlang-")
                    || (name.starts_with('.') && name.contains(".linlang-")))
        })
}

fn fnv1a_extend(mut hash: u64, bytes: &[u8]) -> u64 {
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn sample_bytes_digest(bytes: &[u8]) -> u64 {
    let mut hash = fnv1a_extend(0xcbf2_9ce4_8422_2325, &(bytes.len() as u64).to_le_bytes());
    if bytes.len() <= FULL_DIGEST_MAX_BYTES {
        return fnv1a_extend(hash, bytes);
    }
    let mid = bytes.len() / 2 - SAMPLE_SLICE_BYTES / 2;
    hash = fnv1a_extend(hash, &bytes[..SAMPLE_SLICE_BYTES]);
    hash = fnv1a_extend(hash, &bytes[mid..mid + SAMPLE_SLICE_BYTES]);
    fnv1a_extend(hash, &bytes[bytes.len() - SAMPLE_SLICE_BYTES..])
}

// runtime-guard: allow-blocking(notify-callback-and-spawn-blocking-self-write-check)
fn sample_file_digest_sync(path: &Path, expected_len: u64) -> Option<u64> {
    let mut file = std::fs::File::open(path).ok()?;
    if file.metadata().ok()?.len() != expected_len {
        return None;
    }
    let len = usize::try_from(expected_len).ok()?;
    let mut hash = fnv1a_extend(0xcbf2_9ce4_8422_2325, &expected_len.to_le_bytes());
    if len <= FULL_DIGEST_MAX_BYTES {
        let mut buf = Vec::with_capacity(len);
        (&mut file)
            .take(expected_len.saturating_add(1))
            .read_to_end(&mut buf)
            .ok()?;
        if buf.len() != len {
            return None;
        }
        return Some(fnv1a_extend(hash, &buf));
    }
    let mid = len / 2 - SAMPLE_SLICE_BYTES / 2;
    let mut slice = vec![0_u8; SAMPLE_SLICE_BYTES];
    for offset in [0, mid, len - SAMPLE_SLICE_BYTES] {
        file.seek(SeekFrom::Start(offset as u64)).ok()?;
        file.read_exact(&mut slice).ok()?;
        hash = fnv1a_extend(hash, &slice);
    }
    Some(hash)
}

fn lookup_recent_write_record(
    writes: &mut HashMap<PathBuf, SelfWriteRecord>,
    path: &Path,
    now: Instant,
) -> Option<SelfWriteRecord> {
    let record = *writes.get(path)?;
    if now.duration_since(record.recorded_at) <= RECENT_SELF_WRITE_TTL {
        Some(record)
    } else {
        writes.remove(path);
        None
    }
}

/// Synchronous check used on the native `notify` callback thread (and inside
/// `spawn_blocking`). Performs zero syscalls when `path` was not recently
/// written by Linlang, and verifies current file length + content digest on hit
/// so immediate external modifications are never suppressed.
// runtime-guard: allow-blocking(notify-callback-and-spawn-blocking-self-write-check)
pub fn is_recent_linlang_self_write_sync(path: &Path) -> bool {
    let now = Instant::now();
    let candidate = {
        let mut registry = lock_unpoisoned(&RECENT_LINLANG_WRITES);
        let writes = registry.active(now);
        if writes.is_empty() {
            return false;
        }
        lookup_recent_write_record(writes, path, now)
    };
    let record = match candidate {
        Some(record) => Some(record),
        None => {
            let canonical_alt = path
                .parent()
                .and_then(|parent| std::fs::canonicalize(parent).ok())
                .zip(path.file_name())
                .map(|(dir, name)| dir.join(name));
            canonical_alt.and_then(|alt| {
                let mut writes = lock_unpoisoned(&RECENT_LINLANG_WRITES);
                lookup_recent_write_record(writes.active(now), &alt, now)
            })
        }
    };
    let Some(record) = record else {
        return false;
    };
    sample_file_digest_sync(path, record.byte_len) == Some(record.digest)
}

/// Async counterpart of [`is_recent_linlang_self_write_sync`] for Tokio tasks.
pub async fn was_recently_written_by_linlang(path: &Path) -> bool {
    if lock_unpoisoned(&RECENT_LINLANG_WRITES)
        .active(Instant::now())
        .is_empty()
    {
        return false;
    }
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || is_recent_linlang_self_write_sync(&path))
        .await
        .unwrap_or(false)
}

/// Replace a sidecar by renaming a fully written temporary file in the same directory.
pub async fn atomic_write_bytes(
    path: &Path,
    bytes: &[u8],
    fallback_name: &str,
) -> std::io::Result<()> {
    publish(path, bytes, fallback_name, PublishMode::Replace).await
}

/// Publish only when no artwork exists. A pre-existing file remains untouched.
pub async fn create_sidecar_if_absent(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    publish(path, bytes, "artwork", PublishMode::Create).await
}

enum PublishMode {
    Create,
    Replace,
}

async fn write_new(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .await?;
    let result = async {
        file.write_all(bytes).await?;
        file.flush().await
    }
    .await;
    drop(file);
    if result.is_err() {
        let _ = tokio::fs::remove_file(path).await;
    }
    result
}

async fn publish_new(temp: &Path, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::ErrorKind;
    let linked = tokio::fs::hard_link(temp, path).await;
    if let Err(error) = &linked
        && matches!(
            error.kind(),
            ErrorKind::Unsupported
                | ErrorKind::PermissionDenied
                | ErrorKind::InvalidInput
                | ErrorKind::CrossesDevices
        )
    {
        // Network/union mounts may not implement links. create_new still protects user files.
        return write_new(path, bytes).await;
    }
    linked
}

async fn publish(
    path: &Path,
    bytes: &[u8],
    fallback_name: &str,
    mode: PublishMode,
) -> std::io::Result<()> {
    if matches!(mode, PublishMode::Create) && tokio::fs::try_exists(path).await.unwrap_or(false) {
        return Ok(());
    }
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(fallback_name);
    let temp = path.with_file_name(format!(
        ".{name}.linlang-{}.tmp",
        uuid::Uuid::new_v4().simple()
    ));
    write_new(&temp, bytes).await?;

    let mut record = SelfWriteRecord {
        write_id: NEXT_SELF_WRITE_ID.fetch_add(1, Ordering::Relaxed),
        byte_len: bytes.len() as u64,
        digest: sample_bytes_digest(bytes),
        recorded_at: Instant::now(),
    };
    let previous = lock_unpoisoned(&RECENT_LINLANG_WRITES)
        .active(record.recorded_at)
        .insert(path.to_path_buf(), record);
    let result = match mode {
        PublishMode::Replace => tokio::fs::rename(&temp, path).await,
        PublishMode::Create => publish_new(&temp, path, bytes).await,
    };
    if result.is_err() || matches!(mode, PublishMode::Create) {
        let _ = tokio::fs::remove_file(&temp).await;
    }
    if let Err(error) = result {
        let mut registry = lock_unpoisoned(&RECENT_LINLANG_WRITES);
        if registry
            .records
            .get(path)
            .is_some_and(|current| current.write_id == record.write_id)
        {
            match previous {
                Some(previous) => {
                    registry.records.insert(path.to_path_buf(), previous);
                }
                None => {
                    registry.records.remove(path);
                }
            }
        }
        if matches!(mode, PublishMode::Create) && error.kind() == std::io::ErrorKind::AlreadyExists
        {
            return Ok(());
        }
        return Err(error);
    }
    let canonical =
        tokio::time::timeout(Duration::from_millis(100), tokio::fs::canonicalize(path)).await;
    record.recorded_at = Instant::now();
    let mut registry = lock_unpoisoned(&RECENT_LINLANG_WRITES);
    let records = registry.active(record.recorded_at);
    records.insert(path.to_path_buf(), record);
    if let Ok(Ok(canonical)) = canonical
        && canonical != path
    {
        records.insert(canonical, record);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn existing_artwork_is_never_claimed_by_a_skipped_write() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("poster.jpg");
        tokio::fs::write(&path, b"same").await?;
        create_sidecar_if_absent(&path, b"same").await?;
        assert!(!was_recently_written_by_linlang(&path).await);
        atomic_write_bytes(&path, b"ours", "poster").await?;
        create_sidecar_if_absent(&path, b"skip").await?;
        assert!(was_recently_written_by_linlang(&path).await);
        tokio::fs::write(&path, b"user").await?;
        assert!(!was_recently_written_by_linlang(&path).await);
        Ok(())
    }

    #[tokio::test]
    async fn concurrent_create_sidecar_keeps_winning_self_write_record() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        for idx in 0..16 {
            let path = dir.path().join(format!("race-{idx}.jpg"));
            let (r1, r2) = tokio::join!(
                create_sidecar_if_absent(&path, b"artwork-bytes-a"),
                create_sidecar_if_absent(&path, b"artwork-bytes-b"),
            );
            r1?;
            r2?;
            assert!(
                was_recently_written_by_linlang(&path).await,
                "losing AlreadyExists writer must never erase winning self-write echo record"
            );
        }
        Ok(())
    }
}
