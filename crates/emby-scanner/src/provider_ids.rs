//! Extract and strip provider ID tags from
//! file names and folder paths (e.g. `[tmdbid-27205]`, `{tmdb-27205}`,
//! `[imdbid=tt1375666]`, `[tvdbid-81189]`).

use std::collections::HashMap;
use std::path::Path;
use std::sync::LazyLock;

use chrono::Datelike;

fn parse_provider_tag_inner(inner: &str) -> Option<(&'static str, String)> {
    let trimmed = inner.trim();
    let split_idx = trimmed.find(['-', '=', ':'])?;
    let raw_key = trimmed[..split_idx].trim();
    let raw_val = trimmed[split_idx + 1..].trim();
    if raw_val.is_empty() {
        return None;
    }

    match raw_key.to_ascii_lowercase().as_str() {
        "tmdb" | "tmdbid" => {
            if raw_val.chars().all(|c| c.is_ascii_digit()) {
                Some(("Tmdb", raw_val.to_string()))
            } else {
                None
            }
        }
        "tvdb" | "tvdbid" => {
            if raw_val.chars().all(|c| c.is_ascii_digit()) {
                Some(("Tvdb", raw_val.to_string()))
            } else {
                None
            }
        }
        "imdb" | "imdbid" => {
            let lower = raw_val.to_ascii_lowercase();
            if let Some(digits) = lower.strip_prefix("tt")
                && !digits.is_empty()
                && digits.chars().all(|c| c.is_ascii_digit())
            {
                Some(("Imdb", lower))
            } else {
                None
            }
        }
        "bangumi" | "bangumiid" | "bgm" | "bgmid" => {
            if raw_val.chars().all(|c| c.is_ascii_digit()) {
                Some(("Bangumi", raw_val.to_string()))
            } else {
                None
            }
        }
        _ => None,
    }
}

fn find_bracketed_tags(text: &str) -> Vec<(usize, usize, &'static str, String)> {
    let mut matches = Vec::new();
    let bytes = text.as_bytes();
    let mut idx = 0;
    while idx < bytes.len() {
        let close = match bytes[idx] {
            b'[' => b']',
            b'{' => b'}',
            _ => {
                idx += 1;
                continue;
            }
        };
        let start = idx;
        if let Some(rel_end) = text[start + 1..].find(close as char) {
            let end = start + 1 + rel_end;
            let inner = &text[start + 1..end];
            if let Some((provider, value)) = parse_provider_tag_inner(inner) {
                matches.push((start, end + 1, provider, value));
            }
            idx = end + 1;
        } else {
            idx += 1;
        }
    }
    matches
}

/// Replace scene-release separator dots with spaces while preserving decimal
/// numbers embedded in titles (such as `0.5的男人` or `2.0`).
pub fn replace_separator_dots(value: &str) -> String {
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

/// An unbracketed number far in the future is usually part of the title.
pub fn is_release_year(year: i32) -> bool {
    (1900..=chrono::Utc::now().year() + 2).contains(&year)
}

fn strip_release_group(title: &str, has_technical_marker: bool) -> &str {
    let Some((base, group)) = title.rsplit_once('-') else {
        return title;
    };
    let group = group.trim();
    let loud = has_technical_marker
        && group.len() >= 3
        && group
            .bytes()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit());
    let base_lower = base.to_ascii_lowercase();
    let after_codec = base_lower.ends_with("h.264")
        || base_lower.ends_with("h.265")
        || base.rsplit([' ', '.', '_']).next().is_some_and(|part| {
            matches!(
                part.to_ascii_lowercase().as_str(),
                "x264"
                    | "x265"
                    | "h264"
                    | "h265"
                    | "hevc"
                    | "avc"
                    | "aac"
                    | "dts"
                    | "flac"
                    | "remux"
                    | "bluray"
                    | "webrip"
                    | "hdr"
                    | "hdr10"
                    | "dv"
                    | "atmos"
                    | "web-dl"
            )
        });
    if (loud || after_codec)
        && group.bytes().all(|c| c.is_ascii_alphanumeric())
        && group.bytes().any(|c| c.is_ascii_alphabetic())
        && !title.to_ascii_lowercase().ends_with("blu-ray")
    {
        base
    } else {
        title
    }
}

/// Strip whole release tokens, keeping title words on both sides and decimal dots.
pub fn clean_release_title(value: &str) -> String {
    static TECHNICAL: LazyLock<Option<regex::Regex>> = LazyLock::new(|| {
        regex::Regex::new(
            r"(?ix)\b(?:
            [48]k|(?:480|576|720|1080|1440|2160|4320)p|web[-\s]?dl|webrip|blu-?ray|
            bdrip|remux|uhd|hdr(?:10)?|dv|dovi|[hx]\s?26[45]|hevc|avc|10bit|atmos|
            truehd|dts|aac|flac|ddp|proper|repack|中字|国语|双语|繁中|简中|(?:cd|disc|part)\d+
        )\b",
        )
        .ok()
    });
    static EMPTY_BRACKETS: LazyLock<Option<regex::Regex>> =
        LazyLock::new(|| regex::Regex::new(r"\[\s*\]|\(\s*\)|\{\s*\}|【\s*】|（\s*）").ok());
    let raw = value.trim();
    let has_technical_marker = TECHNICAL.as_ref().is_some_and(|re| {
        raw.rsplit_once('-')
            .is_some_and(|(base, _)| re.is_match(&replace_separator_dots(base).replace('_', " ")))
    });
    let mut title =
        replace_separator_dots(strip_release_group(raw, has_technical_marker)).replace('_', " ");
    if let Some(re) = TECHNICAL.as_ref() {
        title = re.replace_all(&title, " ").into_owned();
    }
    if let Some(re) = EMPTY_BRACKETS.as_ref() {
        title = re.replace_all(&title, " ").into_owned();
    }
    title
        .trim_matches(|ch: char| ch.is_whitespace() || ch == '-')
        .split_whitespace()
        .filter(|word| *word != "-")
        .collect::<Vec<_>>()
        .join(" ")
}

/// Only one or two season digits and two or three episode digits are valid
/// here. This excludes common image dimensions and aspect ratios.
pub fn x_episode_marker(stem: &str) -> Option<(std::ops::Range<usize>, i32, i32)> {
    static MARKER: LazyLock<Option<regex::Regex>> = LazyLock::new(|| {
        regex::Regex::new(r"(?i)(?:^|[\s._-])(([0-9]{1,2})x([0-9]{2,3}))(?:$|[\s._-])").ok()
    });
    let captures = MARKER.as_ref()?.captures(stem)?;
    Some((
        captures.get(1)?.range(),
        captures.get(2)?.as_str().parse().ok()?,
        captures.get(3)?.as_str().parse().ok()?,
    ))
}

/// Folder-level package grouping and provider tag inheritance use the same
/// normalized title and year.
pub fn movie_release_signature(raw: &str) -> (String, Option<i32>) {
    let stripped = strip_provider_id_tags(raw);
    let normalized = clean_release_title(&stripped)
        .replace(['-', '[', ']', '(', ')', '{', '}', '（', '）'], " ");
    let mut title = Vec::new();
    let mut year = None;
    for raw_token in normalized.split_whitespace() {
        let token = raw_token.trim_matches(|ch: char| ch.is_ascii_punctuation());
        if token.is_empty() {
            continue;
        }
        let lower = token.to_ascii_lowercase();
        if matches!(lower.as_str(), "tmdb" | "imdb" | "tvdb" | "bangumi") {
            break;
        }
        if !title.is_empty()
            && let Ok(candidate) = token.parse::<i32>()
            && is_release_year(candidate)
        {
            year = Some(candidate);
            continue;
        }
        if !title.is_empty() && matches!(lower.as_str(), "web" | "ma" | "bit") {
            break;
        }
        title.push(lower);
    }
    (title.join(" "), year)
}

/// Extract trusted provider IDs (`Tmdb`, `Imdb`, `Tvdb`, `Bangumi`) from
/// bracketed or braced tags within a single text segment (filename stem or
/// folder name).
pub fn extract_provider_ids_from_text(text: &str) -> HashMap<String, String> {
    let mut ids = HashMap::new();
    for (_, _, provider, value) in find_bracketed_tags(text) {
        ids.entry(provider.to_string()).or_insert(value);
    }
    ids
}

/// Extract provider IDs from a media file or folder path according to item type.
///
/// - `Movie` / `Video`: inspects filename stem first; inherits immediate movie
///   folder tags ONLY for confirmed BDMV packages OR when the file's normalized
///   release title & year match the parent folder (so a misplaced second film
///   dropped inside another movie's folder never inherits the wrong ID).
///   Filename tags always take precedence over folder tags on the same provider.
/// - `Series`: inspects the series directory name.
/// - `Season` / `Episode`: inspects only the filename stem so a parent Series
///   folder's `[tmdbid-1396]` is never mistaken for an episode's own TMDB ID.
pub fn extract_provider_ids_from_path(
    media_path: &Path,
    item_type: &str,
) -> HashMap<String, String> {
    let mut ids = HashMap::new();
    if item_type.eq_ignore_ascii_case("Series") {
        if let Some(name) = media_path.file_name().and_then(|s| s.to_str()) {
            ids.extend(extract_provider_ids_from_text(name));
        }
        return ids;
    }

    let file_stem = media_path.file_stem().and_then(|s| s.to_str());
    if let Some(stem) = file_stem {
        ids.extend(extract_provider_ids_from_text(stem));
    }

    if matches!(item_type, "Movie" | "Video")
        && let Some(direct_parent) = media_path.parent()
    {
        let bdmv_package = crate::scanner::is_bdmv_stream_directory(direct_parent);
        let folder = if bdmv_package {
            direct_parent.parent().and_then(Path::parent)
        } else {
            Some(direct_parent)
        };
        if let Some(folder_name) = folder.and_then(Path::file_name).and_then(|s| s.to_str()) {
            let folder_owns_file = if bdmv_package {
                true
            } else if let Some(stem) = file_stem {
                let folder_sig = movie_release_signature(folder_name);
                let file_sig = movie_release_signature(stem);
                !folder_sig.0.is_empty()
                    && folder_sig.0 == file_sig.0
                    && match (folder_sig.1, file_sig.1) {
                        (Some(fy), Some(my)) => fy == my,
                        _ => true,
                    }
            } else {
                false
            };
            if folder_owns_file {
                for (provider, value) in extract_provider_ids_from_text(folder_name) {
                    ids.entry(provider).or_insert(value);
                }
            }
        }
    }

    ids
}

/// Strip recognized provider ID bracket/brace tags from a title or filename
/// stem so title search queries are not polluted by `[tmdbid-...]`.
pub fn strip_provider_id_tags(text: &str) -> String {
    let tags = find_bracketed_tags(text);
    if tags.is_empty() {
        return text.to_string();
    }
    let mut stripped = String::with_capacity(text.len());
    let mut cursor = 0;
    for (start, end, _, _) in tags {
        if start > cursor {
            stripped.push_str(&text[cursor..start]);
        }
        cursor = end;
    }
    if cursor < text.len() {
        stripped.push_str(&text[cursor..]);
    }
    stripped.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_signatures_keep_numeric_titles_and_ignore_multipart_markers() {
        for (raw, title) in [
            ("2001.A.Space.Odyssey", "2001 a space odyssey"),
            ("Blade.Runner.2049.1080p.x265-GROUP", "blade runner 2049"),
            ("99.9.WEB-DL.Disc2", "99.9"),
            ("0.5的男人 [双语] CD1", "0.5的男人"),
        ] {
            assert_eq!(movie_release_signature(raw), (title.to_owned(), None));
        }
        assert_eq!(
            movie_release_signature("1917.2019.1080p"),
            ("1917".into(), Some(2019))
        );
    }

    #[test]
    fn clean_release_title_preserves_uppercase_hyphenated_titles_without_tech_markers() {
        for raw in ["X-MEN", "THE A-TEAM", "G-FORCE", "SPIDER-MAN"] {
            assert_eq!(clean_release_title(raw), raw);
        }
        assert_eq!(
            clean_release_title("Inception.1080p.x265-SPARKS"),
            "Inception"
        );
        assert_eq!(
            clean_release_title("Inception.WEB-DL.H.264-NTb"),
            "Inception"
        );
    }

    #[test]
    fn extracts_standard_bracket_and_brace_provider_tags() {
        let ids = extract_provider_ids_from_text(
            "Inception (2010) [tmdbid-27205] {imdb-tt1375666} [tvdbid=81189]",
        );
        assert_eq!(ids.get("Tmdb").map(String::as_str), Some("27205"));
        assert_eq!(ids.get("Imdb").map(String::as_str), Some("tt1375666"));
        assert_eq!(ids.get("Tvdb").map(String::as_str), Some("81189"));
    }

    #[test]
    fn normalizes_case_and_rejects_malformed_ids() {
        let ids = extract_provider_ids_from_text(
            "Title [TMDB=12345] {ImdbId-TT0133093} [tmdbid-abc] [imdbid-12345]",
        );
        assert_eq!(ids.get("Tmdb").map(String::as_str), Some("12345"));
        assert_eq!(ids.get("Imdb").map(String::as_str), Some("tt0133093"));
        assert!(!ids.contains_key("Tvdb"));
    }

    #[test]
    fn movie_path_reads_file_and_matching_parent_folder_with_file_precedence() {
        let path = Path::new(
            "/movies/Inception (2010) [tmdbid-27205] [imdbid-tt1375666]/Inception.2160p [tmdbid-99999].mkv",
        );
        let ids = extract_provider_ids_from_path(path, "Movie");
        assert_eq!(ids.get("Tmdb").map(String::as_str), Some("99999"));
        assert_eq!(ids.get("Imdb").map(String::as_str), Some("tt1375666"));
    }

    #[test]
    fn misplaced_movie_in_folder_does_not_inherit_parent_folder_provider_tag() {
        let misplaced =
            Path::new("/movies/Evan Almighty (2007) [tmdbid-2698]/Bruce.Almighty.2003.1080p.mkv");
        assert!(
            extract_provider_ids_from_path(misplaced, "Movie").is_empty(),
            "Misplaced film must NOT inherit unrelated movie folder [tmdbid-...]"
        );

        let bdmv = Path::new("/movies/Evan Almighty (2007) [tmdbid-2698]/BDMV/STREAM/00001.m2ts");
        assert_eq!(
            extract_provider_ids_from_path(bdmv, "Movie")
                .get("Tmdb")
                .map(String::as_str),
            Some("2698"),
            "Confirmed BDMV package must inherit movie folder [tmdbid-...]"
        );
    }

    #[test]
    fn episode_path_does_not_inherit_series_folder_tmdb_tag() {
        let path = Path::new("/tv/Breaking Bad (2008) [tmdbid-1396]/Season 1/S01E01.mkv");
        let ep_ids = extract_provider_ids_from_path(path, "Episode");
        assert!(ep_ids.is_empty());

        let series_ids = extract_provider_ids_from_path(
            Path::new("/tv/Breaking Bad (2008) [tmdbid-1396]"),
            "Series",
        );
        assert_eq!(series_ids.get("Tmdb").map(String::as_str), Some("1396"));
    }

    #[test]
    fn strips_provider_tags_while_preserving_other_brackets() {
        assert_eq!(
            strip_provider_id_tags("Inception (2010) [tmdbid-27205] [HDR10] {imdb=tt1375666}"),
            "Inception (2010) [HDR10]"
        );
    }

    #[test]
    fn extracts_and_strips_bangumi_provider_tags() {
        for raw in [
            "葬送的芙莉莲 (2023) [bangumiid=400602]",
            "葬送的芙莉莲 (2023) {bgm-400602}",
            "葬送的芙莉莲 (2023) [bangumi:400602]",
            "葬送的芙莉莲 (2023) {BGMID=400602}",
        ] {
            let ids = extract_provider_ids_from_text(raw);
            assert_eq!(
                ids.get("Bangumi").map(String::as_str),
                Some("400602"),
                "failed for {raw}"
            );
            assert_eq!(strip_provider_id_tags(raw), "葬送的芙莉莲 (2023)");
        }

        let malformed = extract_provider_ids_from_text("Title [bangumiid=abc] {bgm-12a}");
        assert!(!malformed.contains_key("Bangumi"));
    }
}
