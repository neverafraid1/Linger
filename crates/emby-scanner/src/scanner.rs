//! Library scanner — recursively discovers media files in directories.
//!
//! Uses tokio::sync::Semaphore to limit concurrent I/O operations,
//! preventing file descriptor exhaustion on large libraries.

use std::collections::{BTreeMap, HashMap, HashSet};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use emby_core::error::AppResult;
use tokio::sync::{Semaphore, mpsc, watch};
use tracing::debug;

use crate::formats::{is_media_file, is_nfo_file, is_strm_file, is_subtitle_file};

/// A discovered media file with associated metadata files.
#[derive(Debug, Clone)]
pub struct DiscoveredItem {
    /// Path to the media file (video or .strm)
    pub media_path: PathBuf,
    /// Associated NFO file (if found alongside the media file)
    pub nfo_path: Option<PathBuf>,
    /// Associated subtitle files
    pub subtitle_paths: Vec<PathBuf>,
    /// Associated image files (poster, fanart, etc.)
    pub image_paths: Vec<PathBuf>,
    /// Associated sibling `-mediainfo.json` / `.mediainfo.json` sidecar found in the same directory
    pub mediainfo_sidecar_path: Option<PathBuf>,
}

/// Result of a directory scan.
#[derive(Debug, Default)]
pub struct ScanResult {
    #[cfg(test)]
    pub items: Vec<DiscoveredItem>,
    pub total_files_scanned: usize,
    pub errors: Vec<String>,
    /// Directory timeouts that stopped traversal of the current target.
    pub timed_out_directories: Vec<PathBuf>,
}

/// Scan options derived from LibraryOptions.
#[derive(Debug, Clone, Default)]
pub struct ScanOptions {
    /// Skip hidden files/directories (IgnoreHiddenFiles)
    pub ignore_hidden: bool,
    /// File extensions to skip, e.g. ["iso", "img"] (IgnoreFileExtensions)
    pub ignore_extensions: Vec<String>,
    /// Ignore non-STRM sample video files smaller than this byte threshold (SampleIgnoreSize).
    /// 0 disables sample filtering.
    pub sample_ignore_size: u64,
}

/// A scan root specifying whether traversal should recurse into subdirectories.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ScanTarget {
    /// Recursively scan this directory and all nested subdirectories.
    RecursiveDir(PathBuf),
    /// Scan only immediate files inside this directory (never recurse into subdirs).
    ShallowDir(PathBuf),
}

impl ScanTarget {
    pub fn path(&self) -> &Path {
        match self {
            Self::RecursiveDir(path) | Self::ShallowDir(path) => path.as_path(),
        }
    }

    pub fn is_recursive(&self) -> bool {
        matches!(self, Self::RecursiveDir(_))
    }
}

/// Recursively scan a directory for media files.
#[cfg(test)]
pub async fn scan_directory(
    root: &Path,
    semaphore: Arc<Semaphore>,
    options: &ScanOptions,
) -> AppResult<ScanResult> {
    let (sender, mut receiver) = mpsc::channel(1);
    let scan = async move {
        scan_targets_stream_with_options_cancelable(
            &[ScanTarget::RecursiveDir(root.to_path_buf())],
            semaphore,
            options,
            &sender,
            None,
        )
        .await
    };
    let collect = async {
        let mut items = Vec::new();
        while let Some(item) = receiver.recv().await {
            items.push(item);
        }
        items
    };
    let (result, items) = tokio::join!(scan, collect);
    Ok(ScanResult { items, ..result? })
}

/// Cancel-aware streaming scan supporting both recursive and shallow directory targets.
pub async fn scan_targets_stream_with_options_cancelable(
    targets: &[ScanTarget],
    semaphore: Arc<Semaphore>,
    options: &ScanOptions,
    sender: &mpsc::Sender<DiscoveredItem>,
    cancel_rx: Option<watch::Receiver<bool>>,
) -> AppResult<ScanResult> {
    let mut combined = ScanResult::default();
    let ignored_extensions = normalized_ignored_extensions(options);
    for target in targets {
        if cancel_rx.as_ref().is_some_and(|rx| *rx.borrow()) {
            break;
        }
        if !scan_tree(
            target.path(),
            target.is_recursive(),
            &semaphore,
            &mut combined,
            options,
            &ignored_extensions,
            sender,
            cancel_rx.as_ref(),
        )
        .await
        {
            break;
        }
    }
    Ok(combined)
}

const TRAVERSAL_TIMEOUT: Duration = Duration::from_secs(10);

pub(crate) async fn traversal_io<T>(
    timeout: Duration,
    operation: impl Future<Output = std::io::Result<T>>,
) -> std::io::Result<T> {
    tokio::time::timeout(timeout, operation)
        .await
        .map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::TimedOut, "Filesystem probe timed out")
        })?
}

fn directory_error(result: &mut ScanResult, dir: &Path, error: std::io::Error) {
    if error.kind() == std::io::ErrorKind::TimedOut {
        result.timed_out_directories.push(dir.to_path_buf());
    }
    result
        .errors
        .push(format!("Cannot enumerate {}: {error}", dir.display()));
}

#[derive(Default)]
struct DirectoryFiles {
    media: Vec<PathBuf>,
    companions: Vec<PathBuf>,
    subdirs: Vec<PathBuf>,
}

async fn classify_file(
    files: &mut DirectoryFiles,
    path: PathBuf,
    options: &ScanOptions,
    ignored_extensions: &HashSet<String>,
    timeout: Duration,
) -> std::io::Result<()> {
    // IgnoreFileExtensions
    if !ignored_extensions.is_empty() {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.trim_start_matches('.').to_ascii_lowercase())
            .unwrap_or_default();
        if ignored_extensions.contains(&ext) {
            debug!("Skipping ignored extension: {}", path.display());
            return Ok(());
        }
    }
    if is_media_file(&path) {
        if options.sample_ignore_size > 0 && !is_strm_file(&path) && is_sample_media_path(&path) {
            let meta = match traversal_io(timeout, tokio::fs::metadata(&path)).await {
                Ok(meta) => meta,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Err(err) => return Err(err),
            };
            if meta.len() < options.sample_ignore_size {
                debug!(
                    size = meta.len(),
                    "Skipping sample video file: {}",
                    path.display()
                );
                return Ok(());
            }
        }
        files.media.push(path);
    } else if is_nfo_file(&path)
        || is_subtitle_file(&path)
        || crate::formats::is_image_file(&path)
        || is_mediainfo_sidecar_file(&path)
    {
        files.companions.push(path);
    }
    Ok(())
}

async fn process_directory_entry(
    dir: &Path,
    entry: tokio::fs::DirEntry,
    files: &mut DirectoryFiles,
    result: &mut ScanResult,
    options: &ScanOptions,
    ignored_extensions: &HashSet<String>,
    timeout: Duration,
) -> Option<()> {
    result.total_files_scanned += 1;
    let path = entry.path();
    if options.ignore_hidden && is_hidden(&path) {
        return Some(());
    }
    let ft = match traversal_io(timeout, entry.file_type()).await {
        Ok(ft) => ft,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            debug!(
                "Skipping vanished directory entry {}: {error}",
                path.display()
            );
            return Some(());
        }
        Err(error) => {
            directory_error(result, dir, error);
            return None;
        }
    };
    if ft.is_dir() {
        files.subdirs.push(path);
    } else if ft.is_symlink() {
        let target_meta: std::fs::Metadata =
            match traversal_io(timeout, tokio::fs::metadata(&path)).await {
                Ok(meta) => meta,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    debug!(
                        "Skipping broken/dangling symlink {}: {error}",
                        path.display()
                    );
                    return Some(());
                }
                Err(error) if error.kind() == std::io::ErrorKind::TimedOut => {
                    directory_error(result, dir, error);
                    return None;
                }
                // Record non-NotFound I/O failures (PermissionDenied, EIO, ESTALE, ELOOP)
                // so full-scan orphan deletion is blocked while readable siblings continue.
                Err(error) => {
                    directory_error(result, dir, error);
                    return Some(());
                }
            };
        if target_meta.is_dir() {
            files.subdirs.push(path);
        } else if target_meta.is_file()
            && let Err(error) =
                classify_file(files, path, options, ignored_extensions, timeout).await
        {
            if error.kind() == std::io::ErrorKind::NotFound {
                return Some(());
            }
            directory_error(result, dir, error);
            return None;
        }
    } else if ft.is_file()
        && let Err(error) = classify_file(files, path, options, ignored_extensions, timeout).await
    {
        if error.kind() == std::io::ErrorKind::NotFound {
            return Some(());
        }
        directory_error(result, dir, error);
        return None;
    }
    Some(())
}

enum DirEntryStream {
    Fs(tokio::fs::ReadDir),
    #[cfg(test)]
    Scripted(std::vec::IntoIter<ScriptedDirItem>),
}

#[cfg(test)]
enum ScriptedDirItem {
    Entry(tokio::fs::DirEntry),
    Error(std::io::Error),
    Hang,
}

impl DirEntryStream {
    async fn next_entry(&mut self) -> std::io::Result<Option<tokio::fs::DirEntry>> {
        match self {
            Self::Fs(entries) => entries.next_entry().await,
            #[cfg(test)]
            Self::Scripted(items) => match items.next() {
                Some(ScriptedDirItem::Entry(entry)) => Ok(Some(entry)),
                Some(ScriptedDirItem::Error(err)) => Err(err),
                Some(ScriptedDirItem::Hang) => std::future::pending().await,
                None => Ok(None),
            },
        }
    }
}

async fn read_directory_files(
    dir: &Path,
    result: &mut ScanResult,
    options: &ScanOptions,
    ignored_extensions: &HashSet<String>,
) -> Option<DirectoryFiles> {
    let entries = match traversal_io(TRAVERSAL_TIMEOUT, tokio::fs::read_dir(dir)).await {
        Ok(entries) => entries,
        Err(error) => {
            directory_error(result, dir, error);
            return None;
        }
    };
    // Only EOF confirms a complete companion set. A partial listing could
    // otherwise make existing external subtitles look deleted, while transient
    // NotFound on a single deleted temp file is safely skipped.
    read_directory_files_with(
        dir,
        result,
        options,
        ignored_extensions,
        TRAVERSAL_TIMEOUT,
        DirEntryStream::Fs(entries),
    )
    .await
}

async fn read_directory_files_with(
    dir: &Path,
    result: &mut ScanResult,
    options: &ScanOptions,
    ignored_extensions: &HashSet<String>,
    timeout: Duration,
    mut stream: DirEntryStream,
) -> Option<DirectoryFiles> {
    let mut files = DirectoryFiles::default();
    loop {
        let entry = match traversal_io(timeout, stream.next_entry()).await {
            Ok(Some(entry)) => entry,
            Ok(None) => break,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                directory_error(result, dir, error);
                return None;
            }
        };
        process_directory_entry(
            dir,
            entry,
            &mut files,
            result,
            options,
            ignored_extensions,
            timeout,
        )
        .await?;
    }
    Some(files)
}

const MAX_SCAN_DIRECTORY_DEPTH: usize = 64;

#[cfg(unix)]
#[derive(Clone, PartialEq, Eq, Hash)]
struct VisitedDirKey(u64, u64);
#[cfg(not(unix))]
#[derive(Clone, PartialEq, Eq, Hash)]
struct VisitedDirKey(PathBuf);

enum TraversalStep {
    Enter { dir: PathBuf, depth: usize },
    Exit(VisitedDirKey),
}

async fn resolve_visited_dir_key(
    dir: &Path,
    is_root: bool,
    result: &mut ScanResult,
) -> Result<Option<VisitedDirKey>, bool> {
    match traversal_io(TRAVERSAL_TIMEOUT, tokio::fs::metadata(dir)).await {
        #[cfg(unix)]
        Ok(meta) => Ok((meta.ino() != 0).then_some(VisitedDirKey(meta.dev(), meta.ino()))),
        #[cfg(not(unix))]
        Ok(_) => Ok(
            traversal_io(TRAVERSAL_TIMEOUT, tokio::fs::canonicalize(dir))
                .await
                .ok()
                .map(VisitedDirKey),
        ),
        Err(error) if !is_root && error.kind() == std::io::ErrorKind::NotFound => {
            debug!("Skipping vanished subdirectory {}: {error}", dir.display());
            Err(false)
        }
        Err(error) if error.kind() == std::io::ErrorKind::TimedOut => {
            directory_error(result, dir, error);
            Err(true)
        }
        Err(error) if !is_root => {
            directory_error(result, dir, error);
            Err(false)
        }
        // Let `read_directory_files` report root enumeration errors consistently.
        Err(_) => Ok(None),
    }
}

async fn emit_discovered_directory_items(
    dir: &Path,
    media_files: Vec<PathBuf>,
    companion_files: Vec<PathBuf>,
    sender: &mpsc::Sender<DiscoveredItem>,
) -> bool {
    if media_files.is_empty() {
        return true;
    }
    let single_media_in_dir = media_files.len() == 1;
    let directory_movie_nfo_is_shared = directory_contains_one_movie(&media_files);
    let companion_index = CompanionIndex::new(companion_files);
    for media_path in media_files {
        let item = build_discovered_item(
            dir,
            media_path,
            &companion_index,
            single_media_in_dir,
            directory_movie_nfo_is_shared,
        );
        if sender.send(item).await.is_err() {
            return false;
        }
    }
    true
}

fn push_recursive_subdirs(
    stack: &mut Vec<TraversalStep>,
    dir: &Path,
    depth: usize,
    recursive: bool,
    subdirs: Vec<PathBuf>,
) {
    if !recursive || subdirs.is_empty() {
        return;
    }
    if depth >= MAX_SCAN_DIRECTORY_DEPTH {
        debug!(
            depth,
            "Skipping subdirectories beyond max recursion depth: {}",
            dir.display()
        );
        return;
    }
    // Push subdirectories in reverse sorted order so stack.pop() visits them
    // in ascending alphabetical order, matching recursive traversal.
    for subdir in subdirs.into_iter().rev() {
        stack.push(TraversalStep::Enter {
            dir: subdir,
            depth: depth + 1,
        });
    }
}

/// Iterative depth-first directory traversal with active-ancestor cycle
/// detection (preserves deterministic sorted pre-order traversal without
/// heap-boxing recursive async frames or skipping non-cyclic sibling links).
#[allow(clippy::too_many_arguments)]
async fn scan_tree(
    root: &Path,
    recursive: bool,
    semaphore: &Arc<Semaphore>,
    result: &mut ScanResult,
    options: &ScanOptions,
    ignored_extensions: &HashSet<String>,
    sender: &mpsc::Sender<DiscoveredItem>,
    cancel_rx: Option<&watch::Receiver<bool>>,
) -> bool {
    let mut stack = vec![TraversalStep::Enter {
        dir: root.to_path_buf(),
        depth: 0,
    }];
    let mut visited_dirs = HashSet::<VisitedDirKey>::new();

    while let Some(step) = stack.pop() {
        let (dir, depth) = match step {
            TraversalStep::Exit(key) => {
                visited_dirs.remove(&key);
                continue;
            }
            TraversalStep::Enter { dir, depth } => (dir, depth),
        };
        if cancel_rx.is_some_and(|rx| *rx.borrow()) {
            return false;
        }
        // A Blu-ray title is a package, not one movie per transport-stream segment.
        // Keep ordinary `STREAM` directories scannable. A canonical BDMV package
        // with one stream is unambiguous; packages with multiple streams need a
        // playlist-aware reader before a main title can be selected safely.
        let is_bdmv_stream = is_bdmv_stream_directory(&dir);

        let _permit = match semaphore.acquire().await {
            Ok(p) => p,
            Err(error) => {
                result.errors.push(format!(
                    "Cannot scan {} because the I/O limiter is closed: {error}",
                    dir.display()
                ));
                return false;
            }
        };

        match resolve_visited_dir_key(&dir, depth == 0, result).await {
            Ok(Some(key)) => {
                if !visited_dirs.insert(key.clone()) {
                    debug!(
                        "Skipping active ancestor directory (symlink cycle): {}",
                        dir.display()
                    );
                    continue;
                }
                stack.push(TraversalStep::Exit(key));
            }
            Ok(None) => {}
            Err(true) => break,
            Err(false) => continue,
        }

        let timeouts_before = result.timed_out_directories.len();
        let Some(DirectoryFiles {
            media: mut media_files,
            companions: mut companion_files,
            mut subdirs,
        }) = read_directory_files(&dir, result, options, ignored_extensions).await
        else {
            if result.timed_out_directories.len() != timeouts_before {
                // Stop this target's stack, but let the caller scan sibling roots.
                break;
            }
            continue;
        };
        drop(_permit);

        media_files.sort_unstable();
        companion_files.sort_unstable();
        subdirs.sort_unstable();

        if is_bdmv_stream && media_files.len() != 1 {
            debug!(
                streams = media_files.len(),
                "Skipping ambiguous Blu-ray transport stream directory: {}",
                dir.display()
            );
            continue;
        }

        if !emit_discovered_directory_items(&dir, media_files, companion_files, sender).await {
            return false;
        }

        push_recursive_subdirs(&mut stack, &dir, depth, recursive, subdirs);
    }

    true
}

fn build_discovered_item(
    dir: &Path,
    media_path: PathBuf,
    companion_index: &CompanionIndex,
    single_media_in_dir: bool,
    directory_movie_nfo_is_shared: bool,
) -> DiscoveredItem {
    let stem = media_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("");

    let normalized_stem = stem.to_ascii_lowercase();
    let nfo_path = companion_index
        .nfo_by_stem
        .get(&normalized_stem)
        .or_else(|| {
            // A movie.nfo describes the movie directory, not an individual
            // release file. Keep it attached when the directory contains
            // multiple versions of the same movie. Never attach tvshow.nfo
            // or season.nfo to an episode file; those belong strictly to
            // synthetic Series/Season folders.
            directory_movie_nfo_is_shared
                .then(|| companion_index.nfo_by_stem.get("movie"))
                .flatten()
        })
        .cloned();

    let mut subtitle_paths = companion_index
        .subtitles_by_stem
        .get(&normalized_stem)
        .cloned()
        .unwrap_or_default();
    subtitle_paths.extend(companions_with_prefix(
        &companion_index.subtitles_by_stem,
        &normalized_stem,
        '.',
        |_| true,
    ));
    subtitle_paths.sort_unstable();
    subtitle_paths.dedup();

    let shared = (single_media_in_dir || directory_movie_nfo_is_shared)
        && !is_tv_episode_in_directory(dir, stem, companion_index);
    let image_paths = companion_index.images_for(&normalized_stem, shared, false);

    let file_name_lower = media_path
        .file_name()
        .and_then(|s| s.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    let mediainfo_sidecar_path = companion_index
        .mediainfo_by_file_name
        .get(&format!("{normalized_stem}-mediainfo.json"))
        .or_else(|| {
            companion_index
                .mediainfo_by_file_name
                .get(&format!("{normalized_stem}.mediainfo.json"))
        })
        .or_else(|| {
            (!file_name_lower.is_empty())
                .then(|| {
                    companion_index
                        .mediainfo_by_file_name
                        .get(&format!("{file_name_lower}-mediainfo.json"))
                })
                .flatten()
        })
        .cloned();

    debug!("Discovered: {}", media_path.display());
    DiscoveredItem {
        media_path,
        nfo_path,
        subtitle_paths,
        image_paths,
        mediainfo_sidecar_path,
    }
}

const DIRECTORY_IMAGE_STEMS: [&str; 14] = [
    "poster",
    "folder",
    "cover",
    "fanart",
    "backdrop",
    "background",
    "banner",
    "thumb",
    "landscape",
    "logo",
    "clearlogo",
    "disc",
    "art",
    "clearart",
];

/// Classify a lower-case artwork stem or a suffix after a media file name.
pub fn named_image_type(stem: &str) -> Option<&'static str> {
    if stem.starts_with("season") && stem.ends_with("-poster") {
        return Some("Primary");
    }
    let base = stem
        .trim_end_matches(|character: char| character.is_ascii_digit())
        .trim_end_matches(['-', '_', '.']);
    match base {
        "poster" | "folder" | "cover" | "tvshow" | "season" | "show" | "movie" | "default" => {
            Some("Primary")
        }
        "fanart" | "backdrop" | "background" | "extrafanart" => Some("Backdrop"),
        "logo" | "clearlogo" => Some("Logo"),
        "thumb" | "thumbnail" | "landscape" => Some("Thumb"),
        "banner" => Some("Banner"),
        "disc" | "discart" | "cdart" => Some("Disc"),
        "art" | "clearart" => Some("Art"),
        _ => None,
    }
}

/// TV folders additionally accept legacy TBN files, numbered backdrops
/// and season posters. Keep the scanner's existing folder-only policy.
pub fn is_tv_folder_artwork(path: &Path, item_type: &str) -> bool {
    let Some(ext) = path.extension().and_then(|ext| ext.to_str()) else {
        return false;
    };
    if !ext.eq_ignore_ascii_case("tbn")
        && (ext.eq_ignore_ascii_case("tiff") || !crate::formats::is_image_file(path))
    {
        return false;
    }
    let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
        return false;
    };
    let stem = stem.to_ascii_lowercase();
    (stem != "background" && DIRECTORY_IMAGE_STEMS.contains(&stem.as_str()))
        || matches!(
            stem.as_str(),
            "default" | "movie" | "show" | "extrafanart" | "discart"
        )
        || stem.starts_with("fanart")
        || stem.starts_with("backdrop")
        || (item_type.eq_ignore_ascii_case("Season")
            && stem.starts_with("season")
            && stem.contains("poster"))
}

fn is_tv_episode_in_directory(dir: &Path, media_stem: &str, companions: &CompanionIndex) -> bool {
    if companions.nfo_by_stem.contains_key("tvshow")
        || companions.nfo_by_stem.contains_key("season")
    {
        return true;
    }
    if companions.nfo_by_stem.contains_key("movie") {
        return false;
    }
    is_season_directory_path(dir) || looks_like_episode_stem(media_stem)
}

fn is_season_directory_path(dir: &Path) -> bool {
    static SEASON_DIR_RE: LazyLock<Option<regex::Regex>> = LazyLock::new(|| {
        regex::Regex::new(
            r"(?ix)^(?:
                (?:
                    season[\s._-]*[0-9]{1,4}
                    |第[\s._-]*[0-9一二三四五六七八九十百零〇两兩]+[\s._-]*季
                )(?:[\s._-]+.*|[(（][0-9]+[)）])?
                |s[0-9]{1,4}
            )$",
        )
        .ok()
    });
    let Some(name) = dir.file_name().and_then(|n| n.to_str()).map(str::trim) else {
        return false;
    };
    name.eq_ignore_ascii_case("special")
        || name.eq_ignore_ascii_case("specials")
        || SEASON_DIR_RE.as_ref().is_some_and(|re| re.is_match(name))
}

fn looks_like_episode_stem(stem: &str) -> bool {
    static EPISODE_STEM_RE: LazyLock<Option<regex::Regex>> = LazyLock::new(|| {
        regex::Regex::new(
            r"(?ix)
                (?:^|[\s._(\[{-])s[0-9]{1,4}[\s._-]*e(?:p)?[0-9]{1,4}(?:$|[^a-z0-9])
                |第[\s._-]*[0-9一二三四五六七八九十百零〇两兩]+[\s._-]*[集话話回期]
            ",
        )
        .ok()
    });
    crate::provider_ids::x_episode_marker(stem).is_some()
        || EPISODE_STEM_RE.as_ref().is_some_and(|re| re.is_match(stem))
}

fn is_sample_media_path(path: &Path) -> bool {
    let dir_is_sample = path
        .parent()
        .and_then(|parent| parent.file_name())
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case("sample"));
    if dir_is_sample {
        return true;
    }
    let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
        return false;
    };
    stem.split(|ch: char| !ch.is_alphanumeric())
        .any(|token| token.eq_ignore_ascii_case("sample"))
}

fn is_mediainfo_sidecar_file(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .map(str::to_ascii_lowercase)
        .is_some_and(|name| name.ends_with("-mediainfo.json") || name.ends_with(".mediainfo.json"))
}

pub struct CompanionIndex {
    nfo_by_stem: HashMap<String, PathBuf>,
    subtitles_by_stem: BTreeMap<String, Vec<PathBuf>>,
    images_by_stem: BTreeMap<String, Vec<PathBuf>>,
    mediainfo_by_file_name: HashMap<String, PathBuf>,
}

impl CompanionIndex {
    pub fn new(paths: Vec<PathBuf>) -> Self {
        let mut index = Self {
            nfo_by_stem: HashMap::new(),
            subtitles_by_stem: BTreeMap::new(),
            images_by_stem: BTreeMap::new(),
            mediainfo_by_file_name: HashMap::new(),
        };
        for path in paths {
            if is_mediainfo_sidecar_file(&path) {
                if let Some(file_name) = path.file_name().and_then(|name| name.to_str()) {
                    index
                        .mediainfo_by_file_name
                        .entry(file_name.to_ascii_lowercase())
                        .or_insert(path);
                }
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
                continue;
            };
            let stem = stem.to_ascii_lowercase();
            if is_nfo_file(&path) {
                index.nfo_by_stem.entry(stem).or_insert(path);
            } else if is_subtitle_file(&path) {
                index.subtitles_by_stem.entry(stem).or_default().push(path);
            } else if crate::formats::is_image_file(&path) {
                index.images_by_stem.entry(stem).or_default().push(path);
            }
        }
        index
    }

    pub fn nfo(&self, stem: &str) -> Option<PathBuf> {
        self.nfo_by_stem.get(&stem.to_ascii_lowercase()).cloned()
    }

    /// Manual refresh accepts custom artwork suffixes and folder-specific aliases.
    pub fn refresh_images(&self, stem: &str, shared: bool) -> Vec<PathBuf> {
        self.images_for(&stem.to_ascii_lowercase(), shared, true)
    }

    fn images_for(&self, stem: &str, shared: bool, manual: bool) -> Vec<PathBuf> {
        let mut paths = Vec::new();
        if !stem.is_empty() || !manual {
            paths.extend(self.images_by_stem.get(stem).into_iter().flatten().cloned());
            for separator in ['-', '.'] {
                paths.extend(companions_with_prefix(
                    &self.images_by_stem,
                    stem,
                    separator,
                    |suffix| manual || is_image_sidecar_suffix(suffix),
                ));
            }
        }
        if shared {
            let aliases = ["tvshow", "season", "thumbnail"]
                .into_iter()
                .filter(|_| manual);
            for name in DIRECTORY_IMAGE_STEMS.into_iter().chain(aliases) {
                if let Some(images) = self.images_by_stem.get(name) {
                    paths.extend(images.iter().cloned());
                }
            }
        }
        paths.sort_unstable();
        paths.dedup();
        paths
    }
}

fn directory_contains_one_movie(media_files: &[PathBuf]) -> bool {
    let Some(identities) = media_files
        .iter()
        .map(|path| {
            path.file_stem()
                .and_then(|stem| stem.to_str())
                .map(canonical_version_stem)
        })
        .collect::<Option<Vec<_>>>()
    else {
        return false;
    };
    let mut identities = identities.into_iter();
    let Some(first) = identities.next() else {
        return false;
    };
    !first.is_empty() && identities.all(|identity| identity == first)
}

fn canonical_version_stem(stem: &str) -> String {
    let tokens: Vec<String> = stem
        .split(|character: char| !character.is_alphanumeric())
        .filter(|token| !token.is_empty())
        .map(str::to_lowercase)
        .collect();
    let end = tokens
        .iter()
        .position(|token| is_version_marker(token))
        .unwrap_or(tokens.len());
    tokens[..end].join(" ")
}

fn is_version_marker(token: &str) -> bool {
    matches!(
        token,
        "4k" | "8k"
            | "uhd"
            | "hdr"
            | "hdr10"
            | "dv"
            | "dovi"
            | "dolbyvision"
            | "bluray"
            | "bdrip"
            | "bdremux"
            | "remux"
            | "web"
            | "webdl"
            | "webrip"
            | "hdtv"
            | "x264"
            | "x265"
            | "h264"
            | "h265"
            | "hevc"
            | "av1"
            | "directors"
            | "director"
            | "theatrical"
            | "extended"
    ) || token.strip_suffix('p').is_some_and(|height| {
        matches!(
            height,
            "480" | "576" | "720" | "1080" | "1440" | "2160" | "4320"
        )
    })
}

fn companions_with_prefix<F>(
    index: &BTreeMap<String, Vec<PathBuf>>,
    media_stem: &str,
    separator: char,
    suffix_matches: F,
) -> Vec<PathBuf>
where
    F: Fn(&str) -> bool,
{
    let prefix = format!("{media_stem}{separator}");
    index
        .range(prefix.clone()..)
        .take_while(|(stem, _)| stem.starts_with(&prefix))
        .filter(|(stem, _)| suffix_matches(&stem[prefix.len()..]))
        .flat_map(|(_, paths)| paths.iter().cloned())
        .collect()
}

fn is_image_sidecar_suffix(suffix: &str) -> bool {
    DIRECTORY_IMAGE_STEMS.iter().any(|stem| {
        suffix == *stem
            || suffix
                .strip_prefix(stem)
                .map(|number| number.trim_start_matches(['-', '_', '.']))
                .is_some_and(|number| {
                    !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit())
                })
    })
}

fn normalized_ignored_extensions(options: &ScanOptions) -> HashSet<String> {
    options
        .ignore_extensions
        .iter()
        .map(|extension| {
            extension
                .trim()
                .trim_start_matches('.')
                .to_ascii_lowercase()
        })
        .filter(|extension| !extension.is_empty())
        .collect()
}

pub(crate) fn is_bdmv_stream_directory(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case("stream"))
        && path
            .parent()
            .and_then(Path::file_name)
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.eq_ignore_ascii_case("bdmv"))
}

/// Returns true if the path is a hidden file/directory (starts with '.').
fn is_hidden(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .map(|n| n.starts_with('.'))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hidden_detection() {
        assert!(is_hidden(Path::new("/media/.hidden")));
        assert!(!is_hidden(Path::new("/media/movie")));
        assert!(!is_hidden(Path::new("/media/movie.mkv")));
    }

    #[test]
    fn manual_refresh_keeps_episode_artwork_separate_from_shared_folder_art() {
        let index = CompanionIndex::new(
            [
                "EP01.NFO",
                "EP01.custom.jpg",
                "ep010.jpg",
                "folder.png",
                "tvshow.nfo",
            ]
            .into_iter()
            .map(PathBuf::from)
            .collect(),
        );
        assert_eq!(index.nfo("ep01"), Some(PathBuf::from("EP01.NFO")));
        assert_eq!(index.nfo("ep02"), None);
        assert_eq!(
            index.refresh_images("ep01", false),
            [PathBuf::from("EP01.custom.jpg")]
        );
        assert_eq!(
            index.refresh_images("ep02", true),
            [PathBuf::from("folder.png")]
        );
        let poster = Path::new("Season01-poster.tbn");
        assert!(is_tv_folder_artwork(poster, "Season"));
        assert!(!is_tv_folder_artwork(poster, "Series"));
    }

    #[test]
    fn subtitle_companion_matching_is_case_insensitive_and_boundary_aware() {
        let index = CompanionIndex::new(
            [
                "movie.en.srt",
                "电影.zh-CN.srt",
                "Movie 2.en.srt",
                "MovieExtra.srt",
            ]
            .map(PathBuf::from)
            .to_vec(),
        );
        for (media, expected) in [
            ("Movie.mkv", "movie.en.srt"),
            ("电影.mkv", "电影.zh-CN.srt"),
        ] {
            let item = build_discovered_item(Path::new("."), media.into(), &index, false, false);
            assert_eq!(item.subtitle_paths, [PathBuf::from(expected)]);
        }
    }

    #[tokio::test]
    async fn incomplete_directory_listing_discards_partial_entries() -> std::io::Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        tokio::fs::write(root.join("Movie.mkv"), b"video").await?;

        for timeout in [false, true] {
            let mut entries = tokio::fs::read_dir(root).await?;
            let movie = entries.next_entry().await?;
            let mut result = ScanResult::default();
            // The listing fails before a matching subtitle could be discovered.
            let mut scripted = Vec::new();
            if let Some(entry) = movie {
                scripted.push(ScriptedDirItem::Entry(entry));
            }
            scripted.push(if timeout {
                ScriptedDirItem::Hang
            } else {
                ScriptedDirItem::Error(std::io::Error::other("interrupted directory listing"))
            });
            let batch = tokio::time::timeout(
                Duration::from_secs(1),
                read_directory_files_with(
                    root,
                    &mut result,
                    &ScanOptions::default(),
                    &HashSet::new(),
                    Duration::from_millis(10),
                    DirEntryStream::Scripted(scripted.into_iter()),
                ),
            )
            .await
            .expect("directory enumeration did not stop after the failed entry");

            assert_eq!(result.total_files_scanned, 1);
            assert_eq!(result.errors.len(), 1, "{:?}", result.errors);
            assert!(batch.is_none(), "partial batch escaped (timeout={timeout})");
            assert_eq!(!result.timed_out_directories.is_empty(), timeout);
        }
        Ok(())
    }

    #[tokio::test]
    async fn directory_movie_nfo_is_shared_by_multiple_versions() {
        let temp_dir = tempfile::tempdir().unwrap();
        let root = temp_dir.path();
        let movie_nfo = root.join("movie.nfo");
        std::fs::write(&movie_nfo, "<movie />").unwrap();
        std::fs::write(root.join("Train.to.Busan.2016.1080p.mkv"), "").unwrap();
        std::fs::write(root.join("Train.to.Busan.2016.2160p.mkv"), "").unwrap();

        let result = scan_directory(root, Arc::new(Semaphore::new(4)), &ScanOptions::default())
            .await
            .unwrap();

        assert_eq!(result.items.len(), 2);
        assert!(
            result
                .items
                .iter()
                .all(|item| item.nfo_path.as_deref() == Some(movie_nfo.as_path()))
        );
    }

    #[tokio::test]
    async fn directory_movie_nfo_is_not_shared_by_unrelated_flat_movies() {
        let temp_dir = tempfile::tempdir().unwrap();
        let root = temp_dir.path();
        std::fs::write(root.join("movie.nfo"), "<movie />").unwrap();
        std::fs::write(root.join("First.Movie.2020.1080p.mkv"), "").unwrap();
        std::fs::write(root.join("Second.Movie.2021.2160p.mkv"), "").unwrap();

        let result = scan_directory(root, Arc::new(Semaphore::new(2)), &ScanOptions::default())
            .await
            .unwrap();

        assert!(result.items.iter().all(|item| item.nfo_path.is_none()));
    }

    #[tokio::test]
    async fn streaming_scan_delivers_items_without_retaining_result_items() {
        let temp_dir = tempfile::tempdir().unwrap();
        let root = temp_dir.path().to_path_buf();
        std::fs::write(root.join("One.mkv"), "").unwrap();
        std::fs::write(root.join("Two.mkv"), "").unwrap();

        let (sender, mut receiver) = mpsc::channel(1);
        let targets = vec![ScanTarget::RecursiveDir(root)];
        let task = tokio::spawn(async move {
            scan_targets_stream_with_options_cancelable(
                &targets,
                Arc::new(Semaphore::new(2)),
                &ScanOptions::default(),
                &sender,
                None,
            )
            .await
            .unwrap()
        });
        let mut discovered = Vec::new();
        while let Some(item) = receiver.recv().await {
            discovered.push(item.media_path);
        }
        let result = task.await.unwrap();

        discovered.sort();
        assert_eq!(discovered.len(), 2);
        assert!(result.items.is_empty());
        assert_eq!(result.errors, Vec::<String>::new());
    }

    #[tokio::test]
    async fn streaming_scan_stops_when_the_consumer_is_gone() {
        let temp_dir = tempfile::tempdir().unwrap();
        let root = temp_dir.path().join("first");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("One.mkv"), "").unwrap();
        let missing_second_root = temp_dir.path().join("missing");
        let (sender, receiver) = mpsc::channel(1);
        drop(receiver);

        let result = scan_targets_stream_with_options_cancelable(
            &[
                ScanTarget::RecursiveDir(root),
                ScanTarget::RecursiveDir(missing_second_root),
            ],
            Arc::new(Semaphore::new(2)),
            &ScanOptions::default(),
            &sender,
            None,
        )
        .await
        .unwrap();

        assert!(result.errors.is_empty());
    }

    #[tokio::test]
    async fn recognizes_named_sidecar_images_and_normalized_ignored_extensions() {
        let temp_dir = tempfile::tempdir().unwrap();
        let root = temp_dir.path();
        let poster = root.join("Movie-poster.jpg");
        let fanart = root.join("Movie.fanart-1.png");
        std::fs::write(root.join("Movie.mkv"), "").unwrap();
        std::fs::write(root.join("Ignored.ISO"), "").unwrap();
        std::fs::write(&poster, "image").unwrap();
        std::fs::write(&fanart, "image").unwrap();

        let result = scan_directory(
            root,
            Arc::new(Semaphore::new(2)),
            &ScanOptions {
                ignore_extensions: vec![" .Iso ".into()],
                ..Default::default()
            },
        )
        .await
        .unwrap();

        assert_eq!(result.items.len(), 1);
        assert_eq!(result.items[0].media_path, root.join("Movie.mkv"));
        let mut expected_images = vec![fanart, poster];
        expected_images.sort_unstable();
        assert_eq!(result.items[0].image_paths, expected_images);
    }

    #[tokio::test]
    async fn same_name_nfo_takes_precedence_over_directory_movie_nfo() {
        let temp_dir = tempfile::tempdir().unwrap();
        let root = temp_dir.path();
        let movie_nfo = root.join("movie.nfo");
        let release_nfo = root.join("Iron.Man.3.1080p.nfo");
        std::fs::write(&movie_nfo, "<movie />").unwrap();
        std::fs::write(&release_nfo, "<movie><title>Specific</title></movie>").unwrap();
        std::fs::write(root.join("Iron.Man.3.1080p.mkv"), "").unwrap();
        std::fs::write(root.join("Iron.Man.3.2160p.mkv"), "").unwrap();

        let result = scan_directory(root, Arc::new(Semaphore::new(4)), &ScanOptions::default())
            .await
            .unwrap();
        let item_by_name = |name: &str| {
            result
                .items
                .iter()
                .find(|item| item.media_path.file_name().is_some_and(|file| file == name))
                .unwrap()
        };

        assert_eq!(
            item_by_name("Iron.Man.3.1080p.mkv").nfo_path.as_deref(),
            Some(release_nfo.as_path())
        );
        assert_eq!(
            item_by_name("Iron.Man.3.2160p.mkv").nfo_path.as_deref(),
            Some(movie_nfo.as_path())
        );
    }

    #[tokio::test]
    async fn show_level_nfo_is_not_applied_to_multiple_episodes() {
        let temp_dir = tempfile::tempdir().unwrap();
        let root = temp_dir.path();
        std::fs::write(root.join("tvshow.nfo"), "<tvshow />").unwrap();
        std::fs::write(root.join("Example.S01E01.mkv"), "").unwrap();
        std::fs::write(root.join("Example.S01E02.mkv"), "").unwrap();

        let result = scan_directory(root, Arc::new(Semaphore::new(4)), &ScanOptions::default())
            .await
            .unwrap();

        assert!(result.items.iter().all(|item| item.nfo_path.is_none()));
    }

    #[tokio::test]
    async fn skips_bdmv_stream_segments_without_affecting_other_media_paths() {
        let temp_dir = tempfile::tempdir().unwrap();
        let root = temp_dir.path();
        let bdmv_stream = root.join("BdMv").join("sTrEaM");
        let ordinary_stream = root.join("extras").join("STREAM");
        std::fs::create_dir_all(&bdmv_stream).unwrap();
        std::fs::create_dir_all(&ordinary_stream).unwrap();

        std::fs::write(bdmv_stream.join("00000.strm"), "remote segment").unwrap();
        std::fs::write(bdmv_stream.join("00001.m2ts"), "segment").unwrap();
        std::fs::write(root.join("Movie.iso"), "disc image").unwrap();
        std::fs::write(root.join("Feature.m2ts"), "standalone transport stream").unwrap();
        std::fs::write(ordinary_stream.join("clip.strm"), "ordinary stream").unwrap();

        let result = scan_directory(root, Arc::new(Semaphore::new(4)), &ScanOptions::default())
            .await
            .unwrap();
        let paths = result
            .items
            .iter()
            .map(|item| item.media_path.strip_prefix(root).unwrap().to_path_buf())
            .collect::<Vec<_>>();

        assert_eq!(paths.len(), 3);
        assert!(paths.contains(&PathBuf::from("Movie.iso")));
        assert!(paths.contains(&PathBuf::from("Feature.m2ts")));
        assert!(paths.contains(&PathBuf::from("extras/STREAM/clip.strm")));
        assert!(paths.iter().all(|path| !path.starts_with("BdMv/sTrEaM")));
    }

    #[tokio::test]
    async fn ignores_small_sample_videos_without_touching_full_movies_or_strm() {
        let temp_dir = tempfile::tempdir().unwrap();
        let root = temp_dir.path();
        std::fs::create_dir_all(root.join("Sample")).unwrap();
        std::fs::write(root.join("Movie.2024.1080p.mkv"), vec![0u8; 2048]).unwrap();
        std::fs::write(root.join("Movie.2024.SAMPLE.mkv"), vec![0u8; 512]).unwrap();
        std::fs::write(root.join("Sample").join("preview.mp4"), vec![0u8; 512]).unwrap();
        std::fs::write(root.join("The.Sampler.2024.mkv"), vec![0u8; 512]).unwrap();
        std::fs::write(root.join("Movie.sample.strm"), "https://example.test/v.mp4").unwrap();

        let opts = ScanOptions {
            sample_ignore_size: 1024,
            ..Default::default()
        };
        let result = scan_directory(root, Arc::new(Semaphore::new(4)), &opts)
            .await
            .unwrap();
        let names = result
            .items
            .iter()
            .map(|item| {
                item.media_path
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .to_string()
            })
            .collect::<Vec<_>>();

        assert!(names.contains(&"Movie.2024.1080p.mkv".to_string()));
        assert!(names.contains(&"The.Sampler.2024.mkv".to_string()));
        assert!(names.contains(&"Movie.sample.strm".to_string()));
        assert!(!names.contains(&"Movie.2024.SAMPLE.mkv".to_string()));
        assert!(!names.contains(&"preview.mp4".to_string()));
    }

    #[tokio::test]
    async fn discovers_an_unambiguous_single_stream_bdmv_package() {
        let temp_dir = tempfile::tempdir().unwrap();
        let root = temp_dir.path();
        let bdmv_stream = root.join("BDMV").join("STREAM");
        std::fs::create_dir_all(&bdmv_stream).unwrap();
        std::fs::write(
            bdmv_stream.join("00800.strm"),
            "https://example.test/main.m2ts",
        )
        .unwrap();

        let result = scan_directory(root, Arc::new(Semaphore::new(2)), &ScanOptions::default())
            .await
            .unwrap();

        assert_eq!(result.items.len(), 1);
        assert_eq!(result.items[0].media_path, bdmv_stream.join("00800.strm"));
    }

    #[tokio::test]
    async fn single_episode_does_not_bind_tvshow_or_season_nfo_and_multiversion_movie_shares_folder_artwork()
     {
        let temp_dir = tempfile::tempdir().unwrap();
        let root = temp_dir.path();

        // Single-episode TV season dir with tvshow.nfo and season.nfo
        let tv_dir = root.join("Show").join("Season 01");
        std::fs::create_dir_all(&tv_dir).unwrap();
        std::fs::write(tv_dir.join("Show.S01E01.mkv"), vec![0u8; 4096]).unwrap();
        std::fs::write(tv_dir.join("tvshow.nfo"), "<tvshow/>").unwrap();
        std::fs::write(tv_dir.join("season.nfo"), "<season/>").unwrap();

        // Multi-version movie folder with shared poster.jpg
        let mv_dir = root.join("Dune (2021)");
        std::fs::create_dir_all(&mv_dir).unwrap();
        std::fs::write(mv_dir.join("Dune (2021) - 1080p.mkv"), vec![0u8; 4096]).unwrap();
        std::fs::write(mv_dir.join("Dune (2021) - 4K.mkv"), vec![0u8; 4096]).unwrap();
        std::fs::write(mv_dir.join("poster.jpg"), vec![0xff, 0xd8, 0xff, 0xe0]).unwrap();

        let result = scan_directory(root, Arc::new(Semaphore::new(4)), &ScanOptions::default())
            .await
            .unwrap();
        let ep = result
            .items
            .iter()
            .find(|i| i.media_path.ends_with("Show.S01E01.mkv"))
            .unwrap();
        assert_eq!(
            ep.nfo_path, None,
            "Single-episode TV folder must NEVER attach tvshow.nfo or season.nfo to an episode"
        );

        let mv_items: Vec<_> = result
            .items
            .iter()
            .filter(|i| i.media_path.parent() == Some(mv_dir.as_path()))
            .collect();
        assert_eq!(mv_items.len(), 2);
        for mv in mv_items {
            assert!(
                mv.image_paths.iter().any(|p| p.ends_with("poster.jpg")),
                "Multi-version movie folder must share folder-level poster.jpg, got {:?}",
                mv.image_paths
            );
        }
    }

    #[tokio::test]
    async fn shallow_dir_target_discovers_root_files_without_recursing_into_subdirectories() {
        let temp_dir = tempfile::tempdir().unwrap();
        let root = temp_dir.path();
        std::fs::write(root.join("RootMovie.mkv"), vec![0u8; 4096]).unwrap();
        let nested = root.join("NestedMovie");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(nested.join("NestedMovie.mkv"), vec![0u8; 4096]).unwrap();

        let (tx, mut rx) = mpsc::channel(16);
        let _ = scan_targets_stream_with_options_cancelable(
            &[ScanTarget::ShallowDir(root.to_path_buf())],
            Arc::new(Semaphore::new(4)),
            &ScanOptions::default(),
            &tx,
            None,
        )
        .await
        .unwrap();
        drop(tx);

        let mut discovered = Vec::new();
        while let Some(item) = rx.recv().await {
            discovered.push(item.media_path);
        }
        assert_eq!(discovered, vec![root.join("RootMovie.mkv")]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn follows_symlinked_subdirectories_and_breaks_symlink_cycles() {
        let temp_dir = tempfile::tempdir().unwrap();
        let library_root = temp_dir.path().join("library");
        let external_nas = temp_dir.path().join("nas_volume").join("SciFi");
        std::fs::create_dir_all(&library_root).unwrap();
        std::fs::create_dir_all(&external_nas).unwrap();
        let nas_movie = external_nas.join("Interstellar (2014).mkv");
        std::fs::write(&nas_movie, b"video").unwrap();

        // Symlinked subdirectory into external volume + cycle back to library root + dangling symlink
        let linked_subdir = library_root.join("MountedSciFi");
        std::os::unix::fs::symlink(&external_nas, &linked_subdir).unwrap();
        std::os::unix::fs::symlink(&library_root, external_nas.join("cycle_back_to_root")).unwrap();
        std::os::unix::fs::symlink(
            temp_dir.path().join("nonexistent_target"),
            library_root.join("dangling_link"),
        )
        .unwrap();

        let result = scan_directory(
            &library_root,
            Arc::new(Semaphore::new(4)),
            &ScanOptions::default(),
        )
        .await
        .unwrap();

        assert!(result.errors.is_empty(), "errors: {:?}", result.errors);
        assert_eq!(result.items.len(), 1);
        assert_eq!(
            result.items[0].media_path,
            linked_subdir.join("Interstellar (2014).mkv")
        );
    }

    #[tokio::test]
    async fn transient_not_found_entry_does_not_abort_directory_scan() -> std::io::Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let keep_movie = root.join("KeepMovie.mkv");
        let keep_sub = root.join("KeepMovie.zh.srt");
        let temp_part = root.join("Transient.mkv");
        tokio::fs::write(&keep_movie, b"video").await?;
        tokio::fs::write(&keep_sub, b"1\n00:00:01,000 --> 00:00:02,000\nHi\n").await?;
        tokio::fs::write(&temp_part, b"part").await?;

        let mut entries = tokio::fs::read_dir(root).await?;
        let mut collected = Vec::new();
        while let Some(entry) = entries.next_entry().await? {
            collected.push(entry);
        }
        // Unlink the transient file after readdir snapshot and also inject a NotFound from next_entry.
        tokio::fs::remove_file(&temp_part).await?;

        let mut scripted = vec![ScriptedDirItem::Error(std::io::Error::from(
            std::io::ErrorKind::NotFound,
        ))];
        scripted.extend(collected.into_iter().map(ScriptedDirItem::Entry));
        let mut result = ScanResult::default();
        let batch = read_directory_files_with(
            root,
            &mut result,
            &ScanOptions {
                sample_ignore_size: 1024,
                ..Default::default()
            },
            &HashSet::new(),
            Duration::from_secs(1),
            DirEntryStream::Scripted(scripted.into_iter()),
        )
        .await
        .expect("transient NotFound must not abort directory listing");

        assert!(result.errors.is_empty(), "{:?}", result.errors);
        assert!(batch.media.contains(&keep_movie));
        assert!(batch.companions.contains(&keep_sub));
        Ok(())
    }

    #[tokio::test]
    async fn single_episode_in_season_folder_never_inherits_directory_poster_as_primary() {
        let temp_dir = tempfile::tempdir().unwrap();
        let root = temp_dir.path();
        let season_dir = root.join("Severance (2022)").join("Season 01");
        std::fs::create_dir_all(&season_dir).unwrap();
        std::fs::write(season_dir.join("Severance.S01E01.mkv"), b"video").unwrap();
        std::fs::write(season_dir.join("poster.jpg"), b"season-2x3-poster").unwrap();
        std::fs::write(season_dir.join("fanart.jpg"), b"season-backdrop").unwrap();
        let ep_thumb = season_dir.join("Severance.S01E01-thumb.jpg");
        std::fs::write(&ep_thumb, b"episode-16x9-still").unwrap();

        // Also check flat single-episode folder without "Season 01" name
        let flat_show_dir = root.join("MiniSeries");
        std::fs::create_dir_all(&flat_show_dir).unwrap();
        std::fs::write(flat_show_dir.join("MiniSeries.S01E01.mkv"), b"video").unwrap();
        std::fs::write(flat_show_dir.join("poster.jpg"), b"show-2x3-poster").unwrap();

        let result = scan_directory(root, Arc::new(Semaphore::new(4)), &ScanOptions::default())
            .await
            .unwrap();
        assert_eq!(result.items.len(), 2);

        let s01e01 = result
            .items
            .iter()
            .find(|item| item.media_path.ends_with("Severance.S01E01.mkv"))
            .unwrap();
        assert_eq!(
            s01e01.image_paths,
            vec![ep_thumb],
            "Episode must keep its own -thumb sidecar but never inherit Season poster.jpg/fanart.jpg"
        );

        let flat_ep = result
            .items
            .iter()
            .find(|item| item.media_path.ends_with("MiniSeries.S01E01.mkv"))
            .unwrap();
        assert!(
            flat_ep.image_paths.is_empty(),
            "Single S01E01 episode in show folder must not inherit show poster.jpg, got {:?}",
            flat_ep.image_paths
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ancestor_cycle_detection_allows_non_cyclic_sibling_symlinks_and_caps_depth() {
        let temp_dir = tempfile::tempdir().unwrap();
        let root = temp_dir.path().join("library");
        let shared = temp_dir.path().join("external_shared");
        std::fs::create_dir_all(root.join("branch_a")).unwrap();
        std::fs::create_dir_all(root.join("branch_b")).unwrap();
        std::fs::create_dir_all(&shared).unwrap();
        std::fs::write(shared.join("SharedMovie.mkv"), b"video").unwrap();

        // Both sibling branches link to the same external folder (DAG, not an ancestor cycle).
        std::os::unix::fs::symlink(&shared, root.join("branch_a").join("linked")).unwrap();
        std::os::unix::fs::symlink(&shared, root.join("branch_b").join("linked")).unwrap();

        // Also build a chain deeper than MAX_SCAN_DIRECTORY_DEPTH to verify ceiling enforcement.
        let mut cursor = root.join("deep");
        for idx in 0..=(MAX_SCAN_DIRECTORY_DEPTH + 4) {
            cursor = cursor.join(format!("d{idx}"));
        }
        std::fs::create_dir_all(&cursor).unwrap();
        std::fs::write(cursor.join("TooDeep.mkv"), b"video").unwrap();

        let result = scan_directory(&root, Arc::new(Semaphore::new(4)), &ScanOptions::default())
            .await
            .unwrap();
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        let discovered: Vec<PathBuf> = result.items.into_iter().map(|i| i.media_path).collect();
        assert!(
            discovered.contains(&root.join("branch_a/linked/SharedMovie.mkv"))
                && discovered.contains(&root.join("branch_b/linked/SharedMovie.mkv")),
            "non-cyclic sibling symlinks must both be discovered: {discovered:?}"
        );
        assert!(
            discovered.iter().all(|p| !p.ends_with("TooDeep.mkv")),
            "files beyond MAX_SCAN_DIRECTORY_DEPTH must be skipped: {discovered:?}"
        );
    }

    #[tokio::test]
    async fn s_prefixed_movie_folders_and_movie_nfo_directories_inherit_folder_poster() {
        let temp_dir = tempfile::tempdir().unwrap();
        let root = temp_dir.path();

        // 1. Movie folder starting with "S-21 ..." without movie.nfo must NOT match SEASON_DIR_RE.
        let s21_dir = root.join("S-21 The Khmer Rouge Killing Machine (2003)");
        std::fs::create_dir_all(&s21_dir).unwrap();
        std::fs::write(
            s21_dir.join("S-21 The Khmer Rouge Killing Machine (2003).mkv"),
            b"video",
        )
        .unwrap();
        let s21_poster = s21_dir.join("poster.jpg");
        std::fs::write(&s21_poster, b"poster").unwrap();

        // 2. Folder explicitly marked with movie.nfo (and no tvshow/season.nfo) inherits poster.jpg.
        let explicit_movie_dir = root.join("Season of the Witch (2011)");
        std::fs::create_dir_all(&explicit_movie_dir).unwrap();
        std::fs::write(explicit_movie_dir.join("1x1_feature.mkv"), b"video").unwrap();
        std::fs::write(explicit_movie_dir.join("movie.nfo"), b"<movie/>").unwrap();
        let explicit_poster = explicit_movie_dir.join("poster.jpg");
        std::fs::write(&explicit_poster, b"poster").unwrap();

        // 3. Compact "S01" season directory still acts as TV season folder (does not attach poster.jpg).
        let s01_dir = root.join("Show").join("S01");
        std::fs::create_dir_all(&s01_dir).unwrap();
        std::fs::write(s01_dir.join("01 - Pilot.mkv"), b"video").unwrap();
        std::fs::write(s01_dir.join("poster.jpg"), b"season-poster").unwrap();

        let result = scan_directory(root, Arc::new(Semaphore::new(4)), &ScanOptions::default())
            .await
            .unwrap();
        let s21 = result
            .items
            .iter()
            .find(|i| i.media_path.parent() == Some(s21_dir.as_path()))
            .unwrap();
        assert_eq!(s21.image_paths, vec![s21_poster]);

        let explicit = result
            .items
            .iter()
            .find(|i| i.media_path.parent() == Some(explicit_movie_dir.as_path()))
            .unwrap();
        assert_eq!(explicit.image_paths, vec![explicit_poster]);

        let ep = result
            .items
            .iter()
            .find(|i| i.media_path.parent() == Some(s01_dir.as_path()))
            .unwrap();
        assert!(ep.image_paths.is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn non_not_found_symlink_and_subdir_io_errors_are_counted_without_dropping_readable_siblings()
     {
        use std::os::unix::fs::PermissionsExt;

        let temp_dir = tempfile::tempdir().unwrap();
        let root = temp_dir.path().join("library");
        std::fs::create_dir_all(&root).unwrap();
        let readable_movie = root.join("Readable (2024).mkv");
        std::fs::write(&readable_movie, b"video").unwrap();

        // 1. Dangling symlink (`ErrorKind::NotFound`) must still be silently skipped.
        std::os::unix::fs::symlink(
            temp_dir.path().join("missing_target.mkv"),
            root.join("dangling.mkv"),
        )
        .unwrap();

        // 2. Non-NotFound symlink I/O error (`ENOTDIR` via regular-file parent, works even as root).
        let regular_file = temp_dir.path().join("not_a_dir");
        std::fs::write(&regular_file, b"file").unwrap();
        std::os::unix::fs::symlink(
            regular_file.join("Child.mkv"),
            root.join("broken_mount_symlink.mkv"),
        )
        .unwrap();

        // 3. Self-referential symlink (`ELOOP`, non-NotFound) must also increment `result.errors`.
        let loop_link = root.join("self_loop_dir");
        std::os::unix::fs::symlink(&loop_link, &loop_link).unwrap();

        // 4. Optional `PermissionDenied` target parent when running as non-root.
        let locked_parent = temp_dir.path().join("locked_mount");
        let locked_sub = locked_parent.join("Movies");
        std::fs::create_dir_all(&locked_sub).unwrap();
        std::fs::write(locked_sub.join("HiddenByPerms.mkv"), b"video").unwrap();
        let perm_link = root.join("inaccessible_nas");
        std::os::unix::fs::symlink(&locked_sub, &perm_link).unwrap();
        std::fs::set_permissions(&locked_parent, std::fs::Permissions::from_mode(0o000)).unwrap();
        let perm_denied_active = std::fs::metadata(&perm_link).is_err();

        let result = scan_directory(&root, Arc::new(Semaphore::new(4)), &ScanOptions::default())
            .await
            .unwrap();

        // Restore permissions so `temp_dir` cleans up cleanly on drop.
        let _ = std::fs::set_permissions(&locked_parent, std::fs::Permissions::from_mode(0o755));

        let expected_min_errors = if perm_denied_active { 3 } else { 2 };
        assert!(
            result.errors.len() >= expected_min_errors,
            "expected at least {expected_min_errors} recorded scan errors, got {:?}",
            result.errors
        );
        assert!(
            result
                .items
                .iter()
                .any(|item| item.media_path == readable_movie),
            "readable sibling movie in the same directory must still be discovered"
        );
    }
}
