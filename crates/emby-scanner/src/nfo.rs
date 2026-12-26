//! NFO file parser for local XML metadata.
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
    pub lock_data: bool,
    pub locked_fields: Vec<String>,
    pub collection_name: Option<String>,
    pub collection_tmdb_id: Option<String>,
    pub countries: Vec<String>,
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

/// Compare XML tag names and the equivalent API lock names.
pub fn field_locked(fields: &[String], field: &str) -> bool {
    fn key(name: &str) -> &str {
        match name {
            "title" => "name",
            "sorttitle" => "sortname",
            "plot" => "overview",
            "year" => "productionyear",
            "premiered" | "aired" => "premieredate",
            "rating" => "communityrating",
            "mpaa" => "officialrating",
            "genre" => "genres",
            "studio" => "studios",
            "tag" => "tags",
            "country" => "productionlocations",
            "actor" | "director" | "credits" | "people" | "actors" => "cast",
            "uniqueid" => "providerids",
            tag if managed_tags().any(|provider| provider == tag) => "providerids",
            "set" => "collection",
            "episode" => "indexnumber",
            _ => name,
        }
    }
    if fields.is_empty() {
        return false;
    }
    let lower = field.to_ascii_lowercase();
    fields
        .iter()
        .any(|f| key(&f.trim().to_ascii_lowercase()) == key(&lower))
}

/// An actor entry in an NFO file.
#[derive(Debug, Clone, Default)]
pub struct NfoActor {
    pub name: String,
    pub role: Option<String>,
    pub order: Option<i32>,
    pub thumb: Option<String>,
    pub provider_ids: HashMap<String, String>,
}

#[derive(Default)]
struct NfoParseState {
    current_tag: String,
    current_text: String,
    current_actor: NfoActor,
    depth: usize,
    section: String,
    unique_id_type: Option<String>,
    rating_value: Option<f32>,
    rating_votes: Option<i32>,
    rating_is_default: bool,
    selected_rating_is_default: bool,
}

/// Parse an NFO file from disk.
pub async fn parse_file(path: &Path) -> AppResult<NfoMetadata> {
    parse_str(&read_xml(path).await?)
}

pub(crate) async fn read_xml(path: &Path) -> AppResult<String> {
    let mut content = Vec::new();
    crate::scanner::traversal_io(std::time::Duration::from_secs(15), async {
        let file = tokio::fs::File::open(path).await?;
        file.take(MAX_NFO_BYTES + 1).read_to_end(&mut content).await
    })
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
    String::from_utf8(content).map_err(|error| {
        AppError::ValidationError(format!(
            "NFO {} is not valid UTF-8: {error}",
            path.display()
        ))
    })
}

/// Parse NFO XML content from a string.
pub fn parse_str(content: &str) -> AppResult<NfoMetadata> {
    let content = content.strip_prefix('\u{FEFF}').unwrap_or(content);
    let mut meta = NfoMetadata::default();
    let mut reader = Reader::from_str(content);

    let mut buf = Vec::new();
    let mut state = NfoParseState::default();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => state.start(&e),
            Ok(Event::End(_)) => state.end(&mut meta),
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

impl NfoParseState {
    fn start(&mut self, tag: &quick_xml::events::BytesStart<'_>) {
        self.depth += 1;
        self.current_tag = String::from_utf8_lossy(tag.name().as_ref()).to_ascii_lowercase();
        self.current_text.clear();
        if self.depth == 2 {
            self.section.clone_from(&self.current_tag);
            self.unique_id_type = xml_attribute(tag, b"type");
            if self.section == "actor" {
                self.current_actor = NfoActor::default();
            }
        }
        if self.depth == 3 && self.section == "ratings" && self.current_tag == "rating" {
            self.rating_value = None;
            self.rating_votes = None;
            self.rating_is_default = xml_attribute(tag, b"default")
                .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
        }
    }

    fn end(&mut self, meta: &mut NfoMetadata) {
        let text = self.current_text.trim().to_owned();
        if !text.is_empty() {
            self.apply_text(meta, text);
        }
        if self.depth == 2 && self.section == "actor" && !self.current_actor.name.is_empty() {
            meta.actors.push(std::mem::take(&mut self.current_actor));
        }
        if self.depth == 3
            && self.section == "ratings"
            && self.rating_value.is_some()
            && (meta.rating.is_none()
                || (self.rating_is_default && !self.selected_rating_is_default))
        {
            meta.rating = self.rating_value.take();
            meta.votes = self.rating_votes;
            self.selected_rating_is_default = self.rating_is_default;
        }
        self.current_tag.clear();
        self.current_text.clear();
        self.depth = self.depth.saturating_sub(1);
    }

    fn apply_text(&mut self, meta: &mut NfoMetadata, text: String) {
        match (self.depth, self.section.as_str(), self.current_tag.as_str()) {
            (2, _, _) => apply_nfo_text(meta, self, text),
            (3, "actor", tag) => self.current_actor.apply_text(tag, text),
            (3, "set", "name") => meta.collection_name = Some(text),
            (3, "set", "tmdbid") => meta.collection_tmdb_id = Some(text),
            (4, "ratings", "value") => self.rating_value = text.parse().ok(),
            (4, "ratings", "votes") => self.rating_votes = parse_integer(&text),
            _ => {}
        }
    }
}

pub(crate) struct ProviderTag {
    pub key: &'static str,
    pub tag: &'static str,
    aliases: &'static [&'static str],
    unique_ids: &'static [&'static str],
}

pub(crate) const PROVIDERS: &[ProviderTag] = &[
    ProviderTag {
        key: "Tmdb",
        tag: "tmdbid",
        aliases: &["tmdb"],
        unique_ids: &["tmdb", "themoviedb"],
    },
    ProviderTag {
        key: "Imdb",
        tag: "imdbid",
        aliases: &["imdb"],
        unique_ids: &["imdb"],
    },
    ProviderTag {
        key: "Tvdb",
        tag: "tvdbid",
        aliases: &["tvdb"],
        unique_ids: &["tvdb", "thetvdb"],
    },
    ProviderTag {
        key: "Bangumi",
        tag: "bangumiid",
        aliases: &["bangumi", "bgmid", "bgm"],
        unique_ids: &["bangumi", "bgm", "bgm.tv"],
    },
];

pub(crate) fn managed_tags() -> impl Iterator<Item = &'static str> {
    PROVIDERS
        .iter()
        .flat_map(|p| std::iter::once(p.tag).chain(p.aliases.iter().copied()))
}

pub(crate) fn managed_provider(id: &str) -> Option<&'static ProviderTag> {
    PROVIDERS.iter().find(|p| {
        p.unique_ids
            .iter()
            .any(|name| id.eq_ignore_ascii_case(name))
    })
}

impl NfoActor {
    fn apply_text(&mut self, tag: &str, text: String) {
        match tag {
            "name" => self.name = text,
            "role" => self.role = Some(text),
            "order" => self.order = text.parse().ok(),
            "thumb" => self.thumb = Some(text),
            _ => {
                if let Some(p) = PROVIDERS.iter().find(|p| p.tag == tag) {
                    self.provider_ids.insert(p.key.into(), text);
                }
            }
        }
    }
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

fn apply_nfo_text(meta: &mut NfoMetadata, state: &NfoParseState, text: String) {
    let tag = state.current_tag.as_str();
    match tag {
        "lockdata" => meta.lock_data = text == "1" || text.eq_ignore_ascii_case("true"),
        "lockedfields" => {
            for field in text
                .split(['|', ','])
                .map(str::trim)
                .filter(|v| !v.is_empty())
            {
                if !meta
                    .locked_fields
                    .iter()
                    .any(|f| f.eq_ignore_ascii_case(field))
                {
                    meta.locked_fields.push(field.to_owned());
                }
            }
        }
        "set" => meta.collection_name = Some(text),
        "country" => meta.countries.push(text),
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
        "doubanid" | "douban" => {
            meta.provider_ids.insert("Douban".into(), text);
        }
        "id" if meta.provider_ids.is_empty() => {
            meta.provider_ids.insert("Unknown".into(), text);
        }
        _ => {
            if let Some(p) = PROVIDERS
                .iter()
                .find(|p| p.tag == tag || p.aliases.contains(&tag))
            {
                meta.provider_ids.insert(p.key.into(), text);
            }
        }
    }
}

fn provider_id_key(provider: &str) -> String {
    if provider.eq_ignore_ascii_case("douban") {
        return "Douban".into();
    }
    managed_provider(provider)
        .map_or(provider, |p| p.key)
        .to_owned()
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
    fn locks_collection_countries_and_actor_ids_are_scoped() -> AppResult<()> {
        let meta = parse_str(
            r#"<movie>
            <tmdbid>42</tmdbid><lockdata>TRUE</lockdata>
            <lockedfields>Name | Overview,Cast,, name</lockedfields>
            <set><name>One &amp; Two</name><tmdbid>123</tmdbid></set>
            <country>CN</country><country>JP</country>
            <actor><name>A</name><tmdbid>7</tmdbid><imdbid>nm8</imdbid><thumb>url</thumb></actor>
            <actor><name>B</name></actor>
            <fileinfo><title>Other</title><tmdbid>666</tmdbid></fileinfo>
        </movie>"#,
        )?;
        assert!(meta.lock_data);
        assert_eq!(meta.locked_fields, ["Name", "Overview", "Cast"]);
        assert_eq!(meta.collection_name.as_deref(), Some("One & Two"));
        assert_eq!(meta.collection_tmdb_id.as_deref(), Some("123"));
        assert_eq!(meta.countries, ["CN", "JP"]);
        assert_eq!(meta.actors[0].provider_ids["Tmdb"], "7");
        assert_eq!(meta.actors[0].provider_ids["Imdb"], "nm8");
        assert_eq!(meta.actors[0].thumb.as_deref(), Some("url"));
        assert!(meta.actors[1].provider_ids.is_empty());
        assert_eq!(meta.provider_ids.len(), 1);
        assert_eq!(meta.provider_ids["Tmdb"], "42");
        assert!(meta.title.is_none());
        Ok(())
    }

    #[test]
    fn plain_collection_and_false_lock() -> AppResult<()> {
        let meta = parse_str("<movie><set>Group</set><lockdata>false</lockdata></movie>")?;
        assert!(!meta.lock_data);
        assert_eq!(meta.collection_name.as_deref(), Some("Group"));
        assert_eq!(meta.collection_tmdb_id, None);
        Ok(())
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

    #[test]
    fn parses_bangumi_tags_unique_ids_actor_ids_and_lock_mapping() -> AppResult<()> {
        let direct = parse_str(
            r#"<tvshow>
                <title>葬送的芙莉莲</title>
                <bangumiid>400602</bangumiid>
                <actor><name>種﨑敦美</name><role>フリーレン</role><bangumiid>7575</bangumiid></actor>
            </tvshow>"#,
        )?;
        assert_eq!(
            direct.provider_ids.get("Bangumi").map(String::as_str),
            Some("400602")
        );
        assert_eq!(
            direct.actors[0]
                .provider_ids
                .get("Bangumi")
                .map(String::as_str),
            Some("7575")
        );

        let via_unique_bangumi =
            parse_str(r#"<tvshow><uniqueid type="bangumi">400602</uniqueid></tvshow>"#)?;
        assert_eq!(
            via_unique_bangumi
                .provider_ids
                .get("Bangumi")
                .map(String::as_str),
            Some("400602")
        );

        let via_unique_bgm =
            parse_str(r#"<tvshow><uniqueid type="bgm">400602</uniqueid></tvshow>"#)?;
        assert_eq!(
            via_unique_bgm
                .provider_ids
                .get("Bangumi")
                .map(String::as_str),
            Some("400602")
        );

        assert!(field_locked(&["ProviderIds".into()], "bangumiid"));
        for alias in [
            "tmdb", "imdb", "tvdb", "bangumi", "bgmid", "bgm", "uniqueid",
        ] {
            assert!(
                field_locked(&["ProviderIds".into()], alias),
                "expected ProviderIds to lock {alias}"
            );
        }
        Ok(())
    }

    #[test]
    fn parses_utf8_bom_prefixed_nfo() -> AppResult<()> {
        let with_bom = format!("\u{FEFF}{MOVIE_NFO}");
        let meta = parse_str(&with_bom)?;
        assert_eq!(meta.title.as_deref(), Some("The Dark Knight"));
        assert_eq!(
            meta.provider_ids.get("Tmdb").map(String::as_str),
            Some("155")
        );
        Ok(())
    }
}
