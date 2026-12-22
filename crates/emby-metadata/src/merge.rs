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

use crate::provider::MetadataResult;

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
        merge_opt!(series_name);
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
        merge_num!(critic_rating);
        merge_num!(season_count);
        merge_num!(episode_count);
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

        // Provider IDs — merge all (don't overwrite existing keys)
        for (k, v) in &src.provider_ids {
            if k.trim().is_empty() || v.trim().is_empty() {
                continue;
            }
            result
                .provider_ids
                .entry(k.clone())
                .or_insert_with(|| v.clone());
        }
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
