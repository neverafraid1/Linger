use sqlx::{Postgres, QueryBuilder, Transaction};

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

fn chinese_search_terms(term: &str, enabled: bool) -> [Option<String>; 2] {
    if !enabled {
        return [None, None];
    }
    let normalized = emby_core::chinese::normalize_search_query(term);
    let compact = emby_core::chinese::compact_search_query(term);
    let distinct_compact = !compact.is_empty() && compact != normalized;
    [
        (!normalized.is_empty()).then_some(normalized),
        distinct_compact.then_some(compact),
    ]
}

/// Returns true for CJK Han ideographs matching `linlang_search_cjk_unigrams`
/// in PostgreSQL: Unified Ideographs (`U+4E00..=U+9FFF`), Extension A
/// (`U+3400..=U+4DBF`), Compatibility Ideographs (`U+F900..=U+FAFF`), and
/// Extension B (`U+20000..=U+2A6DF`).
pub(crate) fn is_cjk_ideograph(ch: char) -> bool {
    matches!(
        ch as u32,
        0x4E00..=0x9FFF | 0x3400..=0x4DBF | 0xF900..=0xFAFF | 0x20000..=0x2A6DF
    )
}

struct SearchPattern {
    term: String,
    pattern: String,
    raw: bool,
}

impl SearchPattern {
    fn has_bigrams(&self) -> bool {
        self.term.chars().nth(1).is_some()
    }

    fn is_single_cjk_unigram(&self) -> bool {
        let mut chars = self.term.chars();
        matches!((chars.next(), chars.next()), (Some(ch), None) if is_cjk_ideograph(ch))
    }
}

// A single short branch can make PostgreSQL evaluate the other branches'
// bigram expressions row by row. Decide once for the whole OR or UNION.
fn can_use_bigram_index(patterns: &[SearchPattern]) -> bool {
    !patterns.is_empty() && patterns.iter().all(SearchPattern::has_bigrams)
}

// Catalog Movie/Series queries also have a partial CJK single-character GIN
// index (`media_entities_catalog_cjk_unigram_idx`). Single-char Latin/digit
// queries stay on the non-indexed path so the index remains compact.
fn can_use_catalog_search_index(patterns: &[SearchPattern]) -> bool {
    !patterns.is_empty()
        && patterns
            .iter()
            .all(|pattern| pattern.has_bigrams() || pattern.is_single_cjk_unigram())
}

/// Emit normalized, distinct compact, then (unless normalized already matches)
/// raw text. Items lowercase LIKE patterns while people preserve case for ILIKE.
fn search_patterns(
    term: &str,
    chinese: bool,
    escape: fn(&str) -> String,
) -> impl Iterator<Item = SearchPattern> {
    let terms = chinese_search_terms(term, chinese);
    let include_raw = terms[0].as_deref() != Some(term.to_lowercase().as_str());
    patterns_from_terms(terms, include_raw.then(|| term.to_owned()), escape)
}

fn patterns_from_terms(
    terms: [Option<String>; 2],
    raw: Option<String>,
    escape: fn(&str) -> String,
) -> impl Iterator<Item = SearchPattern> {
    terms
        .into_iter()
        .flatten()
        .map(|value| (value, false))
        .chain(raw.map(|value| (value, true)))
        .map(move |(term, raw)| SearchPattern {
            pattern: escape(&term),
            term,
            raw,
        })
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

/// Bind the rating, normalized tags and inclusive flag in consecutive slots.
pub(crate) fn positional_policy_filter(
    alias: &'static str,
    first_param: usize,
    tags: Option<&[String]>,
    inclusive: bool,
) -> (Option<Vec<String>>, String) {
    let tags = normalize_policy_tags(tags);
    let predicate = policy_filter_sql(
        alias,
        &format!("${first_param}"),
        &format!("${}", first_param + 1),
        &format!("${}", first_param + 2),
        tags.is_some(),
        inclusive,
    );
    (tags, predicate)
}

pub(crate) fn push_parental_rating_filter(
    qb: &mut QueryBuilder<Postgres>,
    alias: &'static str,
    limit: Option<i32>,
) {
    if let Some(limit) = limit {
        if limit < 0 {
            qb.push(" AND FALSE");
        } else {
            qb.push(" AND (")
                .push(items::inherited_parental_rating_value_sql(alias))
                .push(") <= ")
                .push_bind(limit);
        }
    }
}

pub(crate) fn push_normalized_tag_filter(
    qb: &mut QueryBuilder<Postgres>,
    alias: &'static str,
    tags: Option<Vec<String>>,
    inclusive: bool,
) {
    let Some(tags) = tags else { return };
    // Keep both partial GIN predicates visible to generic plans.
    if inclusive {
        qb.push(format!(
            " AND jsonb_typeof({alias}.tags) = 'array' AND {alias}.tags <> '[]'::jsonb \
             AND linlang_normalized_text_array({alias}.tags) ?| "
        ))
        .push_bind(tags);
    } else {
        qb.push(format!(
            " AND NOT (linlang_normalized_text_array({alias}.tags) ?| "
        ))
        .push_bind(tags)
        .push(")");
    }
}

pub(crate) async fn lock_text_advisory_tx(
    tx: &mut Transaction<'_, Postgres>,
    key: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(key)
        .execute(&mut **tx)
        .await?;
    Ok(())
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
pub mod external_lists;
pub mod images;
pub mod import_jobs;
pub mod items;
pub mod libraries;
pub mod notifications;
pub mod people;
pub mod playback_reporting;
pub mod playlists;
pub mod playstate;
pub mod posterizarr;
pub mod resource_ids;
pub mod scrape_tracking;
pub mod scrobble;
pub mod search_index;
pub mod sessions;
pub mod settings;
pub mod smart_collections;
pub mod tasks;
pub mod taxonomy;
pub mod track_selections;
pub mod user_data_key;
pub mod users;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bigram_index_requires_two_characters_in_every_search_branch() {
        assert!(!can_use_bigram_index(&[]));
        for (term, expected_terms, indexed) in [
            ("d", vec!["d"], false),
            ("d.", vec!["d.", "d"], false),
            ("复", vec!["复"], false),
            ("dy", vec!["dy"], true),
            ("谍影", vec!["谍影"], true),
            ("谍.影", vec!["谍.影", "谍影"], true),
        ] {
            let patterns: Vec<_> = search_patterns(term, true, escape_like_substring).collect();
            let terms: Vec<_> = patterns.iter().map(|p| p.term.as_str()).collect();
            assert_eq!(terms, expected_terms, "{term}");
            assert_eq!(can_use_bigram_index(&patterns), indexed, "{term}");
        }
    }

    #[test]
    fn raw_search_checks_the_unescaped_term_without_compacting_it() {
        for (term, indexed) in [("d", false), ("%", false), ("龙", false), ("d.", true)] {
            let patterns: Vec<_> = search_patterns(term, false, escape_like_substring).collect();
            assert_eq!(patterns.len(), 1);
            assert!(patterns[0].raw);
            assert_eq!(can_use_bigram_index(&patterns), indexed, "{term}");
        }
    }

    #[test]
    fn cjk_ideograph_and_unigram_detection_matches_sql_ranges() {
        for ch in [
            '猫',
            '龍',
            '\u{4E00}',
            '\u{9FFF}',
            '\u{3400}',
            '\u{4DBF}',
            '\u{F900}',
            '\u{FAFF}',
            '\u{20000}',
            '\u{2A6DF}',
        ] {
            assert!(is_cjk_ideograph(ch), "expected CJK ideograph: {ch:?}");
        }
        for ch in [
            'a',
            'Z',
            '1',
            ' ',
            '。',
            'あ',
            '가',
            '\u{33FF}',
            '\u{4DC0}',
            '\u{4DFF}',
            '\u{A000}',
            '\u{F8FF}',
            '\u{FB00}',
            '\u{1FFFF}',
            '\u{2A6E0}',
        ] {
            assert!(!is_cjk_ideograph(ch), "expected non-CJK: {ch:?}");
        }

        for (term, expected) in [
            ("猫", true),
            ("龍", true),
            ("\u{3400}", true),
            ("\u{F900}", true),
            ("\u{20000}", true),
            ("", false),
            ("a", false),
            ("1", false),
            ("ab", false),
            ("猫猫", false),
            ("猫.", false),
            ("。", false),
        ] {
            for raw in [false, true] {
                let pattern = SearchPattern {
                    term: term.to_owned(),
                    pattern: escape_like_substring(term),
                    raw,
                };
                assert_eq!(
                    pattern.is_single_cjk_unigram(),
                    expected,
                    "term={term:?} raw={raw}"
                );
            }
        }
    }

    #[test]
    fn catalog_search_index_enables_cjk_unigrams_without_indexing_short_ascii() {
        assert!(!can_use_catalog_search_index(&[]));
        for (term, chinese, bigram, catalog) in [
            ("猫", true, false, true),
            ("貓", true, false, true),
            ("猫", false, false, true),
            ("貓", false, false, true),
            ("\u{3400}", true, false, true),
            ("猫.", true, false, true),
            ("蝙蝠侠", true, true, true),
            ("a", true, false, false),
            ("1", true, false, false),
            ("d.", true, false, false),
            ("a", false, false, false),
            ("1", false, false, false),
        ] {
            let patterns: Vec<_> = search_patterns(term, chinese, escape_like_substring).collect();
            assert_eq!(
                can_use_bigram_index(&patterns),
                bigram,
                "bigram term={term:?} chinese={chinese}"
            );
            assert_eq!(
                can_use_catalog_search_index(&patterns),
                catalog,
                "catalog term={term:?} chinese={chinese}"
            );
        }
    }
}
