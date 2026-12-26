//! Playback prefetch service: warms head + tail on playback start, next video
//! file head at >= 90% progress, and cancels/closes cloud readers when the last
//! active playback instance stops.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::Utc;

use crate::{
    client::CloudDriveClient,
    config::CloudDriveConfig,
    models::{DirectPlaybackResultDto, PrefetchStatusDto},
    path::PathFormat,
    proto::{ByteRange, PrefetchFileRangesRequest},
};

/// Tail window — enough for MKV cues / a trailing MP4 moov atom (matches official plugin).
pub const TAIL_BYTES: u64 = 4 * 1024 * 1024;
/// Hints expire on their own so a crashed player cannot pin them forever (matches official plugin).
pub const HINT_TTL_SECONDS: u32 = 3600;
pub const NEXT_FILE_THRESHOLD: f64 = 0.90;
/// Client-direct opt-out TTL (matches official plugin).
pub const DIRECT_TTL: Duration = Duration::from_secs(12 * 3600);
pub const STALE_SESSION_TTL: Duration = Duration::from_secs(2 * 3600);
const MAX_RECENT_ENTRIES: usize = 20;
const MAX_NEXT_HINT_ATTEMPTS: u8 = 3;
const MAX_VIDEO_SIBLINGS_SCAN: usize = 50_000;

const VIDEO_EXTENSIONS: &[&str] = &[
    "mp4", "m4v", "mkv", "avi", "wmv", "mov", "flv", "f4v", "ts", "m2ts", "mts", "mpg", "mpeg",
    "m2v", "vob", "divx", "xvid", "rm", "rmvb", "3gp", "3g2", "ogv", "webm", "asf", "iso", "img",
];

fn is_video_filename(name: &str) -> bool {
    let Some((_, ext)) = name.rsplit_once('.') else {
        return false;
    };
    VIDEO_EXTENSIONS
        .iter()
        .any(|candidate| ext.eq_ignore_ascii_case(candidate))
}

/// Natural case-insensitive filename comparison so `S01E9.mkv` sorts before `S01E10.mkv`.
fn natural_cmp(a: &str, b: &str) -> Ordering {
    let a = a.as_bytes();
    let b = b.as_bytes();
    let (mut i, mut j) = (0usize, 0usize);

    while i < a.len() && j < b.len() {
        if a[i].is_ascii_digit() && b[j].is_ascii_digit() {
            let a_start = i;
            while i < a.len() && a[i].is_ascii_digit() {
                i += 1;
            }
            let b_start = j;
            while j < b.len() && b[j].is_ascii_digit() {
                j += 1;
            }
            let a_num = &a[a_start..i];
            let b_num = &b[b_start..j];
            let a_trimmed = trim_leading_zeros(a_num);
            let b_trimmed = trim_leading_zeros(b_num);
            let ord = a_trimmed
                .len()
                .cmp(&b_trimmed.len())
                .then_with(|| a_trimmed.cmp(b_trimmed))
                .then_with(|| a_num.len().cmp(&b_num.len()));
            if ord != Ordering::Equal {
                return ord;
            }
        } else {
            let ca = a[i].to_ascii_lowercase();
            let cb = b[j].to_ascii_lowercase();
            if ca != cb {
                return ca.cmp(&cb);
            }
            i += 1;
            j += 1;
        }
    }

    a.len().cmp(&b.len())
}

fn trim_leading_zeros(digits: &[u8]) -> &[u8] {
    let first_non_zero = digits
        .iter()
        .position(|&b| b != b'0')
        .unwrap_or(digits.len().saturating_sub(1));
    &digits[first_non_zero..]
}

fn head_bytes(cfg: &CloudDriveConfig) -> u64 {
    u64::try_from(cfg.prefetch_head_megabytes.max(1)).unwrap_or(1) * 1024 * 1024
}

fn build_start_ranges(size: i64, head: u64) -> Vec<ByteRange> {
    if size <= 0 {
        return vec![ByteRange {
            start: 0,
            length: head,
        }];
    }
    let total = size as u64;
    let first_len = head.min(total);
    let mut ranges = vec![ByteRange {
        start: 0,
        length: first_len,
    }];
    if total > head.saturating_add(TAIL_BYTES) {
        ranges.push(ByteRange {
            start: total - TAIL_BYTES,
            length: TAIL_BYTES,
        });
    } else if total > first_len {
        ranges.push(ByteRange {
            start: first_len,
            length: total - first_len,
        });
    }
    ranges
}

/// Identifies a single playback instance within an authenticated Emby session.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PlaybackInstanceKey {
    pub auth_session_id: String,
    pub play_session_id: String,
}

impl PlaybackInstanceKey {
    pub fn new(auth_session_id: impl Into<String>, play_session_id: Option<&str>) -> Self {
        Self {
            auth_session_id: auth_session_id.into(),
            play_session_id: play_session_id
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("")
                .to_string(),
        }
    }
}

/// At most one next-file request per playing instance. The attempt budget
/// belongs to the hint itself, not to periodic playback heartbeats.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NextHint {
    Ready(u8),
    InFlight(u8),
    Done,
}

impl NextHint {
    fn begin(&mut self) -> bool {
        let Self::Ready(remaining) = *self else {
            return false;
        };
        *self = Self::InFlight(remaining);
        true
    }

    fn failed(&mut self) {
        if let Self::InFlight(remaining) = *self {
            *self = if remaining > 1 {
                Self::Ready(remaining - 1)
            } else {
                Self::Done
            };
        }
    }
}

struct ActivePlaybackInstance {
    generation: u64,
    canon_server_path: String,
    cloud_path: Option<String>,
    last_seen: Instant,
    next_hint: NextHint,
}

#[derive(Debug, Clone)]
pub(crate) struct StartedPlaybackToken {
    pub(crate) key: PlaybackInstanceKey,
    pub(crate) canon_path: String,
    pub(crate) generation: u64,
    pub(crate) released_previous_cloud: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct ProgressAction {
    pub(crate) key: PlaybackInstanceKey,
    pub(crate) canon_path: String,
    pub(crate) generation: u64,
    pub(crate) cached_cloud_path: Option<String>,
    pub(crate) trigger_next_hint: bool,
    pub(crate) released_previous_cloud: Option<String>,
}

#[derive(Default)]
struct PrefetchState {
    next_gen: u64,
    /// Active server-served playback instances keyed by `(auth_session_id, play_session_id)`.
    instances: HashMap<PlaybackInstanceKey, ActivePlaybackInstance>,
    /// `(auth_session_id, canonical_server_path) -> registered_at` session-scoped direct opt-outs.
    direct: HashMap<(String, String), Instant>,
    starts: i64,
    next_file_hints: i64,
    readers_closed: i64,
    direct_skips: i64,
    last_error: Option<String>,
    recent: VecDeque<String>,
}

impl PrefetchState {
    fn next_generation(&mut self) -> u64 {
        self.next_gen = self.next_gen.wrapping_add(1).max(1);
        self.next_gen
    }

    fn is_current_instance(&self, key: &PlaybackInstanceKey, generation: u64) -> bool {
        self.instances
            .get(key)
            .is_some_and(|inst| inst.generation == generation)
    }

    fn current_instance_mut(
        &mut self,
        key: &PlaybackInstanceKey,
        generation: u64,
    ) -> Option<&mut ActivePlaybackInstance> {
        self.instances
            .get_mut(key)
            .filter(|inst| inst.generation == generation)
    }

    fn remove_instance_if_current(&mut self, key: &PlaybackInstanceKey, generation: u64) {
        if self.is_current_instance(key, generation) {
            self.instances.remove(key);
        }
    }

    fn record(&mut self, entry: String) {
        let stamped = format!("{}  {entry}", Utc::now().format("%H:%M:%S"));
        self.recent.push_back(stamped);
        while self.recent.len() > MAX_RECENT_ENTRIES {
            self.recent.pop_front();
        }
    }

    fn sweep_direct(&mut self, now: Instant) {
        self.direct
            .retain(|_, registered_at| now.saturating_duration_since(*registered_at) <= DIRECT_TTL);
    }

    fn is_direct(&mut self, auth_session_id: &str, canon_path: &str, now: Instant) -> bool {
        let key = (auth_session_id.to_string(), canon_path.to_string());
        let Some(&registered_at) = self.direct.get(&key) else {
            return false;
        };
        if now.saturating_duration_since(registered_at) > DIRECT_TTL {
            self.direct.remove(&key);
            return false;
        }
        true
    }

    fn has_active_cloud_ref(&self, cloud_path: &str) -> bool {
        self.instances
            .values()
            .any(|inst| inst.cloud_path.as_deref() == Some(cloud_path))
    }

    fn collect_unreferenced(&self, candidates: Vec<String>) -> Vec<String> {
        let mut released = Vec::new();
        for cloud_path in candidates {
            if !self.has_active_cloud_ref(&cloud_path) && !released.contains(&cloud_path) {
                released.push(cloud_path);
            }
        }
        released
    }

    fn insert_or_replace_instance(
        &mut self,
        key: PlaybackInstanceKey,
        canon_path: String,
        now: Instant,
    ) -> (u64, Option<String>) {
        let generation = self.next_generation();
        // If a client re-emits Playing on the same `(auth_session_id,
        // play_session_id)` for the exact same file (e.g. seek/track-switch or
        // clients that omit PlaySessionId), retain its active cloud_path ref so
        // we never close the live CloudDrive2 reader mid-stream.
        let preserved_cloud_path = self
            .instances
            .get(&key)
            .filter(|old| old.canon_server_path == canon_path)
            .and_then(|old| old.cloud_path.clone());
        let prev = self.instances.insert(
            key,
            ActivePlaybackInstance {
                generation,
                canon_server_path: canon_path,
                cloud_path: preserved_cloud_path,
                last_seen: now,
                next_hint: NextHint::Ready(MAX_NEXT_HINT_ATTEMPTS),
            },
        );
        let released = prev
            .and_then(|old| old.cloud_path)
            .filter(|cp| !self.has_active_cloud_ref(cp));
        (generation, released)
    }

    fn release_keys<'a>(
        &mut self,
        keys: impl IntoIterator<Item = &'a PlaybackInstanceKey>,
    ) -> Vec<String> {
        let candidates = keys
            .into_iter()
            .filter_map(|key| self.instances.remove(key)?.cloud_path)
            .collect();
        self.collect_unreferenced(candidates)
    }

    fn release_session_instances(
        &mut self,
        auth_session_id: &str,
        canon_path: Option<&str>,
    ) -> Vec<String> {
        let keys: Vec<_> = self
            .instances
            .iter()
            .filter(|(key, inst)| {
                key.auth_session_id == auth_session_id
                    && canon_path.is_none_or(|path| inst.canon_server_path == path)
            })
            .map(|(key, _)| key.clone())
            .collect();
        self.release_keys(&keys)
    }

    fn release_stopped(
        &mut self,
        key: &PlaybackInstanceKey,
        canon_path: Option<&str>,
    ) -> Vec<String> {
        // Clear session-scoped direct marker for this session/path.
        match canon_path {
            Some(path) => {
                self.direct
                    .remove(&(key.auth_session_id.clone(), path.to_string()));
            }
            None => {
                self.direct
                    .retain(|(sid, _), _| sid != &key.auth_session_id);
            }
        }

        if key.play_session_id.is_empty() {
            return self.release_session_instances(&key.auth_session_id, canon_path);
        }

        // Always release the explicit ID first. A client may also have started
        // without a PlaySessionId and supplied one only on Stop.
        let fallback = canon_path.and_then(|path| {
            let fallback = PlaybackInstanceKey::new(&key.auth_session_id, None);
            self.instances
                .get(&fallback)
                .is_some_and(|inst| inst.canon_server_path == path)
                .then_some(fallback)
        });
        self.release_keys(std::iter::once(key).chain(fallback.as_ref()))
    }

    fn sweep_stale(&mut self, now: Instant) -> Vec<String> {
        self.sweep_direct(now);
        let expired_keys: Vec<PlaybackInstanceKey> = self
            .instances
            .iter()
            .filter(|&(_k, inst)| now.saturating_duration_since(inst.last_seen) > STALE_SESSION_TTL)
            .map(|(k, _inst)| k.clone())
            .collect();
        self.release_keys(&expired_keys)
    }

    fn drain_all_cloud_paths(&mut self) -> Vec<String> {
        self.direct.clear();
        let mut seen = HashSet::new();
        let mut clouds = Vec::new();
        for (_, inst) in self.instances.drain() {
            if let Some(cp) = inst.cloud_path
                && seen.insert(cp.clone())
            {
                clouds.push(cp);
            }
        }
        clouds
    }
}

#[derive(Default)]
pub struct PlaybackPrefetchService {
    state: Mutex<PrefetchState>,
    path_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl PlaybackPrefetchService {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock_for_cloud_path(&self, cloud_path: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.path_locks.lock().unwrap_or_else(|e| e.into_inner());
        Arc::clone(
            locks
                .entry(cloud_path.to_string())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
        )
    }

    fn prune_unused_path_locks(&self) {
        let mut locks = self.path_locks.lock().unwrap_or_else(|e| e.into_inner());
        locks.retain(|_, lock| Arc::strong_count(lock) > 1);
    }

    pub fn status(&self, cfg: &CloudDriveConfig) -> PrefetchStatusDto {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.sweep_direct(Instant::now());
        PrefetchStatusDto {
            enabled: cfg.enable_playback_prefetch,
            running: cfg.enable_playback_prefetch && cfg.is_configured(),
            head_megabytes: cfg.prefetch_head_megabytes,
            starts: guard.starts,
            next_file_hints: guard.next_file_hints,
            readers_closed: guard.readers_closed,
            direct_skips: guard.direct_skips,
            direct_paths: guard.direct.len(),
            last_error: guard.last_error.clone(),
            recent: guard.recent.iter().cloned().collect(),
        }
    }

    /// Publish the marker and detach matching instances in one critical section.
    /// None indicates an invalid path. Only the returned cloud paths need RPCs.
    pub(crate) fn begin_mark_direct(
        &self,
        auth_session_id: &str,
        server_path: &str,
        direct: bool,
    ) -> Option<Vec<String>> {
        let canon = PathFormat::canonical(server_path);
        if canon.is_empty() {
            return None;
        }

        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let key = (auth_session_id.to_string(), canon.clone());
        if !direct {
            guard.direct.remove(&key);
            guard.record(format!("direct off {canon}"));
            return Some(Vec::new());
        }

        let now = Instant::now();
        guard.sweep_direct(now);
        guard.direct.insert(key, now);
        guard.record(format!("direct {canon}"));
        Some(guard.release_session_instances(auth_session_id, Some(&canon)))
    }

    pub async fn mark_direct(
        &self,
        client: Option<&CloudDriveClient>,
        auth_session_id: &str,
        server_path: &str,
        direct: bool,
    ) -> DirectPlaybackResultDto {
        let Some(released) = self.begin_mark_direct(auth_session_id, server_path, direct) else {
            return DirectPlaybackResultDto {
                accepted: false,
                direct,
                error: Some("Path is required.".into()),
            };
        };
        if let Some(client) = client {
            self.complete_stopped(client, released).await;
        }
        DirectPlaybackResultDto {
            accepted: true,
            direct,
            error: None,
        }
    }

    /// Synchronously register a playback start before spawning any async RPC,
    /// guaranteeing deterministic ordering against a subsequent Stop.
    pub(crate) fn begin_start(
        &self,
        cfg: &CloudDriveConfig,
        key: PlaybackInstanceKey,
        server_path: &str,
    ) -> Option<StartedPlaybackToken> {
        if !cfg.enable_playback_prefetch || server_path.is_empty() {
            return None;
        }
        let canon = PathFormat::canonical(server_path);
        if canon.is_empty() {
            return None;
        }

        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        if guard.is_direct(&key.auth_session_id, &canon, now) {
            guard.direct_skips += 1;
            guard.record(format!("skip start (client-direct) {canon}"));
            return None;
        }
        let (generation, released_previous_cloud) =
            guard.insert_or_replace_instance(key.clone(), canon.clone(), now);
        Some(StartedPlaybackToken {
            key,
            canon_path: canon,
            generation,
            released_previous_cloud,
        })
    }

    pub(crate) async fn complete_start(
        &self,
        client: &CloudDriveClient,
        cfg: &CloudDriveConfig,
        token: StartedPlaybackToken,
    ) {
        if let Some(prev_cloud) = token.released_previous_cloud {
            self.cancel_and_close_if_unused(client, &prev_cloud).await;
        }

        let resolved = client.resolve_path(&token.canon_path).await;
        let Some(cloud_path) = resolved.cloud_path.filter(|_| resolved.found) else {
            // Remove unresolved instance if still same generation so failed resolves don't linger.
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.remove_instance_if_current(&token.key, token.generation);
            return;
        };

        // Attach resolved cloud_path ONLY if this instance was not stopped or marked direct while resolving.
        {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            if guard.is_direct(&token.key.auth_session_id, &token.canon_path, now) {
                guard.remove_instance_if_current(&token.key, token.generation);
                guard.direct_skips += 1;
                guard.record(format!("skip start (client-direct) {}", token.canon_path));
                return;
            }
            let Some(inst) = guard.current_instance_mut(&token.key, token.generation) else {
                return;
            };
            inst.cloud_path = Some(cloud_path.clone());
            inst.last_seen = now;
        }

        let path_lock = self.lock_for_cloud_path(&cloud_path);
        let _path_guard = path_lock.lock().await;

        // Re-check instance validity under the per-cloud-path mutex before sending the RPC.
        {
            let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !guard.is_current_instance(&token.key, token.generation) {
                return;
            }
        }

        let head = head_bytes(cfg);
        let request = PrefetchFileRangesRequest {
            path: cloud_path.clone(),
            ranges: build_start_ranges(resolved.size, head),
            priority: PrefetchFileRangesRequest::PRIORITY_HIGH,
            ttl_seconds: HINT_TTL_SECONDS,
            replace_existing: true,
        };

        match client.prefetch_file_ranges(&request).await {
            Ok(reply) => {
                let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                guard.starts += 1;
                guard.record(format!(
                    "start {cloud_path} (accepted {})",
                    reply.accepted_range_count
                ));
            }
            Err(error) => {
                let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                guard.last_error = Some(format!("prefetch start: {error}"));
            }
        }
    }

    #[cfg(test)]
    pub async fn on_playback_start(
        &self,
        client: &CloudDriveClient,
        cfg: &CloudDriveConfig,
        key: PlaybackInstanceKey,
        server_path: &str,
    ) {
        if let Some(token) = self.begin_start(cfg, key, server_path) {
            self.complete_start(client, cfg, token).await;
        }
    }

    /// Synchronously touch or idempotently register a playback instance on Progress
    /// (covering Progress-only clients and unknown-runtime items), and decide whether
    /// an async resolve or >= 90% next-file hint needs to run.
    pub(crate) fn begin_progress(
        &self,
        cfg: &CloudDriveConfig,
        key: PlaybackInstanceKey,
        server_path: &str,
        position_ticks: i64,
        run_time_ticks: Option<i64>,
    ) -> Option<ProgressAction> {
        if !cfg.enable_playback_prefetch || server_path.is_empty() {
            return None;
        }
        let canon = PathFormat::canonical(server_path);
        if canon.is_empty() {
            return None;
        }

        let past_threshold = run_time_ticks.is_some_and(|rt| {
            rt > 0
                && position_ticks > 0
                && (position_ticks as f64) / (rt as f64) >= NEXT_FILE_THRESHOLD
        });

        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        if guard.is_direct(&key.auth_session_id, &canon, now) {
            if past_threshold {
                guard.direct_skips += 1;
                guard.record(format!("skip next (client-direct) {canon}"));
            }
            return None;
        }

        let mut released_previous_cloud = None;
        let same_existing = guard
            .instances
            .get(&key)
            .is_some_and(|inst| inst.canon_server_path == canon);
        if !same_existing {
            let (_, released) = guard.insert_or_replace_instance(key.clone(), canon.clone(), now);
            released_previous_cloud = released;
        }

        let inst = guard.instances.get_mut(&key)?;
        inst.last_seen = now;
        let generation = inst.generation;
        let trigger_next_hint = past_threshold && inst.next_hint.begin();
        if inst.cloud_path.is_some() && !trigger_next_hint && released_previous_cloud.is_none() {
            return None;
        }

        Some(ProgressAction {
            key,
            canon_path: canon,
            generation,
            cached_cloud_path: inst.cloud_path.clone(),
            trigger_next_hint,
            released_previous_cloud,
        })
    }

    pub(crate) async fn complete_progress(
        &self,
        client: &CloudDriveClient,
        cfg: &CloudDriveConfig,
        action: ProgressAction,
    ) {
        if let Some(prev_cloud) = action.released_previous_cloud {
            self.cancel_and_close_if_unused(client, &prev_cloud).await;
        }

        let cloud_path = match action.cached_cloud_path {
            Some(path) => path,
            None => {
                let resolved = client.resolve_path(&action.canon_path).await;
                let Some(path) = resolved.cloud_path.filter(|_| resolved.found) else {
                    let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(inst) = guard.current_instance_mut(&action.key, action.generation) {
                        if action.trigger_next_hint {
                            inst.next_hint.failed();
                        }
                        if inst.cloud_path.is_none() {
                            guard.instances.remove(&action.key);
                        }
                    }
                    return;
                };
                let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                let Some(inst) = guard.current_instance_mut(&action.key, action.generation) else {
                    return;
                };
                inst.cloud_path = Some(path.clone());
                inst.last_seen = Instant::now();
                path
            }
        };

        if !action.trigger_next_hint {
            return;
        }

        let finish_attempt = |err: Option<String>| {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(inst) = guard.current_instance_mut(&action.key, action.generation) {
                if err.is_none() {
                    inst.next_hint = NextHint::Done;
                } else {
                    inst.next_hint.failed();
                }
            }
            if let Some(message) = err {
                guard.last_error = Some(message);
            }
        };

        let Some((parent, current_name)) = cloud_path.rsplit_once('/') else {
            finish_attempt(None);
            return;
        };
        if current_name.is_empty() {
            finish_attempt(None);
            return;
        }

        let parent = if parent.is_empty() { "/" } else { parent };

        // Stream only video filenames (ignoring .nfo, .srt, artwork) without buffering full file objects.
        let mut scanned = 0;
        let mut matched_current = false;
        let mut next: Option<String> = None;
        let stream_res = client
            .stream_sub_files(parent, false, |file| {
                if !file.is_directory
                    && !file.name.is_empty()
                    && is_video_filename(&file.name)
                    && scanned < MAX_VIDEO_SIBLINGS_SCAN
                {
                    scanned += 1;
                    match natural_cmp(&file.name, current_name) {
                        Ordering::Equal => matched_current = true,
                        Ordering::Greater
                            if next
                                .as_ref()
                                .is_none_or(|n| natural_cmp(&file.name, n).is_lt()) =>
                        {
                            next = Some(file.name);
                        }
                        _ => {}
                    }
                }
                Ok(())
            })
            .await;

        if let Err(error) = stream_res {
            finish_attempt(Some(format!("prefetch next: {error}")));
            return;
        }

        let Some(next_name) = next.filter(|_| matched_current) else {
            finish_attempt(None);
            return;
        };
        // Ensure instance is still active and not marked direct before issuing next-file hint.
        {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !guard.is_current_instance(&action.key, action.generation)
                || guard.is_direct(
                    &action.key.auth_session_id,
                    &action.canon_path,
                    Instant::now(),
                )
            {
                if let Some(inst) = guard.current_instance_mut(&action.key, action.generation) {
                    inst.next_hint = NextHint::Done;
                }
                return;
            }
        }

        let next_path = format!("{}/{next_name}", parent.trim_end_matches('/'));
        let request = PrefetchFileRangesRequest {
            path: next_path.clone(),
            ranges: vec![ByteRange {
                start: 0,
                length: head_bytes(cfg),
            }],
            priority: PrefetchFileRangesRequest::PRIORITY_NORMAL,
            ttl_seconds: HINT_TTL_SECONDS,
            replace_existing: false,
        };

        match client.prefetch_file_ranges(&request).await {
            Ok(_) => {
                let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(inst) = guard.current_instance_mut(&action.key, action.generation) {
                    inst.next_hint = NextHint::Done;
                }
                guard.next_file_hints += 1;
                guard.record(format!("next {next_path}"));
            }
            Err(error) => {
                finish_attempt(Some(format!("prefetch next: {error}")));
            }
        }
    }

    #[cfg(test)]
    pub async fn on_playback_progress(
        &self,
        client: &CloudDriveClient,
        cfg: &CloudDriveConfig,
        key: PlaybackInstanceKey,
        server_path: &str,
        position_ticks: i64,
        run_time_ticks: Option<i64>,
    ) {
        if let Some(action) =
            self.begin_progress(cfg, key, server_path, position_ticks, run_time_ticks)
        {
            self.complete_progress(client, cfg, action).await;
        }
    }

    /// Synchronously invalidate a stopped playback instance and return cloud
    /// paths whose active refcount just dropped to 0.
    pub(crate) fn begin_stopped(
        &self,
        key: &PlaybackInstanceKey,
        server_path: Option<&str>,
    ) -> Vec<String> {
        let canon = server_path
            .map(PathFormat::canonical)
            .filter(|p| !p.is_empty());
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.release_stopped(key, canon.as_deref())
    }

    pub(crate) async fn complete_stopped(
        &self,
        client: &CloudDriveClient,
        released_clouds: Vec<String>,
    ) {
        for cloud_path in released_clouds {
            self.cancel_and_close_if_unused(client, &cloud_path).await;
        }
    }

    #[cfg(test)]
    pub async fn on_playback_stopped(
        &self,
        client: Option<&CloudDriveClient>,
        key: &PlaybackInstanceKey,
        server_path: Option<&str>,
    ) {
        let released_clouds = self.begin_stopped(key, server_path);
        if let Some(client) = client {
            self.complete_stopped(client, released_clouds).await;
        }
    }

    pub async fn sweep_stale_sessions(&self, client: Option<&CloudDriveClient>) {
        let released_clouds = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.sweep_stale(Instant::now())
        };

        if let Some(client) = client {
            self.complete_stopped(client, released_clouds).await;
        }
        self.prune_unused_path_locks();
    }

    pub(crate) fn drain_all_cloud_paths(&self) -> Vec<String> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.drain_all_cloud_paths()
    }

    async fn cancel_and_close_if_unused(&self, client: &CloudDriveClient, cloud_path: &str) {
        let path_lock = self.lock_for_cloud_path(cloud_path);
        let _path_guard = path_lock.lock().await;

        let is_in_use = |this: &Self| {
            let guard = this.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.has_active_cloud_ref(cloud_path)
        };

        if is_in_use(self) {
            return;
        }
        if let Err(error) = client.cancel_file_prefetch(cloud_path).await {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.last_error = Some(format!("prefetch cancel: {error}"));
        }
        // Re-check after cancel RPC: a rapid restart may have registered a fresh playback.
        if is_in_use(self) {
            return;
        }
        match client.close_file_reader(cloud_path).await {
            Ok(()) => {
                let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                guard.readers_closed += 1;
                guard.record(format!("stop {cloud_path}"));
            }
            Err(error) => {
                let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                guard.last_error = Some(format!("prefetch stop: {error}"));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    use super::*;
    use crate::{
        proto::{ByteRange, MountPoint, PrefetchFileRangesRequest},
        test_mock::{MockCloudFile, MockServer, MockState},
    };

    #[test]
    fn only_failed_hints_can_retry_and_the_budget_is_finite() {
        let mut hint = super::NextHint::Ready(3);
        for _ in 0..3 {
            assert!(hint.begin());
            assert!(!hint.begin());
            hint.failed();
        }
        assert!(!hint.begin());
    }

    fn base_state() -> Arc<MockState> {
        let state = MockState::new();
        *state.mounts.lock().unwrap() = vec![MountPoint {
            mount_path: "/CloudNAS".into(),
            source_dir: "/".into(),
            local_mount: true,
            read_only: false,
            is_mounted: true,
        }];
        state
    }

    #[tokio::test]
    async fn start_warms_head_and_tail_and_90_percent_skips_nfo_for_natural_next_video() {
        let state = base_state();
        let file_size: i64 = 100 * 1024 * 1024;
        state.files.lock().unwrap().push(MockCloudFile {
            name: "Show.S01E9.mkv".into(),
            full_path: "/115/TV/Show/S01/Show.S01E9.mkv".into(),
            size: file_size,
            is_dir: false,
            cloud_api: None,
        });
        state.subfiles.lock().unwrap().insert(
            "/115/TV/Show/S01".into(),
            vec![
                MockCloudFile {
                    name: "Show.S01E9.mkv".into(),
                    full_path: "/115/TV/Show/S01/Show.S01E9.mkv".into(),
                    size: file_size,
                    is_dir: false,
                    cloud_api: None,
                },
                MockCloudFile {
                    name: "Show.S01E9.nfo".into(),
                    full_path: "/115/TV/Show/S01/Show.S01E9.nfo".into(),
                    size: 2048,
                    is_dir: false,
                    cloud_api: None,
                },
                MockCloudFile {
                    name: "Show.S01E9.zh.srt".into(),
                    full_path: "/115/TV/Show/S01/Show.S01E9.zh.srt".into(),
                    size: 16384,
                    is_dir: false,
                    cloud_api: None,
                },
                MockCloudFile {
                    name: "Show.S01E10.mkv".into(),
                    full_path: "/115/TV/Show/S01/Show.S01E10.mkv".into(),
                    size: file_size,
                    is_dir: false,
                    cloud_api: None,
                },
            ],
        );
        let server = MockServer::start(state.clone()).await;
        let cfg = CloudDriveConfig {
            cloud_drive_url: server.url.clone(),
            api_token: "valid-api-token".into(),
            enable_playback_prefetch: true,
            ..Default::default()
        };
        assert_eq!(cfg.prefetch_head_megabytes, 32);
        let client = CloudDriveClient::new(cfg.clone()).unwrap();
        let svc = PlaybackPrefetchService::new();

        let key = PlaybackInstanceKey::new("sess-1", Some("play-1"));
        let path = "/CloudNAS/115/TV/Show/S01/Show.S01E9.mkv";
        svc.on_playback_start(&client, &cfg, key.clone(), path)
            .await;

        assert_eq!(state.find_file_calls.load(Ordering::SeqCst), 1);
        {
            let prefetches = state.prefetches.lock().unwrap();
            assert_eq!(prefetches.len(), 1);
            assert_eq!(prefetches[0].path, "/115/TV/Show/S01/Show.S01E9.mkv");
            assert_eq!(
                prefetches[0].priority,
                PrefetchFileRangesRequest::PRIORITY_HIGH
            );
            assert_eq!(prefetches[0].ttl_seconds, 3600);
            assert!(prefetches[0].replace_existing);
            assert_eq!(
                prefetches[0].ranges,
                vec![
                    ByteRange {
                        start: 0,
                        length: 32 * 1024 * 1024,
                    },
                    ByteRange {
                        start: (file_size as u64) - (4 * 1024 * 1024),
                        length: 4 * 1024 * 1024,
                    },
                ]
            );
        }

        svc.on_playback_progress(&client, &cfg, key.clone(), path, 500, Some(1000))
            .await;
        assert_eq!(state.prefetches.lock().unwrap().len(), 1);

        svc.on_playback_progress(&client, &cfg, key.clone(), path, 910, Some(1000))
            .await;
        svc.on_playback_progress(&client, &cfg, key, path, 950, Some(1000))
            .await;

        assert_eq!(
            state.find_file_calls.load(Ordering::SeqCst),
            1,
            "90% progress must reuse cached cloud_path without re-calling FindFileByPath"
        );
        {
            let prefetches = state.prefetches.lock().unwrap();
            assert_eq!(prefetches.len(), 2);
            assert_eq!(prefetches[1].path, "/115/TV/Show/S01/Show.S01E10.mkv");
            assert_eq!(
                prefetches[1].priority,
                PrefetchFileRangesRequest::PRIORITY_NORMAL
            );
            assert_eq!(prefetches[1].ttl_seconds, 3600);
            assert!(!prefetches[1].replace_existing);
            assert_eq!(
                prefetches[1].ranges,
                vec![ByteRange {
                    start: 0,
                    length: 32 * 1024 * 1024,
                }]
            );
        }
    }

    #[test]
    fn stop_releases_explicit_id_then_only_the_matching_fallback() {
        let mut state = PrefetchState::default();
        let now = Instant::now();
        let explicit = PlaybackInstanceKey::new("session", Some("old"));
        let fallback = PlaybackInstanceKey::new("session", None);
        let other = PlaybackInstanceKey::new("session", Some("new"));
        for (key, path, cloud) in [
            (&explicit, "/old", "/a"),
            (&fallback, "/new", "/b"),
            (&other, "/new", "/c"),
        ] {
            state.insert_or_replace_instance(key.clone(), path.into(), now);
            state.instances.get_mut(key).unwrap().cloud_path = Some(cloud.into());
        }

        assert_eq!(state.release_stopped(&explicit, Some("/new")), ["/a", "/b"]);
        assert!(state.instances.contains_key(&other));
        assert!(state.release_stopped(&fallback, Some("/old")).is_empty());
        assert_eq!(state.release_stopped(&fallback, None), ["/c"]);
    }

    #[tokio::test]
    async fn multi_session_and_play_session_id_refcounting_isolates_instances() {
        let state = base_state();
        state.files.lock().unwrap().push(MockCloudFile {
            name: "Movie.mkv".into(),
            full_path: "/115/Movies/Movie.mkv".into(),
            size: 50 * 1024 * 1024,
            is_dir: false,
            cloud_api: None,
        });
        let server = MockServer::start(state.clone()).await;
        let cfg = CloudDriveConfig {
            cloud_drive_url: server.url.clone(),
            api_token: "valid-api-token".into(),
            enable_playback_prefetch: true,
            ..Default::default()
        };
        let client = CloudDriveClient::new(cfg.clone()).unwrap();
        let svc = PlaybackPrefetchService::new();

        let path = "/CloudNAS/115/Movies/Movie.mkv";
        // Same auth session restarting with a new PlaySessionId
        let old_play = PlaybackInstanceKey::new("sess-A", Some("play-old"));
        let new_play = PlaybackInstanceKey::new("sess-A", Some("play-new"));
        svc.on_playback_start(&client, &cfg, old_play.clone(), path)
            .await;
        svc.on_playback_start(&client, &cfg, new_play.clone(), path)
            .await;

        // Late stop from old player MUST NOT close the new player's reader!
        svc.on_playback_stopped(Some(&client), &old_play, Some(path))
            .await;
        assert!(state.cancelled_prefetches.lock().unwrap().is_empty());
        assert!(state.closed_readers.lock().unwrap().is_empty());

        svc.on_playback_stopped(Some(&client), &new_play, Some(path))
            .await;
        assert_eq!(
            state.cancelled_prefetches.lock().unwrap().as_slice(),
            &["/115/Movies/Movie.mkv".to_string()]
        );
        assert_eq!(
            state.closed_readers.lock().unwrap().as_slice(),
            &["/115/Movies/Movie.mkv".to_string()]
        );
    }

    #[tokio::test]
    async fn spawn_mark_direct_detaches_active_start_before_slow_reader_cleanup() {
        let state = base_state();
        let cloud_path = "/115/Movies/Race.mkv";
        state.files.lock().unwrap().push(MockCloudFile {
            name: "Race.mkv".into(),
            full_path: cloud_path.into(),
            size: 50 * 1024 * 1024,
            is_dir: false,
            cloud_api: None,
        });
        state.cancel_delay_ms.store(300, Ordering::SeqCst);
        let server = MockServer::start(state.clone()).await;
        let service = crate::CloudDriveService::new(CloudDriveConfig {
            cloud_drive_url: server.url.clone(),
            api_token: "valid-api-token".into(),
            enable_playback_prefetch: true,
            ..Default::default()
        });
        let path = "/CloudNAS/115/Movies/Race.mkv";
        let key = PlaybackInstanceKey::new("session", Some("play"));
        let snap = service.snapshot();
        snap.prefetch
            .on_playback_start(
                snap.client.as_ref().unwrap(),
                &snap.config,
                key.clone(),
                path,
            )
            .await;
        assert_eq!(service.prefetch_status().starts, 1);
        {
            let guard = snap.prefetch.state.lock().unwrap();
            assert!(guard.instances.contains_key(&key));
        }

        let started = Instant::now();
        service.spawn_mark_direct("session", path, true);
        assert!(started.elapsed() < Duration::from_millis(100));
        assert_eq!(service.prefetch_status().direct_paths, 1);
        assert!(snap.prefetch.state.lock().unwrap().instances.is_empty());
        assert!(state.closed_readers.lock().unwrap().is_empty());

        tokio::time::timeout(Duration::from_secs(3), async {
            while service.prefetch_status().readers_closed == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            state.cancelled_prefetches.lock().unwrap().as_slice(),
            &[cloud_path]
        );
        assert_eq!(
            state.closed_readers.lock().unwrap().as_slice(),
            &[cloud_path]
        );
    }

    #[tokio::test]
    async fn mark_direct_is_scoped_to_calling_session_and_does_not_close_other_sessions() {
        let state = base_state();
        state.files.lock().unwrap().push(MockCloudFile {
            name: "Shared.mkv".into(),
            full_path: "/115/Movies/Shared.mkv".into(),
            size: 50 * 1024 * 1024,
            is_dir: false,
            cloud_api: None,
        });
        let server = MockServer::start(state.clone()).await;
        let cfg = CloudDriveConfig {
            cloud_drive_url: server.url.clone(),
            api_token: "valid-api-token".into(),
            enable_playback_prefetch: true,
            ..Default::default()
        };
        let client = CloudDriveClient::new(cfg.clone()).unwrap();
        let svc = PlaybackPrefetchService::new();

        let path = "/CloudNAS/115/Movies/Shared.mkv";
        // Session A streams through Linlang
        let sess_a = PlaybackInstanceKey::new("sess-A", Some("play-a"));
        svc.on_playback_start(&client, &cfg, sess_a.clone(), path)
            .await;

        // Session B declares client-direct playback on the same file
        let res = svc.mark_direct(Some(&client), "sess-B", path, true).await;
        assert!(res.accepted && res.direct);
        // MUST NOT cancel/close Session A's reader!
        assert!(
            state.closed_readers.lock().unwrap().is_empty(),
            "Session B PlaybackDirect must NOT close Session A's reader"
        );

        // Session B's own Start IS skipped
        svc.on_playback_start(
            &client,
            &cfg,
            PlaybackInstanceKey::new("sess-B", Some("play-b")),
            path,
        )
        .await;
        assert_eq!(svc.status(&cfg).direct_skips, 1);

        // Session C (another server-streamed user) is NOT blocked by Session B's direct flag
        let sess_c = PlaybackInstanceKey::new("sess-C", Some("play-c"));
        svc.on_playback_start(&client, &cfg, sess_c.clone(), path)
            .await;
        assert_eq!(state.prefetches.lock().unwrap().len(), 2);

        // Session A & C stop -> now reader closes once
        svc.on_playback_stopped(Some(&client), &sess_a, Some(path))
            .await;
        assert!(state.closed_readers.lock().unwrap().is_empty());
        svc.on_playback_stopped(Some(&client), &sess_c, Some(path))
            .await;
        assert_eq!(state.closed_readers.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn fast_stop_during_resolve_cancels_start_and_fast_restart_prevents_stale_close() {
        let state = base_state();
        state.files.lock().unwrap().push(MockCloudFile {
            name: "Race.mkv".into(),
            full_path: "/115/Movies/Race.mkv".into(),
            size: 50 * 1024 * 1024,
            is_dir: false,
            cloud_api: None,
        });
        state.find_file_delay_ms.store(80, Ordering::SeqCst);
        let server = MockServer::start(state.clone()).await;
        let cfg = CloudDriveConfig {
            cloud_drive_url: server.url.clone(),
            api_token: "valid-api-token".into(),
            enable_playback_prefetch: true,
            ..Default::default()
        };
        let client = Arc::new(CloudDriveClient::new(cfg.clone()).unwrap());
        let svc = Arc::new(PlaybackPrefetchService::new());
        let path = "/CloudNAS/115/Movies/Race.mkv";

        // 1. Fast exit: begin_start -> immediate begin_stopped while resolve_path is still in-flight
        let fast_key = PlaybackInstanceKey::new("sess-fast", Some("p1"));
        let start_tok = svc.begin_start(&cfg, fast_key.clone(), path).unwrap();
        let start_handle = tokio::spawn({
            let svc = Arc::clone(&svc);
            let client = Arc::clone(&client);
            let cfg = cfg.clone();
            async move { svc.complete_start(&client, &cfg, start_tok).await }
        });
        tokio::time::sleep(Duration::from_millis(15)).await;
        let released = svc.begin_stopped(&fast_key, Some(path));
        assert!(released.is_empty());
        start_handle.await.unwrap();
        assert!(
            state.prefetches.lock().unwrap().is_empty(),
            "stopped playback must not issue prefetch after resolve completes"
        );
        assert!(
            svc.state.lock().unwrap().instances.is_empty(),
            "stopped playback must not leak an active instance"
        );

        // 2. Fast restart: cancel_file_prefetch is slow; new playback starts during cancel ->
        //    stale stop must NOT call CloseFileReader!
        state.find_file_delay_ms.store(0, Ordering::SeqCst);
        state.cancel_delay_ms.store(80, Ordering::SeqCst);
        let k1 = PlaybackInstanceKey::new("sess-1", Some("p1"));
        svc.on_playback_start(&client, &cfg, k1.clone(), path).await;

        let released = svc.begin_stopped(&k1, Some(path));
        assert_eq!(released, vec!["/115/Movies/Race.mkv".to_string()]);
        let stop_handle = tokio::spawn({
            let svc = Arc::clone(&svc);
            let client = Arc::clone(&client);
            async move { svc.complete_stopped(&client, released).await }
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        // New session starts while old cancel is in-flight
        let k2 = PlaybackInstanceKey::new("sess-2", Some("p2"));
        svc.on_playback_start(&client, &cfg, k2.clone(), path).await;
        stop_handle.await.unwrap();
        assert!(
            state.closed_readers.lock().unwrap().is_empty(),
            "stale stop must NOT close reader after a new session registered the same cloud path"
        );
    }

    #[tokio::test]
    async fn progress_only_client_enters_refcount_and_unknown_runtime_refreshes_session() {
        let state = base_state();
        state.files.lock().unwrap().push(MockCloudFile {
            name: "Stream.mkv".into(),
            full_path: "/115/Movies/Stream.mkv".into(),
            size: 50 * 1024 * 1024,
            is_dir: false,
            cloud_api: None,
        });
        let server = MockServer::start(state.clone()).await;
        let cfg = CloudDriveConfig {
            cloud_drive_url: server.url.clone(),
            api_token: "valid-api-token".into(),
            enable_playback_prefetch: true,
            ..Default::default()
        };
        let client = CloudDriveClient::new(cfg.clone()).unwrap();
        let svc = PlaybackPrefetchService::new();
        let path = "/CloudNAS/115/Movies/Stream.mkv";

        let sess_a = PlaybackInstanceKey::new("sess-A", Some("pa"));
        let sess_b = PlaybackInstanceKey::new("sess-B", Some("pb"));
        svc.on_playback_start(&client, &cfg, sess_a.clone(), path)
            .await;
        // Session B skipped Playing and only sends Progress (even with unknown runtime!)
        svc.on_playback_progress(&client, &cfg, sess_b.clone(), path, 100, None)
            .await;

        // Session A stops -> Session B still holds a ref, so reader must stay open!
        svc.on_playback_stopped(Some(&client), &sess_a, Some(path))
            .await;
        assert!(
            state.closed_readers.lock().unwrap().is_empty(),
            "progress-only session B must hold an active refcount"
        );

        // Session B stops -> now reader closes.
        svc.on_playback_stopped(Some(&client), &sess_b, Some(path))
            .await;
        assert_eq!(state.closed_readers.lock().unwrap().len(), 1);
    }

    #[test]
    fn build_start_ranges_covers_file_tail_between_head_and_head_plus_tail() {
        let head = 32 * 1024 * 1024;
        let size = 34 * 1024 * 1024;
        let ranges = build_start_ranges(size, head);
        let covered_end = ranges.iter().map(|r| r.start + r.length).max().unwrap_or(0);
        assert_eq!(
            covered_end, size as u64,
            "tail bytes must be prefetched when head < size <= head + TAIL_BYTES: {ranges:?}"
        );
    }

    #[tokio::test]
    async fn duplicate_playing_on_same_instance_key_does_not_close_live_reader() {
        let state = base_state();
        state.files.lock().unwrap().push(MockCloudFile {
            name: "Movie.mkv".into(),
            full_path: "/115/Movies/Movie.mkv".into(),
            size: 50 * 1024 * 1024,
            is_dir: false,
            cloud_api: None,
        });
        let server = MockServer::start(state.clone()).await;
        let cfg = CloudDriveConfig {
            cloud_drive_url: server.url.clone(),
            api_token: "valid-api-token".into(),
            enable_playback_prefetch: true,
            ..Default::default()
        };
        let client = CloudDriveClient::new(cfg.clone()).unwrap();
        let svc = PlaybackPrefetchService::new();

        let key = PlaybackInstanceKey::new("sess-1", None);
        let path = "/CloudNAS/115/Movies/Movie.mkv";
        svc.on_playback_start(&client, &cfg, key.clone(), path)
            .await;
        svc.on_playback_start(&client, &cfg, key, path).await;

        assert!(
            state.cancelled_prefetches.lock().unwrap().is_empty(),
            "duplicate Playing for same file must not cancel active prefetch"
        );
        assert!(
            state.closed_readers.lock().unwrap().is_empty(),
            "duplicate Playing for same file must not close active reader mid-stream"
        );
    }
}
