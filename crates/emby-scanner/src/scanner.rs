//! Library scanner — recursively discovers media files in directories.
//!
//! Uses tokio::sync::Semaphore to limit concurrent I/O operations,
//! preventing file descriptor exhaustion on large libraries.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use emby_core::error::AppResult;
use tokio::sync::{Semaphore, mpsc};
use tracing::{debug, warn};

use crate::formats::{is_media_file, is_nfo_file, is_subtitle_file};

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
}

/// Result of a directory scan.
#[derive(Debug, Default)]
pub struct ScanResult {
    pub items: Vec<DiscoveredItem>,
    pub total_files_scanned: usize,
    pub errors: Vec<String>,
}

/// Scan options derived from LibraryOptions.
#[derive(Debug, Clone, Default)]
pub struct ScanOptions {
    /// Skip hidden files/directories (IgnoreHiddenFiles)
    pub ignore_hidden: bool,
    /// File extensions to skip, e.g. ["iso", "img"] (IgnoreFileExtensions)
    pub ignore_extensions: Vec<String>,
}

/// Recursively scan a directory for media files.
pub async fn scan_directory(
    root: &Path,
    semaphore: Arc<Semaphore>,
    options: &ScanOptions,
) -> AppResult<ScanResult> {
    let mut result = ScanResult::default();
    let ignored_extensions = normalized_ignored_extensions(options);
    scan_recursive(
        root,
        &semaphore,
        &mut result,
        options,
        &ignored_extensions,
        None,
    )
    .await;
    Ok(result)
}

/// Stream discovered entries through a bounded channel instead of retaining an
/// entire library in memory.  The returned result contains counters and scan
/// errors only; every media item has been sent to `sender` before it returns.
pub async fn scan_directories_stream_with_options(
    paths: &[PathBuf],
    semaphore: Arc<Semaphore>,
    options: &ScanOptions,
    sender: &mpsc::Sender<DiscoveredItem>,
) -> AppResult<ScanResult> {
    let mut combined = ScanResult::default();
    let ignored_extensions = normalized_ignored_extensions(options);
    for path in paths {
        if !scan_recursive(
            path,
            &semaphore,
            &mut combined,
            options,
            &ignored_extensions,
            Some(sender),
        )
        .await
        {
            break;
        }
    }
    Ok(combined)
}

/// Scan multiple directories (e.g., all paths in a library).
pub async fn scan_directories(
    paths: &[PathBuf],
    semaphore: Arc<Semaphore>,
) -> AppResult<ScanResult> {
    scan_directories_with_options(paths, semaphore, &ScanOptions::default()).await
}

/// Scan multiple directories with explicit options.
pub async fn scan_directories_with_options(
    paths: &[PathBuf],
    semaphore: Arc<Semaphore>,
    options: &ScanOptions,
) -> AppResult<ScanResult> {
    let mut combined = ScanResult::default();

    for path in paths {
        match scan_directory(path, Arc::clone(&semaphore), options).await {
            Ok(mut r) => {
                combined.items.append(&mut r.items);
                combined.total_files_scanned += r.total_files_scanned;
                combined.errors.append(&mut r.errors);
            }
            Err(e) => {
                combined
                    .errors
                    .push(format!("Error scanning {}: {e}", path.display()));
            }
        }
    }

    Ok(combined)
}

/// Internal recursive scan implementation.
#[async_recursion::async_recursion]
async fn scan_recursive(
    dir: &Path,
    semaphore: &Arc<Semaphore>,
    result: &mut ScanResult,
    options: &ScanOptions,
    ignored_extensions: &HashSet<String>,
    sender: Option<&mpsc::Sender<DiscoveredItem>>,
) -> bool {
    // A Blu-ray title is a package, not one movie per transport-stream segment.
    // Keep ordinary `STREAM` directories scannable. A canonical BDMV package
    // with one stream is unambiguous; packages with multiple streams need a
    // playlist-aware reader before a main title can be selected safely.
    let is_bdmv_stream = is_bdmv_stream_directory(dir);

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

    let mut read_dir = match tokio::fs::read_dir(dir).await {
        Ok(rd) => rd,
        Err(e) => {
            warn!("Cannot read directory {}: {e}", dir.display());
            result
                .errors
                .push(format!("Cannot read {}: {e}", dir.display()));
            return true;
        }
    };

    let mut media_files: Vec<PathBuf> = Vec::new();
    let mut companion_files: Vec<PathBuf> = Vec::new();
    let mut subdirs: Vec<PathBuf> = Vec::new();

    loop {
        let entry = match read_dir.next_entry().await {
            Ok(Some(entry)) => entry,
            Ok(None) => break,
            Err(error) => {
                warn!(
                    "Cannot continue reading directory {}: {error}",
                    dir.display()
                );
                result.errors.push(format!(
                    "Cannot continue reading {}: {error}",
                    dir.display()
                ));
                break;
            }
        };
        result.total_files_scanned += 1;
        let path = entry.path();

        // IgnoreHiddenFiles
        if options.ignore_hidden && is_hidden(&path) {
            continue;
        }

        match entry.file_type().await {
            Ok(ft) if ft.is_dir() => {
                if !is_hidden(&path) || !options.ignore_hidden {
                    subdirs.push(path);
                }
            }
            Ok(ft) if ft.is_file() || ft.is_symlink() => {
                // IgnoreFileExtensions
                if !ignored_extensions.is_empty() {
                    let ext = path
                        .extension()
                        .and_then(|e| e.to_str())
                        .map(|e| e.trim_start_matches('.').to_ascii_lowercase())
                        .unwrap_or_default();
                    if ignored_extensions.contains(&ext) {
                        debug!("Skipping ignored extension: {}", path.display());
                        continue;
                    }
                }
                if is_media_file(&path) {
                    media_files.push(path);
                } else if is_nfo_file(&path)
                    || is_subtitle_file(&path)
                    || crate::formats::is_image_file(&path)
                {
                    companion_files.push(path);
                }
            }
            Err(e) => {
                warn!("Cannot stat {}: {e}", path.display());
                result
                    .errors
                    .push(format!("Cannot stat {}: {e}", path.display()));
            }
            _ => {}
        }
    }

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
        return true;
    }

    let single_media_in_dir = media_files.len() == 1;
    let directory_movie_nfo_is_shared = directory_contains_one_movie(&media_files);
    let companion_index = CompanionIndex::new(companion_files);
    for media_path in media_files {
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
                // multiple versions of the same movie. tvshow.nfo and season.nfo
                // retain their historical single-file fallback to avoid applying
                // show-level metadata to every episode in a flat directory.
                directory_movie_nfo_is_shared
                    .then(|| companion_index.nfo_by_stem.get("movie"))
                    .flatten()
            })
            .or_else(|| {
                if single_media_in_dir {
                    companion_index
                        .nfo_by_stem
                        .get("tvshow")
                        .or_else(|| companion_index.nfo_by_stem.get("season"))
                } else {
                    None
                }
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

        let mut image_paths = companion_index
            .images_by_stem
            .get(&normalized_stem)
            .cloned()
            .unwrap_or_default();
        for separator in ['-', '.'] {
            image_paths.extend(companions_with_prefix(
                &companion_index.images_by_stem,
                &normalized_stem,
                separator,
                is_image_sidecar_suffix,
            ));
        }
        if single_media_in_dir {
            for stem in DIRECTORY_IMAGE_STEMS {
                if let Some(paths) = companion_index.images_by_stem.get(stem) {
                    image_paths.extend(paths.iter().cloned());
                }
            }
        }
        image_paths.sort_unstable();
        image_paths.dedup();

        debug!("Discovered: {}", media_path.display());
        let item = DiscoveredItem {
            media_path,
            nfo_path,
            subtitle_paths,
            image_paths,
        };
        if let Some(sender) = sender {
            if sender.send(item).await.is_err() {
                return false;
            }
        } else {
            result.items.push(item);
        }
    }

    for subdir in subdirs {
        if !scan_recursive(
            &subdir,
            semaphore,
            result,
            options,
            ignored_extensions,
            sender,
        )
        .await
        {
            return false;
        }
    }
    true
}

const DIRECTORY_IMAGE_STEMS: [&str; 10] = [
    "poster",
    "folder",
    "cover",
    "fanart",
    "backdrop",
    "background",
    "banner",
    "thumb",
    "logo",
    "clearlogo",
];

struct CompanionIndex {
    nfo_by_stem: HashMap<String, PathBuf>,
    subtitles_by_stem: BTreeMap<String, Vec<PathBuf>>,
    images_by_stem: BTreeMap<String, Vec<PathBuf>>,
}

impl CompanionIndex {
    fn new(paths: Vec<PathBuf>) -> Self {
        let mut index = Self {
            nfo_by_stem: HashMap::new(),
            subtitles_by_stem: BTreeMap::new(),
            images_by_stem: BTreeMap::new(),
        };
        for path in paths {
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

fn is_bdmv_stream_directory(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case("stream"))
        && path
            .parent()
            .and_then(Path::file_name)
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.eq_ignore_ascii_case("bdmv"))
}

#[cfg(test)]
fn is_named_companion(candidate: &str, media_stem: &str) -> bool {
    let candidate = candidate.to_lowercase();
    let media_stem = media_stem.to_lowercase();
    candidate == media_stem
        || candidate
            .strip_prefix(&media_stem)
            .is_some_and(|suffix| suffix.starts_with('.'))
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
    fn subtitle_companion_matching_is_case_insensitive_and_boundary_aware() {
        assert!(is_named_companion("movie.en", "Movie"));
        assert!(is_named_companion("电影.zh-CN", "电影"));
        assert!(!is_named_companion("Movie 2.en", "Movie"));
        assert!(!is_named_companion("MovieExtra", "Movie"));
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
        let paths = vec![root];
        let task = tokio::spawn(async move {
            scan_directories_stream_with_options(
                &paths,
                Arc::new(Semaphore::new(2)),
                &ScanOptions::default(),
                &sender,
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

        let result = scan_directories_stream_with_options(
            &[root, missing_second_root],
            Arc::new(Semaphore::new(2)),
            &ScanOptions::default(),
            &sender,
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
}
