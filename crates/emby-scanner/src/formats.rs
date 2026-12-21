//! Supported media file format definitions.

use std::collections::HashSet;
use std::path::Path;

/// All supported video file extensions (lowercase, without dot).
pub const VIDEO_EXTENSIONS: &[&str] = &[
    "mp4", "m4v", "mkv", "avi", "wmv", "mov", "flv", "f4v", "ts", "m2ts", "mts", "mpg", "mpeg",
    "m2v", "vob", "divx", "xvid", "rm", "rmvb", "3gp", "3g2", "ogv", "webm", "asf", "iso", "img",
];

/// Subtitle file extensions.
pub const SUBTITLE_EXTENSIONS: &[&str] = &["srt", "ass", "ssa", "vtt", "sub", "idx", "sup", "smi"];

/// STRM file extension.
pub const STRM_EXTENSION: &str = "strm";

/// NFO metadata file extension.
pub const NFO_EXTENSION: &str = "nfo";

/// Image file extensions (for cover art, posters, etc.).
pub const IMAGE_EXTENSIONS: &[&str] = &["jpg", "jpeg", "png", "webp", "gif", "bmp", "tiff"];

/// Returns true if the path is a supported video file.
pub fn is_video_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|extension| {
            VIDEO_EXTENSIONS
                .iter()
                .any(|candidate| extension.eq_ignore_ascii_case(candidate))
        })
}

/// Returns true if the path is a .strm file.
pub fn is_strm_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case(STRM_EXTENSION))
        .unwrap_or(false)
}

/// Returns true if the path is a subtitle file.
pub fn is_subtitle_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|extension| {
            SUBTITLE_EXTENSIONS
                .iter()
                .any(|candidate| extension.eq_ignore_ascii_case(candidate))
        })
}

/// Returns true if the path is an NFO file.
pub fn is_nfo_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case(NFO_EXTENSION))
        .unwrap_or(false)
}

/// Returns true if the path is an image file.
pub fn is_image_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|extension| {
            IMAGE_EXTENSIONS
                .iter()
                .any(|candidate| extension.eq_ignore_ascii_case(candidate))
        })
}

/// Returns true if the path is a media item (video or strm).
pub fn is_media_file(path: &Path) -> bool {
    is_video_file(path) || is_strm_file(path)
}

/// Build a HashSet of video extensions for O(1) lookup.
pub fn video_extension_set() -> HashSet<&'static str> {
    VIDEO_EXTENSIONS.iter().copied().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn recognizes_common_video_formats() {
        for ext in ["mp4", "mkv", "avi", "ts", "m2ts", "wmv", "mov"] {
            let path = PathBuf::from(format!("movie.{ext}"));
            assert!(is_video_file(&path), "Should recognize .{ext}");
        }
    }

    #[test]
    fn recognizes_strm() {
        assert!(is_strm_file(Path::new("movie.strm")));
        assert!(is_strm_file(Path::new("movie.STRM")));
        assert!(!is_strm_file(Path::new("movie.mp4")));
    }

    #[test]
    fn recognizes_subtitles() {
        for ext in ["srt", "ass", "vtt", "sub"] {
            assert!(is_subtitle_file(Path::new(&format!("sub.{ext}"))));
        }
    }

    #[test]
    fn rejects_non_media() {
        assert!(!is_video_file(Path::new("document.pdf")));
        assert!(!is_video_file(Path::new("image.jpg")));
        assert!(!is_video_file(Path::new("noextension")));
    }

    #[test]
    fn is_media_file_covers_both() {
        assert!(is_media_file(Path::new("movie.mkv")));
        assert!(is_media_file(Path::new("movie.strm")));
        assert!(!is_media_file(Path::new("movie.srt")));
    }
}
