// SQLx 0.9 requires an explicit audit boundary around dynamically assembled
// SQL. This macro is only for repository-owned column lists and allowlisted
// clauses; request values must continue to use bind parameters.
macro_rules! trusted_sql {
    ($($tokens:tt)*) => {
        sqlx::AssertSqlSafe(format!($($tokens)*))
    };
}

/// Normalizes user policy tags (`BlockedTags`) to match
/// `linlang_normalized_text_array(tags)` in PostgreSQL (trimmed + lowercase,
/// empty entries discarded). Returns `None` when no effective tags remain.
pub(crate) fn normalize_policy_tags(policy_tags: Option<&[String]>) -> Option<Vec<String>> {
    let tags: Vec<String> = policy_tags?
        .iter()
        .map(|tag| tag.trim().to_lowercase())
        .filter(|tag| !tag.is_empty())
        .collect();
    (!tags.is_empty()).then_some(tags)
}

/// Builds a parameterized SQL visibility predicate enforcing `MaxParentalRating`
/// and `BlockedTags` (inclusive or exclusive) on a `media_entities` table alias.
pub(crate) fn policy_filter_sql(
    alias: &str,
    rating_param: &str,
    tags_param: &str,
    inclusive_param: &str,
) -> String {
    let rating_expression = crate::repo::items::inherited_parental_rating_value_sql(alias);
    format!(
        "({rating_param}::INTEGER IS NULL OR ({rating_param}::INTEGER >= 0 AND ({rating_expression}) <= {rating_param})) \
         AND ({tags_param}::TEXT[] IS NULL OR cardinality({tags_param}) = 0 OR \
              CASE WHEN {inclusive_param} THEN linlang_normalized_text_array({alias}.tags) ?| {tags_param} \
                   ELSE NOT (linlang_normalized_text_array({alias}.tags) ?| {tags_param}) END)"
    )
}

pub mod activity;
pub mod api_keys;
pub mod collections;
pub mod devices;
pub mod episode_catalog;
pub mod images;
pub mod import_jobs;
pub mod items;
pub mod libraries;
pub mod notifications;
pub mod people;
pub mod playback_reporting;
pub mod playlists;
pub mod playstate;
pub mod public_ids;
pub mod scrobble;
pub mod search_index;
pub mod sessions;
pub mod settings;
pub mod tasks;
pub mod taxonomy;
pub mod user_data_key;
pub mod users;
