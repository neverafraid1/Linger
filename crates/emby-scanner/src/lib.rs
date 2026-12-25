use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use emby_core::concurrency::lock_unpoisoned;
use tokio::io::AsyncWriteExt;

pub mod formats;
pub mod nfo;
pub mod nfo_writer;
pub mod provider_ids;
pub mod scanner;
pub mod watcher;

const RECENT_SELF_WRITE_TTL: Duration = Duration::from_secs(12);
const FULL_DIGEST_MAX_BYTES: usize = 256 * 1024;
const SAMPLE_SLICE_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy)]
struct SelfWriteRecord {
    byte_len: u64,
    digest: u64,
    recorded_at: Instant,
}

static RECENT_LINLANG_WRITES: LazyLock<Mutex<HashMap<PathBuf, SelfWriteRecord>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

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

/// Record a sidecar file written by Linlang so its delayed filesystem-watcher
/// echo is suppressed unless an external edit subsequently alters the file.
pub fn record_recent_linlang_write(path: &Path, bytes: &[u8]) {
    let now = Instant::now();
    let record = SelfWriteRecord {
        byte_len: bytes.len() as u64,
        digest: sample_bytes_digest(bytes),
        recorded_at: now,
    };
    let mut writes = lock_unpoisoned(&RECENT_LINLANG_WRITES);
    writes.retain(|_, existing| now.duration_since(existing.recorded_at) <= RECENT_SELF_WRITE_TTL);
    writes.insert(path.to_path_buf(), record);
}

/// Remove a self-write reservation after a failed write or rename.
pub fn remove_recent_linlang_write(path: &Path) {
    lock_unpoisoned(&RECENT_LINLANG_WRITES).remove(path);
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
        let mut writes = lock_unpoisoned(&RECENT_LINLANG_WRITES);
        if writes.is_empty() {
            return false;
        }
        lookup_recent_write_record(&mut writes, path, now)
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
                lookup_recent_write_record(&mut writes, &alt, now)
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
    if lock_unpoisoned(&RECENT_LINLANG_WRITES).is_empty() {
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
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(fallback_name);
    let temporary_path = path.with_file_name(format!(
        ".{file_name}.linlang-{}.tmp",
        uuid::Uuid::new_v4().simple()
    ));
    let result = async {
        let mut file = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary_path)
            .await?;
        file.write_all(bytes).await?;
        file.flush().await?;
        drop(file);
        record_recent_linlang_write(path, bytes);
        tokio::fs::rename(&temporary_path, path).await
    }
    .await;
    match &result {
        Ok(()) => {
            record_recent_linlang_write(path, bytes);
            if let Ok(Ok(canonical)) =
                tokio::time::timeout(Duration::from_millis(100), tokio::fs::canonicalize(path))
                    .await
                && canonical != path
            {
                record_recent_linlang_write(&canonical, bytes);
            }
        }
        Err(_) => {
            remove_recent_linlang_write(path);
            let _ = tokio::fs::remove_file(&temporary_path).await;
        }
    }
    result
}
