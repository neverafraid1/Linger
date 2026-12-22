//! Movie/episode filename and directory context parsing plus STRM helpers.

use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use tracing::warn;

/// 从文件名解析媒体名称和年份
/// "Big Buck Bunny (2008)" -> ("Big Buck Bunny", Some(2008))
pub(crate) fn parse_media_name(stem: &str) -> (String, Option<i32>) {
    static PARENTHESIZED_YEAR: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
            r"(?x)
            ^(?P<name>.*?)
            [\s._-]*[\(（](?P<year>(?:18|19|20)\d{2})[\)）]
            ",
        )
        .expect("parenthesized media year regex must compile")
    });

    if let Some(captures) = PARENTHESIZED_YEAR.captures(stem)
        && let Some(name) = captures.name("name")
        && let Some(year) = captures
            .name("year")
            .and_then(|value| value.as_str().parse::<i32>().ok())
        && year > 1888
        && year < 2100
    {
        return (name.as_str().trim().to_string(), Some(year));
    }
    (stem.to_string(), None)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MovieFolderContext {
    pub(crate) name: String,
    pub(crate) year: Option<i32>,
    pub(crate) source_group: String,
}

/// A year-named movie directory is only a candidate package boundary. It
/// groups files whose release title matches the directory, but never lets a
/// misplaced second film inherit the directory movie's presentation.
pub(crate) fn movie_folder_context(
    media_path: &Path,
    library_paths: &[PathBuf],
    file_stem: &str,
) -> Option<MovieFolderContext> {
    let direct_parent = media_path.parent()?;
    let bdmv_package = direct_parent
        .file_name()
        .is_some_and(|name| name.eq_ignore_ascii_case("stream"))
        && direct_parent
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|name| name.eq_ignore_ascii_case("bdmv"));
    let folder = if bdmv_package {
        direct_parent.parent()?.parent()?
    } else {
        direct_parent
    };
    if library_paths
        .iter()
        .any(|library_path| library_path == folder)
    {
        return None;
    }
    let folder_name = folder.file_name()?.to_str()?;
    let (name, year) = parse_media_name(folder_name);
    let year = year?;
    let folder_signature = movie_release_signature(folder_name);
    let file_signature = movie_release_signature(file_stem);
    if folder_signature.0.is_empty() {
        return None;
    }
    if !bdmv_package
        && (folder_signature.0 != file_signature.0
            || file_signature.1.is_some_and(|file_year| file_year != year))
    {
        return None;
    }
    (!name.trim().is_empty()).then(|| MovieFolderContext {
        name,
        year: Some(year),
        source_group: folder.to_string_lossy().to_string(),
    })
}

/// Normalize a release filename only enough to decide whether it belongs to
/// its year-named directory. This is deliberately local evidence: metadata
/// provider IDs may share a work across directories but cannot establish a
/// client-visible version group by themselves.
pub(crate) fn movie_release_signature(raw: &str) -> (String, Option<i32>) {
    const TECHNICAL_TOKENS: &[&str] = &[
        "4k", "8k", "480p", "576p", "720p", "1080p", "1440p", "2160p", "4320p", "web", "webrip",
        "webdl", "web-dl", "bluray", "blu-ray", "bdrip", "remux", "uhd", "hdr", "hdr10", "dv",
        "dovi", "h264", "h265", "x264", "x265", "hevc", "avc", "aac", "dts", "truehd", "atmos",
        "ddp", "flac", "ma", "bit", "proper", "repack",
    ];

    let normalized =
        replace_separator_dots(raw).replace(['_', '-', '[', ']', '(', ')', '{', '}'], " ");
    let mut title = Vec::new();
    let mut year = None;
    for raw_token in normalized.split_whitespace() {
        let token = raw_token.trim_matches(|ch: char| ch.is_ascii_punctuation());
        if token.is_empty() {
            continue;
        }
        let lower = token.to_ascii_lowercase();
        if lower == "tmdb" || lower == "imdb" || lower == "tvdb" {
            break;
        }
        if let Ok(candidate) = token.parse::<i32>()
            && (1900..=2099).contains(&candidate)
        {
            year = Some(candidate);
            continue;
        }
        if !title.is_empty() && TECHNICAL_TOKENS.contains(&lower.as_str()) {
            break;
        }
        title.push(lower);
    }
    (title.join(" "), year)
}

pub(crate) fn strm_display_file_stem(raw_stem: &str, is_strm: bool) -> String {
    if !is_strm {
        return raw_stem.to_string();
    }
    decode_percent_encoded_display_text(raw_stem).unwrap_or_else(|| raw_stem.to_string())
}

pub(crate) fn decode_percent_encoded_display_text(value: &str) -> Option<String> {
    if !value.contains('%') {
        return None;
    }

    let decoded = urlencoding::decode(value).ok()?.into_owned();
    (decoded != value && !decoded.contains('\0')).then_some(decoded)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedEpisodeName {
    pub(crate) series_name: String,
    pub(crate) series_search_name: String,
    pub(crate) year: Option<i32>,
    pub(crate) season_number: Option<i32>,
    pub(crate) episode_number: Option<i32>,
    pub(crate) episode_title: Option<String>,
    pub(crate) series_dir: Option<PathBuf>,
    pub(crate) season_dir: Option<PathBuf>,
}

pub(crate) fn series_scan_key(parsed: &ParsedEpisodeName) -> (String, Option<i32>) {
    (parsed.series_name.to_lowercase(), parsed.year)
}

impl ParsedEpisodeName {
    fn fallback(stem: &str) -> Self {
        let (name, year) = parse_media_name(stem);
        Self {
            series_name: name.clone(),
            series_search_name: name,
            year,
            season_number: None,
            episode_number: None,
            episode_title: None,
            series_dir: None,
            season_dir: None,
        }
    }
}

pub(crate) fn parse_episode_name_for_path(
    stem: &str,
    media_path: &Path,
    library_paths: &[PathBuf],
) -> ParsedEpisodeName {
    let path_context = episode_path_context(media_path, library_paths);
    if let Some(mut parsed) = parse_episode_name(stem) {
        if let Some(context) = path_context {
            // MoviePilot-style TV layouts use the directory above `Season N`
            // as the stable series identity. Filenames commonly use an
            // English release title (or contain no title at all), so grouping
            // by the filename would split one show into multiple Series rows.
            parsed.series_name = context.series_name;
            parsed.year = context.year.or(parsed.year);
            parsed.season_number = parsed.season_number.or(context.season_number);
            parsed.series_dir = context.series_dir;
            parsed.season_dir = context.season_dir;
        }
        return parsed;
    }
    ParsedEpisodeName::fallback_with_path(stem, media_path, library_paths)
}

impl ParsedEpisodeName {
    fn fallback_with_path(stem: &str, media_path: &Path, library_paths: &[PathBuf]) -> Self {
        let coordinates = parse_episode_coordinates(stem);
        let context = episode_path_context(media_path, library_paths);
        if let Some(context) = context {
            let (explicit_season, explicit_episode) = coordinates
                .map(|(season, episode)| (Some(season), Some(episode)))
                .unwrap_or((None, None));
            return Self {
                series_name: context.series_name.clone(),
                series_search_name: context.series_name,
                year: context.year,
                season_number: explicit_season.or(context.season_number),
                episode_number: explicit_episode
                    .or_else(|| contextual_episode_number(stem, context.season_number.is_some())),
                episode_title: None,
                series_dir: context.series_dir,
                season_dir: context.season_dir,
            };
        }
        Self::fallback(stem)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EpisodePathContext {
    pub(crate) series_name: String,
    pub(crate) year: Option<i32>,
    pub(crate) season_number: Option<i32>,
    pub(crate) series_dir: Option<PathBuf>,
    pub(crate) season_dir: Option<PathBuf>,
}

pub(crate) fn episode_path_context(
    media_path: &Path,
    library_paths: &[PathBuf],
) -> Option<EpisodePathContext> {
    static SEASON_DIRECTORY: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"(?i)^(?:season|s)[ ._-]*(?P<season>\d{1,4})$")
            .expect("season directory regex must compile")
    });

    for directory in media_path.parent()?.ancestors() {
        if is_library_root(directory, library_paths) {
            break;
        }
        let Some(directory_name) = directory.file_name() else {
            continue;
        };
        let directory_name = directory_name.to_string_lossy();
        let season_number = if directory_name.eq_ignore_ascii_case("special")
            || directory_name.eq_ignore_ascii_case("specials")
        {
            Some(0)
        } else {
            SEASON_DIRECTORY
                .captures(&directory_name)
                .and_then(|captures| {
                    captures
                        .name("season")
                        .and_then(|value| value.as_str().parse::<i32>().ok())
                })
        };
        let Some(season_number) = season_number else {
            continue;
        };
        let series_directory = directory.parent()?;
        if is_library_root(series_directory, library_paths) {
            return None;
        }
        return series_context_from_directory(
            series_directory,
            Some(season_number),
            Some(directory.to_path_buf()),
        );
    }

    parent_series_context(media_path, library_paths)
}

pub(crate) fn parent_series_context(
    media_path: &Path,
    library_paths: &[PathBuf],
) -> Option<EpisodePathContext> {
    static SEASON_BUNDLE: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
            r"(?ix)(?:^|[\s._-])S(?P<s_number>\d{1,4})(?:$|[\s._-])|Season[\s._-]*(?P<season_number>\d{1,4})|第[\s._-]*[0-9一二三四五六七八九十百]+[\s._-]*季",
        )
        .expect("season bundle regex must compile")
    });

    let direct_parent = media_path.parent()?;
    let direct_name = direct_parent.file_name()?.to_string_lossy();
    let bdmv_stream = direct_name.eq_ignore_ascii_case("stream")
        && direct_parent
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|name| name.eq_ignore_ascii_case("bdmv"));
    let bundle_captures = SEASON_BUNDLE.captures(&direct_name);
    let (series_directory, season_dir) = if bdmv_stream {
        (direct_parent.parent()?.parent()?, None)
    } else if bundle_captures.is_some() {
        (direct_parent.parent()?, Some(direct_parent.to_path_buf()))
    } else {
        (direct_parent, None)
    };
    if is_library_root(series_directory, library_paths) {
        return None;
    }
    let season_number = bundle_captures.and_then(|captures| {
        captures
            .name("s_number")
            .or_else(|| captures.name("season_number"))
            .and_then(|value| value.as_str().parse::<i32>().ok())
    });
    series_context_from_directory(series_directory, season_number, season_dir)
}

pub(crate) fn is_library_root(directory: &Path, library_paths: &[PathBuf]) -> bool {
    library_paths.iter().any(|root| root == directory)
}

pub(crate) fn series_context_from_directory(
    directory: &Path,
    season_number: Option<i32>,
    season_dir: Option<PathBuf>,
) -> Option<EpisodePathContext> {
    static PROVIDER_SUFFIX: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"(?ix)\s*\{\s*(?:tmdb|tmdbid|tvdb|tvdbid|imdb)[\s:_-]*\d+\s*\}\s*$")
            .expect("provider suffix regex must compile")
    });

    let raw_name = directory.file_name()?.to_string_lossy();
    if raw_name.eq_ignore_ascii_case("stream") || raw_name.eq_ignore_ascii_case("bdmv") {
        return None;
    }
    let without_provider = PROVIDER_SUFFIX.replace(&raw_name, "");
    let (series_name, year) = parse_media_name(without_provider.trim());
    (!series_name.trim().is_empty()).then_some(EpisodePathContext {
        series_name,
        year,
        season_number,
        series_dir: Some(directory.to_path_buf()),
        season_dir,
    })
}

pub(crate) fn parse_episode_coordinates(stem: &str) -> Option<(i32, i32)> {
    static COORDINATES: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
            r"(?ix)(?:^|[\s._-])S(?P<season>\d{1,4})[\s._-]*EP?(?P<episode>\d{1,4})(?:$|[^0-9])",
        )
        .expect("episode coordinates regex must compile")
    });

    let captures = COORDINATES.captures(stem)?;
    let season = captures.name("season")?.as_str().parse::<i32>().ok()?;
    let episode = captures.name("episode")?.as_str().parse::<i32>().ok()?;
    Some((season, episode))
}

pub(crate) fn contextual_episode_number(stem: &str, has_season_context: bool) -> Option<i32> {
    static EPISODE_ONLY: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"(?ix)(?:^|[\s._\-\[])EP?(?P<episode>\d{1,4})(?:$|[\s._\-\]])")
            .expect("episode-only regex must compile")
    });
    static CHINESE_EPISODE: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"第[\s._-]*(?P<episode>\d{1,4})[\s._-]*(?:集|话|話|期)")
            .expect("Chinese episode regex must compile")
    });
    static DASH_EPISODE: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"(?:^|[\s._])-[\s._]*(?P<episode>\d{1,4})(?:$|[\s._\-\[\(（「])")
            .expect("dash episode regex must compile")
    });
    static BRACKET_EPISODE: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"\[(?P<episode>\d{1,4})\]").expect("bracket episode regex must compile")
    });
    static LEADING_EPISODE: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"^(?P<episode>\d{1,4})(?:$|[\s._\-\[\(（「])")
            .expect("leading episode regex must compile")
    });

    let parse = |regex: &regex::Regex| {
        regex.captures(stem).and_then(|captures| {
            captures
                .name("episode")
                .and_then(|value| value.as_str().parse::<i32>().ok())
        })
    };

    parse(&EPISODE_ONLY).or_else(|| {
        has_season_context
            .then(|| {
                parse(&CHINESE_EPISODE)
                    .or_else(|| parse(&DASH_EPISODE))
                    .or_else(|| parse(&BRACKET_EPISODE))
                    .or_else(|| parse(&LEADING_EPISODE))
            })
            .flatten()
    })
}

pub(crate) fn parse_episode_name(stem: &str) -> Option<ParsedEpisodeName> {
    static EPISODE_NAME: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
            r"(?ix)
        ^(?P<title>.+?)
        (?:[\s._\-]+(?P<year>(?:19|20)\d{2}))?
        [\s._\-]*
        S(?P<season>\d{1,4})[\s._\-]*EP?(?P<episode>\d{1,4})
        (?:[\s._\-]+(?P<tail_year>(?:19|20)\d{2}))?
        (?P<tail>(?:[^0-9].*)?)$
        ",
        )
        .expect("episode filename regex must compile")
    });
    let caps = EPISODE_NAME.captures(stem)?;
    let raw_title = caps.name("title")?.as_str();
    let series_name = normalize_media_title(raw_title);
    if series_name.is_empty() {
        return None;
    }
    let year = caps
        .name("year")
        .or_else(|| caps.name("tail_year"))
        .and_then(|m| m.as_str().parse::<i32>().ok());
    let season_number = caps
        .name("season")
        .and_then(|m| m.as_str().parse::<i32>().ok());
    let episode_number = caps
        .name("episode")
        .and_then(|m| m.as_str().parse::<i32>().ok());
    let episode_title = caps
        .name("tail")
        .map(|m| normalize_episode_tail(m.as_str()))
        .filter(|s| !s.is_empty());

    Some(ParsedEpisodeName {
        series_name: series_name.clone(),
        series_search_name: series_name,
        year,
        season_number,
        episode_number,
        episode_title,
        series_dir: None,
        season_dir: None,
    })
}

/// Replace scene-release separator dots with spaces while preserving decimal
/// numbers embedded in titles (for example `0.5的男人`, `2.0`, or `99.9`),
/// without mistaking release boundaries such as `2023.1080p` or `1917.2019`.
pub(crate) fn replace_separator_dots(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = String::with_capacity(value.len());
    for (idx, ch) in value.char_indices() {
        if ch == '.' && !is_embedded_decimal_dot(bytes, idx) {
            out.push(' ');
        } else {
            out.push(ch);
        }
    }
    out
}

fn is_embedded_decimal_dot(bytes: &[u8], dot_idx: usize) -> bool {
    let mut left = dot_idx;
    while left > 0 && bytes[left - 1].is_ascii_digit() {
        left -= 1;
    }
    let digits_before = dot_idx - left;
    if !(1..=2).contains(&digits_before) {
        return false;
    }

    let mut right = dot_idx + 1;
    while right < bytes.len() && bytes[right].is_ascii_digit() {
        right += 1;
    }
    let digits_after = right - (dot_idx + 1);
    if !(1..=2).contains(&digits_after) {
        return false;
    }

    !bytes.get(right).is_some_and(u8::is_ascii_alphabetic)
}

pub(crate) fn normalize_media_title(raw: &str) -> String {
    let trimmed = raw.trim_matches(|ch: char| ch.is_whitespace() || matches!(ch, '.' | '_' | '-'));
    let normalized = replace_separator_dots(trimmed).replace('_', " ");
    normalized.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub(crate) fn normalize_episode_tail(raw: &str) -> String {
    let mut title = normalize_media_title(raw);
    let technical_tokens = [
        "480p", "576p", "720p", "1080p", "2160p", "web", "web-dl", "webrip", "bluray", "bdrip",
        "hdr", "dv", "h264", "h265", "x264", "x265", "hevc", "avc", "aac",
    ];
    let lower = title.to_ascii_lowercase();
    if technical_tokens
        .iter()
        .any(|token| lower.split_whitespace().any(|part| part == *token))
    {
        title.clear();
    }
    title
}

pub(crate) async fn read_resolved_strm_source(
    strm_path: &std::path::Path,
) -> Option<emby_media::strm::MediaSource> {
    let strm_content = match emby_media::strm::read_strm_file(strm_path).await {
        Ok(content) => content,
        Err(error) => {
            warn!(path = %strm_path.display(), %error, "Cannot read STRM file");
            return None;
        }
    };
    let Some(source) = emby_media::strm::resolve_strm_target(strm_path, &strm_content) else {
        warn!("STRM file is empty: {}", strm_path.display());
        return None;
    };
    Some(source)
}

pub(crate) fn replace_media_source_paths(
    media_sources: &serde_json::Value,
    target: &str,
) -> serde_json::Value {
    let mut next = media_sources.clone();
    let (protocol, is_remote) = media_protocol_for_strm_target(target);
    if let Some(sources) = next.as_array_mut() {
        for source in sources {
            if let Some(obj) = source.as_object_mut() {
                obj.insert("Path".into(), serde_json::json!(target));
                obj.insert("Protocol".into(), serde_json::json!(protocol));
                obj.insert("IsRemote".into(), serde_json::json!(is_remote));
            }
        }
    }
    next
}

pub(crate) fn media_protocol_for_strm_target(target: &str) -> (&'static str, bool) {
    let lower = target.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        ("Http", true)
    } else if lower.starts_with("rtmp://") {
        ("Rtmp", true)
    } else if lower.starts_with("rtsp://") {
        ("Rtsp", true)
    } else if target.contains("://") {
        // Keep the DTO consistent with MediaSource: unsupported or custom
        // URL schemes are still remote inputs, never filesystem paths.
        ("Http", true)
    } else {
        ("File", false)
    }
}

pub(crate) fn media_target_for_log(target: &str) -> String {
    if target.contains("://") {
        emby_media::strm::redact_media_url(target)
    } else {
        target.to_owned()
    }
}

pub(crate) fn is_strm_path(path: &str) -> bool {
    std::path::Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("strm"))
}

/// Strip volatile query parameters and fragments (such as expiring 115 / Alist
/// signed tokens) before deciding whether a STRM target actually switched to a
/// different underlying video asset.
pub(crate) fn strm_target_content_changed(old_target: Option<&str>, new_target: &str) -> bool {
    fn normalize(raw: &str) -> &str {
        let trimmed = raw.trim();
        let no_frag = trimmed.split('#').next().unwrap_or(trimmed);
        no_frag.split('?').next().unwrap_or(no_frag)
    }
    let Some(old) = old_target.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    normalize(old) != normalize(new_target)
}

pub(crate) fn is_remote_strm_target(strm_target: Option<&str>) -> bool {
    strm_target
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .is_some_and(|target| {
            emby_media::strm::MediaSource::from_resolved_strm_target(target).is_remote()
        })
}

pub(crate) fn media_streams_are_missing(media_streams: &serde_json::Value) -> bool {
    !media_streams.as_array().is_some_and(|streams| {
        streams.iter().any(|stream| {
            matches!(
                stream.get("Type").and_then(serde_json::Value::as_str),
                Some("Video" | "Audio")
            )
        })
    })
}

/// Determine whether an item should enter background media-info resolution
/// during a library scan:
/// - Local / local-STRM items without audio or video streams always qualify (sidecar or probe).
/// - Remote STRM items qualify when either remote STRM background probing is
///   explicitly enabled (`allow_remote_strm_probe`) OR a pre-computed
///   `-mediainfo.json` sidecar candidate is available (`has_sidecar_candidate`).
pub(crate) fn media_info_requires_background_probe(
    media_streams: &serde_json::Value,
    strm_target: Option<&str>,
    allow_remote_strm_probe: bool,
    has_sidecar_candidate: bool,
) -> bool {
    if !media_streams_are_missing(media_streams) {
        return false;
    }
    if is_remote_strm_target(strm_target) {
        allow_remote_strm_probe || has_sidecar_candidate
    } else {
        true
    }
}
