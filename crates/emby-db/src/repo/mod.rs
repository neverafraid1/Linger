// SQLx 0.9 requires an explicit audit boundary around dynamically assembled
// SQL. This macro is only for repository-owned column lists and allowlisted
// clauses; request values must continue to use bind parameters.
macro_rules! trusted_sql {
    ($($tokens:tt)*) => {
        sqlx::AssertSqlSafe(format!($($tokens)*))
    };
}

/// Per-user visibility policy (`MaxParentalRating` + `BlockedTags`) enforced
/// consistently across items, people, taxonomy, TV folder counts, and library
/// root counts.
#[derive(Debug, Clone, Copy, Default)]
pub struct VisibilityPolicy<'a> {
    pub parental_rating_limit: Option<i32>,
    pub blocked_tags: Option<&'a [String]>,
    pub tag_blocking_mode_inclusive: bool,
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

/// Escapes SQL `LIKE` / `ILIKE` wildcard characters (`\`, `%`, `_`) using `\`
/// as the escape character (`ESCAPE '\'`).
pub(crate) fn escape_like(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

/// Escapes `value` for a case-insensitive or exact substring `LIKE`/`ILIKE`
/// match (`%escaped%` with `ESCAPE '\'`).
pub(crate) fn escape_like_substring(value: &str) -> String {
    format!("%{}%", escape_like(value))
}

/// Builds a parameterized SQL predicate enforcing `BlockedTags` (absent,
/// inclusive, or exclusive) on a `media_entities` table alias.
///
/// Distinct SQL shapes are emitted for absent/inclusive/exclusive modes so
/// PostgreSQL generic prepared plans can statically prove the partial GIN
/// predicate (`jsonb_typeof(tags) = 'array' AND tags <> '[]'::jsonb`) for
/// inclusive policies while keeping positional parameter bindings unchanged.
pub(crate) fn tag_policy_filter_sql(
    alias: &str,
    tags_param: &str,
    inclusive_param: &str,
    has_tags: bool,
    inclusive: bool,
) -> String {
    if !has_tags {
        format!(
            "({tags_param}::TEXT[] IS NULL AND ({inclusive_param}::BOOLEAN OR NOT {inclusive_param}::BOOLEAN))"
        )
    } else if inclusive {
        format!(
            "({inclusive_param}::BOOLEAN \
              AND jsonb_typeof({alias}.tags) = 'array' \
              AND {alias}.tags <> '[]'::jsonb \
              AND linlang_normalized_text_array({alias}.tags) ?| {tags_param})"
        )
    } else {
        format!(
            "(NOT {inclusive_param}::BOOLEAN \
              AND NOT (linlang_normalized_text_array({alias}.tags) ?| {tags_param}))"
        )
    }
}

/// Builds a parameterized SQL visibility predicate enforcing `MaxParentalRating`
/// and `BlockedTags` (absent, inclusive, or exclusive) on a `media_entities`
/// table alias.
pub(crate) fn policy_filter_sql(
    alias: &str,
    rating_param: &str,
    tags_param: &str,
    inclusive_param: &str,
    has_tags: bool,
    inclusive: bool,
) -> String {
    let rating_expression = crate::repo::items::inherited_parental_rating_value_sql(alias);
    let tag_filter = tag_policy_filter_sql(alias, tags_param, inclusive_param, has_tags, inclusive);
    format!(
        "({rating_param}::INTEGER IS NULL OR ({rating_param}::INTEGER >= 0 AND ({rating_expression}) <= {rating_param})) \
         AND {tag_filter}"
    )
}

/// Matches items directly under `$parent` (including library-root Movies and
/// Series whose `parent_id` is `NULL` and `library_id = $parent`), or
/// recursively anywhere under that library, series, or season when `$recursive`
/// is true.
pub(crate) fn parent_scope_sql(alias: &str, parent_param: &str, recursive_param: &str) -> String {
    format!(
        "({parent_param}::bigint IS NULL \
          OR {alias}.parent_id = {parent_param} \
          OR ({alias}.parent_id IS NULL AND {alias}.library_id = {parent_param}) \
          OR ({recursive_param}::boolean AND (\
              {alias}.library_id = {parent_param} \
              OR {alias}.series_id = {parent_param} \
              OR {alias}.season_id = {parent_param}\
          )))"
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
pub mod resource_ids;
pub mod scrobble;
pub mod search_index;
pub mod sessions;
pub mod settings;
pub mod tasks;
pub mod taxonomy;
pub mod user_data_key;
pub mod users;
