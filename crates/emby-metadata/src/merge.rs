//! Metadata merge engine — combines results from multiple providers by priority.
//!
//! Priority chain (lower number = higher priority):
//!   0: Local NFO file
//!   1: User manual edit
//!   2: TMDB
//!   3: TVDB
//!  10: Douban (P2, future)
//!
//! For each field, the value from the highest-priority provider that has
//! a non-empty value is used.

use std::collections::HashMap;

use emby_scanner::nfo::field_locked;

use crate::provider::{MediaType, MetadataResult, PersonInfo, normalized_search_key};

pub(crate) const TRUSTED_PROVIDERS: [&str; 4] = ["Tmdb", "Tvdb", "Imdb", "Bangumi"];

/// Direct TMDB and TVDB identifiers are positive decimal numbers. A series
/// lookup with child coordinates is never a direct identifier.
pub fn is_numeric_provider_id(id: &str) -> bool {
    id.bytes().all(|byte| byte.is_ascii_digit()) && id.parse::<i64>().is_ok_and(|n| n > 0)
}

/// A provider route scoped to a series, distinct from the child's own ID.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HierarchyLookup {
    pub(crate) external_id: String,
    series_id: String,
    season: i32,
    episode: Option<i32>,
}

impl HierarchyLookup {
    pub(crate) fn parse(id: &str, media_type: MediaType) -> Option<Self> {
        fn number(part: &str) -> Option<i32> {
            part.parse()
                .ok()
                .filter(|_| part.bytes().all(|b| b.is_ascii_digit()))
        }

        let mut parts = id.split(':');
        let series = parts.next().filter(|id| is_numeric_provider_id(id))?;
        let season = number(parts.next()?)?;
        let episode = match media_type {
            MediaType::Season => None,
            MediaType::Episode => Some(number(parts.next()?).filter(|n| *n > 0)?),
            _ => return None,
        };
        if parts.next().is_some() {
            return None;
        }
        Some(Self {
            external_id: id.to_owned(),
            series_id: series.to_owned(),
            season,
            episode,
        })
    }

    pub(crate) fn verifies(&self, provider: &str, result: &MetadataResult) -> bool {
        // TVDB resolves the child through the requested series route and
        // returns only the child ID. Check the parent as well when supplied.
        let series_key = format!("{provider}Series");
        if result.season_number != Some(self.season) || result.episode_number != self.episode {
            return false;
        }
        let mut found_child = false;
        for (key, id) in &result.provider_ids {
            let key = canonical_provider_key(key.trim());
            if key.eq_ignore_ascii_case(&series_key) && id.trim() != self.series_id {
                return false;
            }
            // A cross-provider alias also becomes canonical after this merge.
            if matches!(key, "Tmdb" | "Tvdb" | "Bangumi") && !is_numeric_provider_id(id.trim()) {
                return false;
            }
            found_child |= key == provider;
        }
        found_child
    }
}

fn canonical_provider_key(key: &str) -> &str {
    TRUSTED_PROVIDERS
        .into_iter()
        .find(|provider| provider.eq_ignore_ascii_case(key))
        .unwrap_or(key)
}

/// Keep lookup and final merge precedence identical, including for legacy
/// provider keys whose casing differs from the wire format.
pub(crate) fn merge_provider_ids(
    target: &mut HashMap<String, String>,
    incoming: &HashMap<String, String>,
) {
    for (key, value) in incoming {
        insert_provider_id(target, key, value);
    }
}

pub(crate) fn insert_provider_id(target: &mut HashMap<String, String>, key: &str, value: &str) {
    let key = canonical_provider_key(key.trim());
    let value = value.trim();
    if !key.is_empty() && !value.is_empty() {
        target
            .entry(key.to_string())
            .or_insert_with(|| value.to_string());
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum IdentityMatch {
    Conflict,
    Unrelated,
    Corroborated,
}

/// A matching weaker alias cannot cancel a conflict on another trusted ID.
pub(crate) fn compare_identity(
    known: &HashMap<String, String>,
    candidate: &HashMap<String, String>,
) -> IdentityMatch {
    let mut relation = IdentityMatch::Unrelated;
    for (key, id) in candidate {
        let provider = canonical_provider_key(key.trim());
        if !TRUSTED_PROVIDERS.contains(&provider) || id.trim().is_empty() {
            continue;
        }
        let Some(expected) = known.get(provider) else {
            continue;
        };
        if !expected.eq_ignore_ascii_case(id.trim()) {
            return IdentityMatch::Conflict;
        }
        relation = IdentityMatch::Corroborated;
    }
    relation
}

// Match the TMDB cast limit. Longer, explicitly curated lists stay intact.
const PEOPLE_CAP: usize = 20;

fn person_ids(person: &PersonInfo) -> HashMap<String, String> {
    let mut ids = HashMap::new();
    for (provider, id) in &person.provider_ids {
        let key = if provider.eq_ignore_ascii_case("TvdbPerson") {
            "Tvdb"
        } else {
            provider
        };
        insert_provider_id(&mut ids, key, id);
    }
    ids
}

fn person_match(primary: &[PersonInfo], other: &PersonInfo) -> Option<usize> {
    let ids = person_ids(other);
    let name = normalized_search_key(&other.name);
    let mut by_name = None;
    for (index, person) in primary.iter().enumerate() {
        match compare_identity(&person_ids(person), &ids) {
            IdentityMatch::Corroborated => return Some(index),
            IdentityMatch::Conflict => continue,
            IdentityMatch::Unrelated => {}
        }
        if by_name.is_none() && !name.is_empty() && normalized_search_key(&person.name) == name {
            by_name = Some(index);
        }
    }
    by_name
}

fn backfill_text(primary: &mut Option<String>, other: &Option<String>) {
    if primary
        .as_deref()
        .is_none_or(|value| value.trim().is_empty())
        && other
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty())
    {
        primary.clone_from(other);
    }
}

fn merge_people(primary: &mut Vec<PersonInfo>, incoming: &[PersonInfo]) {
    let first_source = primary.is_empty();
    for person in incoming.iter().filter(|p| !p.name.trim().is_empty()) {
        if !first_source && let Some(index) = person_match(primary, person) {
            let target = &mut primary[index];
            target.provider_ids.retain(|_, id| !id.trim().is_empty());
            merge_provider_ids(&mut target.provider_ids, &person.provider_ids);
            backfill_text(&mut target.image_url, &person.image_url);
            backfill_text(&mut target.role, &person.role);
        } else if first_source || primary.len() < PEOPLE_CAP {
            primary.push(person.clone());
        }
    }
}

fn merge_strings(result: &mut MetadataResult, src: &MetadataResult) {
    macro_rules! text {
        ($field:ident, $lock:literal) => {
            if !field_locked(&result.locked_fields, $lock) {
                backfill_text(&mut result.$field, &src.$field);
            }
        };
    }
    text!(title, "Name");
    text!(original_title, "OriginalTitle");
    text!(sort_title, "SortName");
    text!(overview, "Overview");
    text!(tagline, "Tagline");
    text!(premiere_date, "PremiereDate");
    text!(end_date, "EndDate");
    text!(status, "Status");
    text!(official_rating, "OfficialRating");
    text!(primary_image_url, "Images");
    text!(collection_id, "Collection");
    text!(collection_name, "Collection");
}

fn merge_lists(result: &mut MetadataResult, src: &MetadataResult) {
    macro_rules! list {
        ($field:ident, $lock:literal) => {
            if result.$field.is_empty() && !field_locked(&result.locked_fields, $lock) {
                result.$field = src
                    .$field
                    .iter()
                    .filter(|value| !value.trim().is_empty())
                    .cloned()
                    .collect();
            }
        };
    }
    list!(genres, "Genres");
    list!(tags, "Tags");
    list!(studios, "Studios");
    list!(production_locations, "ProductionLocations");
    if !field_locked(&result.locked_fields, "Cast") {
        merge_people(&mut result.directors, &src.directors);
        merge_people(&mut result.writers, &src.writers);
        merge_people(&mut result.actors, &src.actors);
    }
}

/// Merge in priority order. A local lock protects even an intentionally blank
/// value from lower-priority backfill.
pub fn merge(sources: &[(u32, MetadataResult)]) -> MetadataResult {
    let mut sorted: Vec<_> = sources.iter().collect();
    sorted.sort_by_key(|(priority, _)| *priority);
    let mut result = MetadataResult::default();
    for (_, src) in sorted {
        merge_strings(&mut result, src);
        merge_lists(&mut result, src);
        macro_rules! number {
            ($field:ident, $lock:literal) => {
                if result.$field.is_none() && !field_locked(&result.locked_fields, $lock) {
                    result.$field = src.$field;
                }
            };
        }
        number!(year, "ProductionYear");
        number!(runtime_minutes, "Runtime");
        number!(community_rating, "CommunityRating");
        number!(season_number, "ParentIndexNumber");
        number!(episode_number, "IndexNumber");
        if !field_locked(&result.locked_fields, "ProviderIds") {
            merge_provider_ids(&mut result.provider_ids, &src.provider_ids);
        }
        result.locked_fields.extend_from_slice(&src.locked_fields);
        if src.lock_data {
            result.lock_data = true;
            break;
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_result(
        priority: u32,
        title: &str,
        overview: Option<&str>,
        genres: Vec<&str>,
    ) -> (u32, MetadataResult) {
        (
            priority,
            MetadataResult {
                title: Some(title.into()),
                overview: overview.map(String::from),
                genres: genres.into_iter().map(String::from).collect(),
                ..Default::default()
            },
        )
    }

    fn actor(name: &str, provider: &str, id: &str) -> PersonInfo {
        PersonInfo {
            name: name.into(),
            provider_ids: HashMap::from([(provider.into(), id.into())]),
            ..Default::default()
        }
    }

    #[test]
    fn merge_cast_matches_ids_before_names_and_backfills_fields() {
        let local = MetadataResult {
            actors: vec![
                PersonInfo {
                    name: "José".into(),
                    order: Some(1),
                    ..Default::default()
                },
                PersonInfo {
                    role: Some("Lead".into()),
                    ..actor("林", "Tmdb", "17")
                },
            ],
            ..Default::default()
        };
        let remote = MetadataResult {
            actors: vec![
                PersonInfo {
                    image_url: Some("lin.jpg".into()),
                    role: Some("Other".into()),
                    ..actor("Lin", "Tmdb", "17")
                },
                PersonInfo {
                    role: Some("Guest".into()),
                    ..actor("JOSE", "Tmdb", "23")
                },
                actor("Other", "Tmdb", "24"),
            ],
            ..Default::default()
        };
        let third = MetadataResult {
            actors: vec![PersonInfo {
                image_url: Some("j.jpg".into()),
                ..actor("Jose", "TvdbPerson", "2")
            }],
            ..Default::default()
        };
        let merged = merge(&[(1, remote), (0, local), (2, third)]);
        assert_eq!(merged.actors.len(), 3);
        let jose = &merged.actors[0];
        assert_eq!(jose.name, "José");
        assert_eq!(jose.order, Some(1));
        assert_eq!(jose.role.as_deref(), Some("Guest"));
        assert_eq!(jose.image_url.as_deref(), Some("j.jpg"));
        assert_eq!(jose.provider_ids["Tmdb"], "23");
        assert_eq!(jose.provider_ids["TvdbPerson"], "2");
        assert_eq!(merged.actors[1].name, "林");
        assert_eq!(merged.actors[1].role.as_deref(), Some("Lead"));
        assert_eq!(merged.actors[1].image_url.as_deref(), Some("lin.jpg"));
        assert_eq!(merged.actors[2].name, "Other");
    }

    #[test]
    fn matching_name_cannot_override_conflicting_ids_and_cap_still_allows_backfill() {
        let primary = MetadataResult {
            actors: (1..=PEOPLE_CAP)
                .map(|i| actor(&format!("Person {i}"), "Tmdb", &i.to_string()))
                .collect(),
            ..Default::default()
        };
        let secondary = MetadataResult {
            actors: vec![
                PersonInfo {
                    role: Some("Wrong".into()),
                    ..actor("Person 1", "Tmdb", "88")
                },
                actor("Extra", "Tmdb", "99"),
                PersonInfo {
                    role: Some("Right".into()),
                    ..actor("Other name", "Tmdb", "1")
                },
            ],
            ..Default::default()
        };
        let merged = merge(&[(1, primary), (2, secondary)]);
        assert_eq!(merged.actors.len(), PEOPLE_CAP);
        assert_eq!(merged.actors[0].role.as_deref(), Some("Right"));
    }

    #[test]
    fn higher_priority_wins_for_title() {
        let sources = vec![
            make_result(3, "TVDB Title", None, vec![]),
            make_result(2, "TMDB Title", None, vec![]),
        ];
        let merged = merge(&sources);
        assert_eq!(merged.title.as_deref(), Some("TMDB Title"));
    }

    #[test]
    fn lower_priority_fills_missing_fields() {
        let sources = vec![
            make_result(2, "TMDB Title", None, vec![]),
            make_result(3, "TVDB Title", Some("TVDB overview"), vec!["Drama"]),
        ];
        let merged = merge(&sources);
        assert_eq!(merged.title.as_deref(), Some("TMDB Title"));
        assert_eq!(merged.overview.as_deref(), Some("TVDB overview"));
        assert_eq!(merged.genres, vec!["Drama"]);
    }

    #[test]
    fn lower_priority_fills_blank_strings_and_arrays() {
        let mut blank = make_result(2, "", Some("  "), vec![" "]);
        blank.1.provider_ids.insert("Tmdb".into(), "".into());
        let fallback = make_result(3, "中文标题", Some("中文简介"), vec!["剧情"]);

        let merged = merge(&[blank, fallback]);

        assert_eq!(merged.title.as_deref(), Some("中文标题"));
        assert_eq!(merged.overview.as_deref(), Some("中文简介"));
        assert_eq!(merged.genres, vec!["剧情"]);
        assert!(!merged.provider_ids.contains_key("Tmdb"));
    }

    #[test]
    fn provider_ids_are_merged() {
        let mut r1 = MetadataResult::default();
        r1.provider_ids.insert("Tmdb".into(), "123".into());
        let mut r2 = MetadataResult::default();
        r2.provider_ids.insert("Imdb".into(), "tt456".into());
        r2.provider_ids.insert("Tmdb".into(), "999".into()); // should not overwrite

        let sources = vec![(2, r1), (3, r2)];
        let merged = merge(&sources);
        assert_eq!(
            merged.provider_ids.get("Tmdb").map(String::as_str),
            Some("123")
        );
        assert_eq!(
            merged.provider_ids.get("Imdb").map(String::as_str),
            Some("tt456")
        );
    }

    #[test]
    fn hierarchy_lookup_requires_exact_numeric_child_coordinates() {
        for (id, kind) in [
            ("42", MediaType::Season),
            ("42:1", MediaType::Movie),
            ("42:1", MediaType::Episode),
            ("42:1:2", MediaType::Season),
            ("42:1:2:3", MediaType::Episode),
            ("42:-1", MediaType::Season),
            ("42:+1", MediaType::Season),
            ("42:1:0", MediaType::Episode),
            ("0:1", MediaType::Season),
            ("abc:1", MediaType::Season),
        ] {
            assert!(HierarchyLookup::parse(id, kind).is_none(), "{id} {kind:?}");
        }
        assert!(HierarchyLookup::parse("42:0:1", MediaType::Episode).is_some());
    }

    #[test]
    fn hierarchy_detail_must_match_parent_coordinates_and_have_a_child_id() {
        for provider in ["Tmdb", "Tvdb", "Bangumi"] {
            let key = HierarchyLookup::parse("42:1:2", MediaType::Episode).unwrap();
            let mut detail = MetadataResult {
                season_number: Some(1),
                episode_number: Some(2),
                provider_ids: HashMap::from([(provider.into(), "98765".into())]),
                ..Default::default()
            };
            assert!(key.verifies(provider, &detail));
            detail.season_number = None;
            assert!(!key.verifies(provider, &detail));
            detail.season_number = Some(1);
            detail.episode_number = Some(3);
            assert!(!key.verifies(provider, &detail));
            detail.episode_number = Some(2);
            let parent = format!("{provider}Series");
            detail.provider_ids.insert(parent.clone(), "43".into());
            assert!(!key.verifies(provider, &detail));
            detail.provider_ids.insert(parent, "42".into());
            for malformed in ["42:1:2", "abc", "0"] {
                detail
                    .provider_ids
                    .insert(provider.into(), malformed.into());
                assert!(!key.verifies(provider, &detail));
            }
        }
    }

    #[test]
    fn trusted_ids_use_canonical_keys_and_conflicts_outweigh_shared_aliases() {
        let mut known = HashMap::new();
        merge_provider_ids(
            &mut known,
            &HashMap::from([
                ("TMDB".into(), " 123 ".into()),
                ("imdb".into(), "tt456".into()),
            ]),
        );
        let candidate = HashMap::from([
            ("Tmdb".into(), "999".into()),
            ("Imdb".into(), "TT456".into()),
        ]);
        assert_eq!(
            compare_identity(&known, &candidate),
            IdentityMatch::Conflict
        );
        merge_provider_ids(&mut known, &candidate);
        assert_eq!(known["Tmdb"], "123");
        assert_eq!(known.len(), 2);
    }

    #[test]
    fn empty_sources_returns_default() {
        let merged = merge(&[]);
        assert!(merged.title.is_none());
        assert!(merged.genres.is_empty());
    }

    #[test]
    fn single_source_passes_through() {
        let sources = vec![make_result(2, "Movie", Some("Plot"), vec!["Action"])];
        let merged = merge(&sources);
        assert_eq!(merged.title.as_deref(), Some("Movie"));
        assert_eq!(merged.overview.as_deref(), Some("Plot"));
        assert_eq!(merged.genres, vec!["Action"]);
    }
}
