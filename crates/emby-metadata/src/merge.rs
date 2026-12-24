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

use crate::provider::{MediaType, MetadataResult};

pub(crate) const TRUSTED_PROVIDERS: [&str; 3] = ["Tmdb", "Tvdb", "Imdb"];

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
            if matches!(key, "Tmdb" | "Tvdb") && !is_numeric_provider_id(id.trim()) {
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

/// Merge multiple MetadataResult instances by priority.
///
/// `sources` is a slice of (priority, result) pairs.
/// Lower priority number = higher precedence.
pub fn merge(sources: &[(u32, MetadataResult)]) -> MetadataResult {
    if sources.is_empty() {
        return MetadataResult::default();
    }

    // Sort by priority ascending (lowest number first = highest priority)
    let mut sorted: Vec<&(u32, MetadataResult)> = sources.iter().collect();
    sorted.sort_by_key(|(p, _)| *p);

    let mut result = MetadataResult::default();

    for (_, src) in &sorted {
        // Scalar string fields — take first non-None value
        macro_rules! merge_opt {
            ($field:ident) => {
                if result.$field.is_none()
                    && src
                        .$field
                        .as_deref()
                        .is_some_and(|value| !value.trim().is_empty())
                {
                    result.$field = src.$field.clone();
                }
            };
        }

        merge_opt!(title);
        merge_opt!(original_title);
        merge_opt!(sort_title);
        merge_opt!(overview);
        merge_opt!(tagline);
        merge_opt!(premiere_date);
        merge_opt!(end_date);
        merge_opt!(status);
        merge_opt!(official_rating);
        merge_opt!(primary_image_url);
        merge_opt!(collection_id);
        merge_opt!(collection_name);

        // Numeric optional fields
        macro_rules! merge_num {
            ($field:ident) => {
                if result.$field.is_none() && src.$field.is_some() {
                    result.$field = src.$field;
                }
            };
        }

        merge_num!(year);
        merge_num!(runtime_minutes);
        merge_num!(community_rating);
        merge_num!(season_number);
        merge_num!(episode_number);

        // Array fields — take first non-empty array
        macro_rules! merge_string_vec {
            ($field:ident) => {
                if result.$field.is_empty() {
                    result.$field = src
                        .$field
                        .iter()
                        .filter(|value| !value.trim().is_empty())
                        .cloned()
                        .collect();
                }
            };
        }

        merge_string_vec!(genres);
        merge_string_vec!(tags);
        merge_string_vec!(studios);
        merge_string_vec!(production_locations);

        macro_rules! merge_people {
            ($field:ident) => {
                if result.$field.is_empty() {
                    result.$field = src
                        .$field
                        .iter()
                        .filter(|person| !person.name.trim().is_empty())
                        .cloned()
                        .collect();
                }
            };
        }
        merge_people!(directors);
        merge_people!(writers);
        merge_people!(actors);

        merge_provider_ids(&mut result.provider_ids, &src.provider_ids);
    }

    // Set provider name to the highest-priority source that contributed
    if let Some((_, first)) = sorted.first() {
        result.provider_name = first.provider_name.clone();
        result.priority = first.priority;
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
                provider_name: format!("Provider{priority}"),
                priority,
                title: Some(title.into()),
                overview: overview.map(String::from),
                genres: genres.into_iter().map(String::from).collect(),
                ..Default::default()
            },
        )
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
        for provider in ["Tmdb", "Tvdb"] {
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
