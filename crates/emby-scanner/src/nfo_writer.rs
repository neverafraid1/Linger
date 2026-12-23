//! NFO file writer — generates Emby/Kodi-compatible XML metadata files.
//!
//! Writes alongside media files when SaveLocalMetadata is enabled.
//! Format is compatible with Emby, Jellyfin, and Kodi.

use std::fmt::Write as FmtWrite;
use std::path::Path;

use emby_core::error::AppResult;
use tokio::io::AsyncWriteExt;

/// Metadata to write into an NFO file.
#[derive(Debug, Clone, Default)]
pub struct NfoWriteData {
    pub item_type: String, // "movie" | "tvshow" | "episodedetails"
    pub title: Option<String>,
    pub original_title: Option<String>,
    pub sort_title: Option<String>,
    pub year: Option<i32>,
    pub plot: Option<String>,
    pub tagline: Option<String>,
    pub rating: Option<f32>,
    pub mpaa: Option<String>,
    pub runtime: Option<i32>,
    pub genres: Vec<String>,
    pub tags: Vec<String>,
    pub studios: Vec<String>,
    pub directors: Vec<String>,
    pub writers: Vec<String>,
    pub actors: Vec<NfoWriteActor>,
    pub premiered: Option<String>,
    pub status: Option<String>,
    pub tmdb_id: Option<String>,
    pub imdb_id: Option<String>,
    pub tvdb_id: Option<String>,
    pub season: Option<i32>,
    pub episode: Option<i32>,
}

#[derive(Debug, Clone, Default)]
pub struct NfoWriteActor {
    pub name: String,
    pub role: Option<String>,
    pub order: Option<i32>,
}

/// Write NFO data to a file path.
pub async fn write_nfo(path: &Path, data: &NfoWriteData) -> AppResult<()> {
    let xml = build_nfo_xml(data);
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("metadata.nfo");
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
        file.write_all(xml.as_bytes()).await?;
        file.flush().await?;
        drop(file);
        tokio::fs::rename(&temporary_path, path).await
    }
    .await;
    if let Err(error) = result {
        let _ = tokio::fs::remove_file(&temporary_path).await;
        return Err(emby_core::error::AppError::IoError(std::io::Error::new(
            error.kind(),
            format!("Cannot atomically write NFO {}: {error}", path.display()),
        )));
    }
    tracing::debug!("Wrote NFO: {}", path.display());
    Ok(())
}

/// Determine the NFO path for a media file.
/// e.g. /media/Movie (2008).mkv → /media/Movie (2008).nfo
pub fn nfo_path_for_media(media_path: &Path) -> std::path::PathBuf {
    media_path.with_extension("nfo")
}

/// Determine the canonical NFO path for any media item type:
/// - `Series` folder -> `<dir>/tvshow.nfo`
/// - `Season` folder -> `<dir>/season.nfo`
/// - File-backed items (`Movie`, `Episode`, `Video`, ...) -> `<stem>.nfo`
pub fn nfo_path_for_media_item(media_path: &Path, item_type: &str) -> std::path::PathBuf {
    if item_type.eq_ignore_ascii_case("Series") {
        media_path.join("tvshow.nfo")
    } else if item_type.eq_ignore_ascii_case("Season") {
        media_path.join("season.nfo")
    } else {
        nfo_path_for_media(media_path)
    }
}

/// Build the NFO XML string.
fn build_nfo_xml(data: &NfoWriteData) -> String {
    let root = match data.item_type.trim().to_ascii_lowercase().as_str() {
        "tvshow" | "series" => "tvshow",
        "season" => "season",
        "episodedetails" | "episode" => "episodedetails",
        _ => "movie",
    };

    let mut xml = String::new();
    xml.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n");
    let _ = writeln!(xml, "<{root}>");

    write_opt_tag(&mut xml, "title", data.title.as_deref());
    write_opt_tag(&mut xml, "originaltitle", data.original_title.as_deref());
    write_opt_tag(&mut xml, "sorttitle", data.sort_title.as_deref());
    write_opt_tag(
        &mut xml,
        "year",
        data.year.map(|y| y.to_string()).as_deref(),
    );
    write_opt_tag(&mut xml, "plot", data.plot.as_deref());
    write_opt_tag(&mut xml, "tagline", data.tagline.as_deref());
    write_opt_tag(
        &mut xml,
        "rating",
        data.rating.map(|r| format!("{:.1}", r)).as_deref(),
    );
    write_opt_tag(&mut xml, "mpaa", data.mpaa.as_deref());
    write_opt_tag(
        &mut xml,
        "runtime",
        data.runtime.map(|r| r.to_string()).as_deref(),
    );
    write_opt_tag(&mut xml, "premiered", data.premiered.as_deref());
    write_opt_tag(&mut xml, "status", data.status.as_deref());

    // Provider IDs
    write_opt_tag(&mut xml, "tmdbid", data.tmdb_id.as_deref());
    write_opt_tag(&mut xml, "imdbid", data.imdb_id.as_deref());
    write_opt_tag(&mut xml, "tvdbid", data.tvdb_id.as_deref());

    // Episode-specific
    write_opt_tag(
        &mut xml,
        "season",
        data.season.map(|s| s.to_string()).as_deref(),
    );
    write_opt_tag(
        &mut xml,
        "episode",
        data.episode.map(|e| e.to_string()).as_deref(),
    );

    // Arrays
    for genre in &data.genres {
        let _ = writeln!(xml, "  <genre>{}</genre>", escape_xml(genre));
    }
    for tag in &data.tags {
        let _ = writeln!(xml, "  <tag>{}</tag>", escape_xml(tag));
    }
    for studio in &data.studios {
        let _ = writeln!(xml, "  <studio>{}</studio>", escape_xml(studio));
    }
    for director in &data.directors {
        let _ = writeln!(xml, "  <director>{}</director>", escape_xml(director));
    }
    for writer in &data.writers {
        let _ = writeln!(xml, "  <credits>{}</credits>", escape_xml(writer));
    }

    // Actors
    for actor in &data.actors {
        xml.push_str("  <actor>\n");
        let _ = writeln!(xml, "    <name>{}</name>", escape_xml(&actor.name));
        if let Some(ref role) = actor.role {
            let _ = writeln!(xml, "    <role>{}</role>", escape_xml(role));
        }
        if let Some(order) = actor.order {
            let _ = writeln!(xml, "    <order>{order}</order>");
        }
        xml.push_str("  </actor>\n");
    }

    let _ = writeln!(xml, "</{root}>");
    xml
}

fn write_opt_tag(xml: &mut String, tag: &str, value: Option<&str>) {
    if let Some(v) = value {
        if !v.is_empty() {
            let _ = writeln!(xml, "  <{tag}>{}</{tag}>", escape_xml(v));
        }
    }
}

fn escape_xml(s: &str) -> String {
    s.chars()
        .filter(|character| matches!(character, '\t' | '\n' | '\r') || (*character as u32) >= 0x20)
        .collect::<String>()
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_movie_nfo() {
        let data = NfoWriteData {
            item_type: "movie".into(),
            title: Some("Big Buck Bunny".into()),
            year: Some(2008),
            plot: Some("A large, gentle rabbit...".into()),
            genres: vec!["Animation".into(), "Comedy".into()],
            tmdb_id: Some("10378".into()),
            ..Default::default()
        };
        let xml = build_nfo_xml(&data);
        assert!(xml.contains("<movie>"));
        assert!(xml.contains("<title>Big Buck Bunny</title>"));
        assert!(xml.contains("<year>2008</year>"));
        assert!(xml.contains("<genre>Animation</genre>"));
        assert!(xml.contains("<tmdbid>10378</tmdbid>"));
        assert!(xml.contains("</movie>"));
    }

    #[test]
    fn escape_special_chars() {
        let data = NfoWriteData {
            item_type: "movie".into(),
            title: Some("Tom & Jerry <Classic>".into()),
            ..Default::default()
        };
        let xml = build_nfo_xml(&data);
        assert!(xml.contains("Tom &amp; Jerry &lt;Classic&gt;"));
    }

    #[test]
    fn strips_xml_control_characters() {
        let data = NfoWriteData {
            item_type: "movie".into(),
            title: Some("Before\u{0001}After".into()),
            ..Default::default()
        };
        let xml = build_nfo_xml(&data);
        assert!(xml.contains("BeforeAfter"));
        assert!(!xml.contains('\u{0001}'));
    }

    #[test]
    fn tvshow_root_element() {
        let data = NfoWriteData {
            item_type: "tvshow".into(),
            ..Default::default()
        };
        let xml = build_nfo_xml(&data);
        assert!(xml.contains("<tvshow>"));
        assert!(xml.contains("</tvshow>"));
    }

    #[tokio::test]
    async fn writes_nfo_via_an_atomic_same_directory_replace() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("movie.nfo");
        tokio::fs::write(&path, b"old").await.unwrap();

        write_nfo(
            &path,
            &NfoWriteData {
                item_type: "movie".into(),
                title: Some("Replacement".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let content = tokio::fs::read_to_string(&path).await.unwrap();
        assert!(content.contains("<title>Replacement</title>"));
        let entries = std::fs::read_dir(directory.path()).unwrap().count();
        assert_eq!(entries, 1);
    }

    #[test]
    fn season_root_element_uses_season_tag() {
        let data = NfoWriteData {
            item_type: "season".into(),
            title: Some("Season 1".into()),
            ..Default::default()
        };
        let xml = build_nfo_xml(&data);
        assert!(
            xml.contains("<season>"),
            "Expected <season> root, got: {xml}"
        );
        assert!(xml.contains("</season>"));
    }

    #[test]
    fn root_element_matches_emby_item_types_case_insensitively() {
        for (item_type, expected_tag) in [
            ("Series", "tvshow"),
            ("TVShow", "tvshow"),
            ("Season", "season"),
            ("Episode", "episodedetails"),
            ("EpisodeDetails", "episodedetails"),
            ("Movie", "movie"),
        ] {
            let xml = build_nfo_xml(&NfoWriteData {
                item_type: item_type.into(),
                title: Some("Sample".into()),
                ..Default::default()
            });
            assert!(
                xml.contains(&format!("<{expected_tag}>"))
                    && xml.contains(&format!("</{expected_tag}>")),
                "item_type={item_type} should emit <{expected_tag}>, got:\n{xml}"
            );
        }
    }
}
