//! NFO file parser — reads Emby/Kodi XML metadata files.
//!
//! NFO files are XML documents placed alongside media files.
//! They take priority over remote metadata sources.

use std::collections::HashMap;
use std::path::Path;

use emby_core::error::{AppError, AppResult};
use quick_xml::Reader;
use quick_xml::events::Event;
use tokio::io::AsyncReadExt;

const MAX_NFO_BYTES: u64 = 8 * 1024 * 1024;

/// Parsed NFO metadata.
#[derive(Debug, Clone, Default)]
pub struct NfoMetadata {
    pub title: Option<String>,
    pub original_title: Option<String>,
    pub sort_title: Option<String>,
    pub year: Option<i32>,
    pub plot: Option<String>,
    pub tagline: Option<String>,
    pub rating: Option<f32>,
    pub votes: Option<i32>,
    pub mpaa: Option<String>,
    pub runtime: Option<i32>,
    pub genres: Vec<String>,
    pub tags: Vec<String>,
    pub studios: Vec<String>,
    pub directors: Vec<String>,
    pub writers: Vec<String>,
    pub actors: Vec<NfoActor>,
    pub premiered: Option<String>,
    pub aired: Option<String>,
    pub status: Option<String>,
    pub provider_ids: HashMap<String, String>,
    /// Season number (for episode NFOs)
    pub season: Option<i32>,
    /// Episode number
    pub episode: Option<i32>,
    /// Episode title
    pub episode_title: Option<String>,
}

/// An actor entry in an NFO file.
#[derive(Debug, Clone, Default)]
pub struct NfoActor {
    pub name: String,
    pub role: Option<String>,
    pub order: Option<i32>,
    pub thumb: Option<String>,
}

#[derive(Default)]
struct NfoParseState {
    current_tag: String,
    current_text: String,
    current_actor: NfoActor,
    in_actor: bool,
    in_ratings: bool,
    unique_id_type: Option<String>,
    rating_value: Option<f32>,
    rating_votes: Option<i32>,
    rating_is_default: bool,
    selected_rating_is_default: bool,
}

/// Parse an NFO file from disk.
pub async fn parse_file(path: &Path) -> AppResult<NfoMetadata> {
    let file = tokio::fs::File::open(path).await.map_err(|e| {
        AppError::IoError(std::io::Error::new(
            e.kind(),
            format!("Cannot read NFO {}: {e}", path.display()),
        ))
    })?;
    let mut content = Vec::new();
    file.take(MAX_NFO_BYTES + 1)
        .read_to_end(&mut content)
        .await
        .map_err(|e| {
            AppError::IoError(std::io::Error::new(
                e.kind(),
                format!("Cannot read NFO {}: {e}", path.display()),
            ))
        })?;
    if content.len() as u64 > MAX_NFO_BYTES {
        return Err(AppError::ValidationError(format!(
            "NFO {} exceeds the {} MiB size limit",
            path.display(),
            MAX_NFO_BYTES / 1024 / 1024
        )));
    }
    let content = String::from_utf8(content).map_err(|error| {
        AppError::ValidationError(format!(
            "NFO {} is not valid UTF-8: {error}",
            path.display()
        ))
    })?;
    parse_str(&content)
}

/// Parse NFO XML content from a string.
pub fn parse_str(content: &str) -> AppResult<NfoMetadata> {
    let mut meta = NfoMetadata::default();
    let mut reader = Reader::from_str(content);

    let mut buf = Vec::new();
    let mut state = NfoParseState::default();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                state.current_tag = String::from_utf8_lossy(e.name().as_ref()).to_lowercase();
                state.current_text.clear();
                match state.current_tag.as_str() {
                    "actor" => {
                        state.in_actor = true;
                        state.current_actor = NfoActor::default();
                    }
                    "ratings" => state.in_ratings = true,
                    "rating" if state.in_ratings => {
                        state.rating_value = None;
                        state.rating_votes = None;
                        state.rating_is_default =
                            xml_attribute(&e, b"default").is_some_and(|value| {
                                value == "1" || value.eq_ignore_ascii_case("true")
                            });
                    }
                    "uniqueid" => {
                        state.unique_id_type = xml_attribute(&e, b"type");
                    }
                    _ => {}
                }
            }
            Ok(Event::End(e)) => {
                let tag = String::from_utf8_lossy(e.name().as_ref()).to_lowercase();
                if state.current_tag == tag {
                    let text = state.current_text.trim().to_string();
                    if !text.is_empty() {
                        apply_nfo_text(&mut meta, &mut state, text);
                    }
                }
                state.current_text.clear();
                match tag.as_str() {
                    "actor" => {
                        if state.in_actor && !state.current_actor.name.is_empty() {
                            meta.actors.push(state.current_actor.clone());
                        }
                        state.in_actor = false;
                    }
                    "rating" if state.in_ratings => {
                        if state.rating_value.is_some()
                            && (meta.rating.is_none()
                                || (state.rating_is_default && !state.selected_rating_is_default))
                        {
                            meta.rating = state.rating_value;
                            meta.votes = state.rating_votes;
                            state.selected_rating_is_default = state.rating_is_default;
                        }
                        state.rating_value = None;
                        state.rating_votes = None;
                        state.rating_is_default = false;
                    }
                    "ratings" => state.in_ratings = false,
                    "uniqueid" => state.unique_id_type = None,
                    _ => {}
                }
                state.current_tag.clear();
            }
            Ok(Event::Text(e)) => {
                if !state.current_tag.is_empty()
                    && let Ok(text) = e.xml10_content()
                {
                    state.current_text.push_str(&text);
                }
            }
            Ok(Event::CData(e)) => {
                if !state.current_tag.is_empty() {
                    state
                        .current_text
                        .push_str(&String::from_utf8_lossy(e.as_ref()));
                }
            }
            Ok(Event::GeneralRef(e)) => {
                if !state.current_tag.is_empty() {
                    append_xml_general_ref(&mut state.current_text, &e);
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => {
                return Err(AppError::ValidationError(format!(
                    "NFO XML parse error: {e}"
                )));
            }
            _ => {}
        }
        buf.clear();
    }

    Ok(meta)
}

fn append_xml_general_ref(target: &mut String, reference: &quick_xml::events::BytesRef<'_>) {
    if let Ok(Some(ch)) = reference.resolve_char_ref() {
        target.push(ch);
        return;
    }
    if let Ok(name) = reference.decode() {
        if let Some(resolved) = quick_xml::escape::resolve_xml_entity(name.as_ref()) {
            target.push_str(resolved);
        } else {
            target.push('&');
            target.push_str(name.as_ref());
            target.push(';');
        }
    }
}

fn xml_attribute(event: &quick_xml::events::BytesStart<'_>, name: &[u8]) -> Option<String> {
    event
        .attributes()
        .flatten()
        .find(|attribute| attribute.key.as_ref().eq_ignore_ascii_case(name))
        .map(|attribute| String::from_utf8_lossy(attribute.value.as_ref()).into_owned())
}

fn apply_nfo_text(meta: &mut NfoMetadata, state: &mut NfoParseState, text: String) {
    if state.in_actor {
        match state.current_tag.as_str() {
            "name" => state.current_actor.name = text,
            "role" => state.current_actor.role = Some(text),
            "order" => state.current_actor.order = text.parse().ok(),
            "thumb" => state.current_actor.thumb = Some(text),
            _ => {}
        }
        return;
    }

    if state.in_ratings {
        match state.current_tag.as_str() {
            "value" => state.rating_value = text.parse().ok(),
            "votes" => state.rating_votes = parse_integer(&text),
            _ => {}
        }
        return;
    }

    match state.current_tag.as_str() {
        "title" => meta.title = Some(text),
        "originaltitle" | "original_title" => meta.original_title = Some(text),
        "sorttitle" | "sort_title" => meta.sort_title = Some(text),
        "year" => meta.year = text.parse().ok(),
        "plot" | "description" | "outline" => {
            if meta.plot.is_none() {
                meta.plot = Some(text);
            }
        }
        "tagline" => meta.tagline = Some(text),
        "rating" => meta.rating = text.parse().ok(),
        "votes" => meta.votes = parse_integer(&text),
        "mpaa" | "contentrating" => meta.mpaa = Some(text),
        "runtime" => meta.runtime = text.parse().ok(),
        "genre" => meta.genres.push(text),
        "tag" => meta.tags.push(text),
        "studio" => meta.studios.push(text),
        "director" => meta.directors.push(text),
        "credits" | "writer" => meta.writers.push(text),
        "premiered" | "releasedate" => meta.premiered = Some(text),
        "aired" => meta.aired = Some(text),
        "status" => meta.status = Some(text),
        "season" => meta.season = text.parse().ok(),
        "episode" => meta.episode = text.parse().ok(),
        "episodetitle" | "ep_name" => meta.episode_title = Some(text),
        "uniqueid" => {
            let provider = provider_id_key(state.unique_id_type.as_deref().unwrap_or("Unknown"));
            meta.provider_ids.insert(provider, text);
        }
        "tmdbid" | "tmdb" => {
            meta.provider_ids.insert("Tmdb".into(), text);
        }
        "imdbid" | "imdb" => {
            meta.provider_ids.insert("Imdb".into(), text);
        }
        "tvdbid" | "tvdb" => {
            meta.provider_ids.insert("Tvdb".into(), text);
        }
        "doubanid" | "douban" => {
            meta.provider_ids.insert("Douban".into(), text);
        }
        "id" if meta.provider_ids.is_empty() => {
            meta.provider_ids.insert("Unknown".into(), text);
        }
        _ => {}
    }
}

fn provider_id_key(provider: &str) -> String {
    match provider.to_ascii_lowercase().as_str() {
        "tmdb" | "themoviedb" => "Tmdb".into(),
        "imdb" => "Imdb".into(),
        "tvdb" | "thetvdb" => "Tvdb".into(),
        "douban" => "Douban".into(),
        _ => provider.to_string(),
    }
}

fn parse_integer(value: &str) -> Option<i32> {
    value.replace([',', ' '], "").parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const MOVIE_NFO: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<movie>
  <title>The Dark Knight</title>
  <originaltitle>The Dark Knight</originaltitle>
  <year>2008</year>
  <plot>Batman raises the stakes in his war on crime.</plot>
  <tagline>Why so serious?</tagline>
  <rating>9.0</rating>
  <mpaa>PG-13</mpaa>
  <runtime>152</runtime>
  <genre>Action</genre>
  <genre>Crime</genre>
  <director>Christopher Nolan</director>
  <credits>Jonathan Nolan</credits>
  <actor>
    <name>Christian Bale</name>
    <role>Bruce Wayne / Batman</role>
    <order>1</order>
  </actor>
  <actor>
    <name>Heath Ledger</name>
    <role>The Joker</role>
    <order>2</order>
  </actor>
  <tmdbid>155</tmdbid>
  <imdbid>tt0468569</imdbid>
</movie>"#;

    #[test]
    fn parse_movie_nfo() {
        let meta = parse_str(MOVIE_NFO).unwrap();
        assert_eq!(meta.title.as_deref(), Some("The Dark Knight"));
        assert_eq!(meta.year, Some(2008));
        assert_eq!(meta.rating, Some(9.0));
        assert_eq!(meta.runtime, Some(152));
        assert_eq!(meta.genres, vec!["Action", "Crime"]);
        assert_eq!(meta.directors, vec!["Christopher Nolan"]);
        assert_eq!(meta.actors.len(), 2);
        assert_eq!(meta.actors[0].name, "Christian Bale");
        assert_eq!(meta.actors[0].role.as_deref(), Some("Bruce Wayne / Batman"));
        assert_eq!(meta.actors[1].name, "Heath Ledger");
        assert_eq!(
            meta.provider_ids.get("Tmdb").map(String::as_str),
            Some("155")
        );
        assert_eq!(
            meta.provider_ids.get("Imdb").map(String::as_str),
            Some("tt0468569")
        );
    }

    #[test]
    fn parse_empty_nfo() {
        let meta = parse_str("<movie></movie>").unwrap();
        assert!(meta.title.is_none());
        assert!(meta.genres.is_empty());
        assert!(meta.actors.is_empty());
    }

    #[test]
    fn parse_episode_nfo() {
        let nfo = r#"<episodedetails>
            <title>Pilot</title>
            <season>1</season>
            <episode>1</episode>
            <plot>The beginning.</plot>
        </episodedetails>"#;
        let meta = parse_str(nfo).unwrap();
        assert_eq!(meta.title.as_deref(), Some("Pilot"));
        assert_eq!(meta.season, Some(1));
        assert_eq!(meta.episode, Some(1));
    }

    #[test]
    fn all_fields_preserved() {
        let meta = parse_str(MOVIE_NFO).unwrap();
        assert_eq!(meta.tagline.as_deref(), Some("Why so serious?"));
        assert_eq!(meta.mpaa.as_deref(), Some("PG-13"));
        assert_eq!(meta.writers, vec!["Jonathan Nolan"]);
    }

    #[test]
    fn parses_modern_unique_ids_and_default_nested_rating() {
        let nfo = r#"<movie>
            <uniqueid type="imdb">tt1234567</uniqueid>
            <uniqueid type="tmdb" default="true">98765</uniqueid>
            <ratings>
                <rating name="imdb" max="10"><value>6.2</value><votes>1,234</votes></rating>
                <rating name="tmdb" max="10" default="true"><value>8.4</value><votes>9,876</votes></rating>
            </ratings>
        </movie>"#;
        let meta = parse_str(nfo).unwrap();
        assert_eq!(
            meta.provider_ids.get("Imdb").map(String::as_str),
            Some("tt1234567")
        );
        assert_eq!(
            meta.provider_ids.get("Tmdb").map(String::as_str),
            Some("98765")
        );
        assert_eq!(meta.rating, Some(8.4));
        assert_eq!(meta.votes, Some(9_876));
    }

    #[test]
    fn parses_cdata_text_without_losing_markup_characters() {
        let nfo = r#"<movie><title><![CDATA[Tom & Jerry]]></title><plot><![CDATA[A < B & C > D]]></plot></movie>"#;
        let meta = parse_str(nfo).unwrap();
        assert_eq!(meta.title.as_deref(), Some("Tom & Jerry"));
        assert_eq!(meta.plot.as_deref(), Some("A < B & C > D"));
    }

    #[test]
    fn decodes_xml_entities_without_splitting_or_truncating_text() {
        let nfo = r#"<?xml version="1.0" encoding="UTF-8"?>
<movie>
  <title>Tom &amp; Jerry &lt;Classic&gt;</title>
  <plot>Batman &amp; Robin&#39;s &quot;Final&quot; Night &#x26; Dawn</plot>
  <genre>Sci-Fi &amp; Fantasy</genre>
  <actor>
    <name>Conan O&apos;Brien</name>
    <role>Host &amp; Narrator</role>
  </actor>
</movie>"#;
        let meta = parse_str(nfo).unwrap();
        assert_eq!(meta.title.as_deref(), Some("Tom & Jerry <Classic>"));
        assert_eq!(
            meta.plot.as_deref(),
            Some("Batman & Robin's \"Final\" Night & Dawn")
        );
        assert_eq!(meta.genres, vec!["Sci-Fi & Fantasy"]);
        assert_eq!(meta.actors.len(), 1);
        assert_eq!(meta.actors[0].name, "Conan O'Brien");
        assert_eq!(meta.actors[0].role.as_deref(), Some("Host & Narrator"));
    }
}
