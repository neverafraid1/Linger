//! Dynamic Emby catalog query builder and compact index fast paths.

use emby_core::error::{AppError, AppResult};
use sqlx::{PgPool, Postgres, QueryBuilder};
use uuid::Uuid;

use super::{
    MEDIA_ITEM_FROM, SELECT_COLS, entity_search_text_sql, inherited_official_rating_sql,
    sort::{SortDirection, SortSpec, SqlSortTerm},
};
use crate::models::MediaItemRow;
use crate::repo::{
    SearchPattern, can_use_bigram_index, can_use_catalog_search_index, normalize_policy_tags,
    push_normalized_tag_filter, push_parental_rating_filter, search_patterns,
};

// Real Emby accepts five-digit Items pages (verified through 12,000 rows).
// Keep a high finite ceiling so one authenticated request cannot force an
// effectively unbounded allocation while normal Emby clients retain their
// requested page size.
pub(super) const MAX_ITEM_QUERY_LIMIT: i64 = 100_000;

pub(super) fn escaped_substring_pattern(value: &str) -> String {
    crate::repo::escape_like_substring(&value.to_lowercase())
}

#[derive(sqlx::FromRow)]
struct MediaItemRowWithCount {
    #[sqlx(flatten)]
    row: MediaItemRow,
    #[sqlx(rename = "__linlang_total_count")]
    total_count: i64,
}

fn should_use_window_total_count(q: &ItemQuery, effective_limit: Option<i64>) -> bool {
    !q.skip_total_count
        && effective_limit != Some(0)
        && q.name_contains
            .as_deref()
            .is_some_and(|term| !term.trim().is_empty())
}

fn push_indexed_search_branch_predicate(
    qb: &mut QueryBuilder<Postgres>,
    search: &SearchPattern,
    catalog_only: bool,
) {
    qb.push("SELECT search_entity.id FROM media_entities search_entity WHERE ");
    // Keep the partial catalog GIN predicate visible in every branch.
    if catalog_only {
        qb.push(
            "search_entity.type IN ('Movie', 'Series') \
             AND search_entity.primary_version_id IS NOT NULL AND ",
        );
    }
    let index_predicate = if search.has_bigrams() {
        "search_entity.search_text <> '' AND linlang_search_bigrams(search_entity.search_text) @> linlang_search_bigrams("
    } else {
        "search_entity.search_text <> '' AND linlang_search_cjk_unigrams(search_entity.search_text) @> linlang_search_cjk_unigrams("
    };
    qb.push(index_predicate)
        .push_bind(&search.term)
        .push(") AND ");
}

fn push_item_search_filter(
    qb: &mut QueryBuilder<Postgres>,
    patterns: &[SearchPattern],
    entity_fast_path: bool,
    catalog_only: bool,
) {
    let use_search_index = if catalog_only {
        can_use_catalog_search_index(patterns)
    } else {
        can_use_bigram_index(patterns)
    };
    let alias = if use_search_index {
        qb.push(if entity_fast_path {
            " AND media_items.id IN ("
        } else {
            " AND version.entity_id IN ("
        });
        "search_entity"
    } else {
        // Match the scoped rows directly. The indexed query also excludes
        // empty search_text for raw metadata matches.
        if catalog_only && !entity_fast_path {
            qb.push(" AND media_items.primary_version_id IS NOT NULL");
        }
        qb.push(" AND (media_items.search_text <> '' AND (");
        "media_items"
    };

    for (index, search) in patterns.iter().enumerate() {
        if index > 0 {
            qb.push(if use_search_index { " UNION " } else { " OR " });
        }
        if use_search_index {
            push_indexed_search_branch_predicate(qb, search, catalog_only);
        }
        if search.raw {
            qb.push("LOWER(")
                .push(entity_search_text_sql(alias))
                .push(") LIKE ");
        } else {
            qb.push(alias).push(".search_text LIKE ");
        }
        qb.push_bind(&search.pattern).push(" ESCAPE '\\'");
    }
    qb.push(if use_search_index { ")" } else { "))" });
}

pub(super) fn effective_item_query_limit(query: &ItemQuery) -> Option<i64> {
    query
        .limit
        .map(|limit| limit.clamp(0, MAX_ITEM_QUERY_LIMIT))
}

const EFFECTIVE_RUNTIME_TICKS_SQL: &str = r#"COALESCE(
    CASE
        WHEN jsonb_typeof(version.media_sources) = 'array'
         AND jsonb_array_length(version.media_sources) > 0
         AND pg_input_is_valid(NULLIF(BTRIM(version.media_sources->0->>'RunTimeTicks'), ''), 'bigint')
        THEN NULLIF(BTRIM(version.media_sources->0->>'RunTimeTicks'), '')::BIGINT
        ELSE NULL
    END,
    version.run_time_ticks,
    CASE
        WHEN media_items.type = 'Series' THEN (
            SELECT AVG(epv.run_time_ticks)::BIGINT
            FROM media_entities ep
            JOIN media_versions epv ON epv.entity_id = ep.id
            WHERE ep.type = 'Episode'
              AND ep.series_id = version.id
              AND epv.run_time_ticks IS NOT NULL
              AND epv.run_time_ticks > 0
        )
        ELSE NULL
    END
)"#;

/// Virtual smart library rules, deterministic random sampling, pinning, and
/// per-user taste scoring overlaid on standard `ItemQuery` ACL/client filters.
#[derive(Debug, Default, Clone)]
pub struct VirtualLibraryQuery {
    pub rule_min_community_rating: Option<f32>,
    pub rule_max_community_rating: Option<f32>,
    pub min_production_year: Option<i32>,
    pub max_production_year: Option<i32>,
    pub min_runtime_ticks: Option<i64>,
    pub max_runtime_ticks: Option<i64>,
    pub required_genres_any: Option<Vec<String>>,
    pub exclude_genres: Option<Vec<String>>,
    pub required_studios_any: Option<Vec<String>>,
    pub people: Vec<String>,
    pub required_tags_all: Option<Vec<String>>,
    pub exclude_tags: Option<Vec<String>>,
    pub production_locations: Option<Vec<String>>,
    pub added_after: Option<chrono::DateTime<chrono::Utc>>,
    pub min_video_width: Option<i32>,
    pub hdr_mode: Option<String>,
    pub rule_is_played: Option<bool>,
    pub rule_is_favorite: Option<bool>,
    pub pinned_item_ids: Vec<i64>,
    pub deterministic_random_seed: Option<String>,
    pub max_pool_items: Option<i64>,
    pub taste_profile: Option<super::taste::UserTasteProfile>,
    pub has_explicit_client_sort: bool,
}

fn normalize_lower_values(values: Option<&[String]>) -> Vec<String> {
    values
        .map(|items| {
            items
                .iter()
                .map(|value| value.trim().to_lowercase())
                .filter(|value| !value.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

fn has_non_empty_strings(values: Option<&[String]>) -> bool {
    values.is_some_and(|items| items.iter().any(|value| !value.trim().is_empty()))
}

pub(super) fn hdr_stream_predicate_sql(streams_col: &str, hdr_mode: &str) -> Option<String> {
    let mode_cond = match hdr_mode.trim().to_ascii_lowercase().as_str() {
        "hdr" => {
            "(LOWER(COALESCE(st.value->>'VideoRange', '')) = 'hdr' \
              OR LOWER(COALESCE(st.value->>'VideoRangeType', '')) LIKE '%hdr%' \
              OR LOWER(COALESCE(st.value->>'VideoRangeType', '')) LIKE '%dovi%' \
              OR LOWER(COALESCE(st.value->>'VideoRangeType', '')) LIKE '%dolby%' \
              OR LOWER(COALESCE(st.value->>'VideoRangeType', '')) LIKE '%hlg%' \
              OR LOWER(COALESCE(st.value->>'ExtendedVideoType', '')) = 'dolbyvision')"
        }
        "dolby_vision" => {
            "(LOWER(COALESCE(st.value->>'VideoRangeType', '')) LIKE '%dovi%' \
              OR LOWER(COALESCE(st.value->>'VideoRangeType', '')) LIKE '%dolby%' \
              OR LOWER(COALESCE(st.value->>'ExtendedVideoType', '')) = 'dolbyvision')"
        }
        "hdr10" => "(LOWER(COALESCE(st.value->>'VideoRangeType', '')) LIKE 'hdr10%')",
        _ => return None,
    };
    Some(format!(
        "EXISTS (SELECT 1 FROM jsonb_array_elements(\
            CASE WHEN jsonb_typeof({streams_col}) = 'array' \
                 THEN {streams_col} ELSE '[]'::jsonb END\
         ) AS st(value) \
         WHERE LOWER(COALESCE(st.value->>'Type', st.value->>'StreamType', '')) = 'video' \
           AND {mode_cond})"
    ))
}

fn push_entity_user_exists(qb: &mut QueryBuilder<Postgres>, uid: Uuid, cond: &str) {
    qb.push("EXISTS (SELECT 1 FROM user_item_data user_data WHERE user_data.user_id = ")
        .push_bind(uid)
        .push(" AND user_data.data_key = media_items.user_data_key AND ")
        .push(cond)
        .push(")");
}

fn push_episode_policy_filters(qb: &mut QueryBuilder<Postgres>, q: &ItemQuery) {
    push_parental_rating_filter(qb, "ep", q.parental_rating_limit);
    push_normalized_tag_filter(
        qb,
        "ep",
        normalize_policy_tags(q.policy_blocked_tags.as_deref()),
        q.policy_tag_blocking_mode_inclusive,
    );
}

fn push_played_filter(
    qb: &mut QueryBuilder<Postgres>,
    uid: Uuid,
    value: bool,
    q: &ItemQuery,
    hierarchy_id_col: &str,
    can_include_tv_folder: bool,
) {
    qb.push(" AND ");
    if !value {
        qb.push("NOT ");
    }
    if !can_include_tv_folder {
        push_entity_user_exists(qb, uid, "user_data.played = TRUE");
        return;
    }
    // For Series and Season folders, played status derives from policy-visible
    // child episodes (all visible episodes watched and at least one visible
    // episode present), matching `get_tv_folder_counts` and Emby's UI badge.
    qb.push(format!(
        "(CASE \
             WHEN media_items.type = 'Series' THEN \
                 EXISTS (SELECT 1 FROM media_entities ep WHERE ep.type = 'Episode' AND ep.series_id = {hierarchy_id_col}"
    ));
    push_episode_policy_filters(qb, q);
    qb.push(format!(
        ") AND NOT EXISTS ( \
                     SELECT 1 FROM media_entities ep \
                     WHERE ep.type = 'Episode' AND ep.series_id = {hierarchy_id_col}"
    ));
    push_episode_policy_filters(qb, q);
    qb.push(
        " AND NOT EXISTS ( \
                           SELECT 1 FROM user_item_data epu \
                           WHERE epu.data_key = ep.user_data_key AND epu.user_id = ",
    )
    .push_bind(uid)
    .push(format!(
        " AND epu.played = TRUE \
                       ) \
                 ) \
             WHEN media_items.type = 'Season' THEN \
                 EXISTS (SELECT 1 FROM media_entities ep WHERE ep.type = 'Episode' AND (ep.parent_id = {hierarchy_id_col} OR ep.season_id = {hierarchy_id_col})"
    ));
    push_episode_policy_filters(qb, q);
    qb.push(format!(
        ") AND NOT EXISTS ( \
                     SELECT 1 FROM media_entities ep \
                     WHERE ep.type = 'Episode' AND (ep.parent_id = {hierarchy_id_col} OR ep.season_id = {hierarchy_id_col})"
    ));
    push_episode_policy_filters(qb, q);
    qb.push(
        " AND NOT EXISTS ( \
                           SELECT 1 FROM user_item_data epu \
                           WHERE epu.data_key = ep.user_data_key AND epu.user_id = ",
    )
    .push_bind(uid)
    .push(" AND epu.played = TRUE)) ELSE ");
    push_entity_user_exists(qb, uid, "user_data.played = TRUE");
    qb.push(" END)");
}

fn push_favorite_filter(qb: &mut QueryBuilder<Postgres>, uid: Uuid, value: bool) {
    qb.push(" AND ");
    if !value {
        qb.push("NOT ");
    }
    push_entity_user_exists(qb, uid, "user_data.is_favorite = TRUE");
}

fn push_jsonb_name_array_match(
    qb: &mut QueryBuilder<Postgres>,
    column: &str,
    alias: &str,
    values: Vec<String>,
    negated: bool,
) {
    let prefix = if negated { " AND NOT " } else { " AND " };
    qb.push(format!(
        "{prefix}EXISTS (SELECT 1 FROM jsonb_array_elements(\
         CASE WHEN jsonb_typeof(media_items.{column}) = 'array' \
         THEN media_items.{column} ELSE '[]'::jsonb END) AS {alias}(value) \
         WHERE LOWER(BTRIM(CASE WHEN jsonb_typeof({alias}.value) = 'string' \
         THEN {alias}.value #>> '{{}}' WHEN jsonb_typeof({alias}.value) = 'object' \
         THEN COALESCE({alias}.value->>'Name', {alias}.value->>'name', '') \
         ELSE '' END)) = ANY("
    ))
    .push_bind(values)
    .push("))");
}

pub(super) fn virtual_rule_has_predicates(vr: &VirtualLibraryQuery, has_user_id: bool) -> bool {
    vr.rule_min_community_rating.is_some_and(|v| v.is_finite())
        || vr.rule_max_community_rating.is_some_and(|v| v.is_finite())
        || vr.min_production_year.is_some()
        || vr.max_production_year.is_some()
        || vr.min_runtime_ticks.is_some()
        || vr.max_runtime_ticks.is_some()
        || has_non_empty_strings(vr.required_genres_any.as_deref())
        || has_non_empty_strings(vr.exclude_genres.as_deref())
        || has_non_empty_strings(vr.required_studios_any.as_deref())
        || has_non_empty_strings(Some(&vr.people))
        || has_non_empty_strings(vr.required_tags_all.as_deref())
        || has_non_empty_strings(vr.exclude_tags.as_deref())
        || has_non_empty_strings(vr.production_locations.as_deref())
        || vr.added_after.is_some()
        || vr.min_video_width.is_some()
        || vr
            .hdr_mode
            .as_deref()
            .and_then(|mode| hdr_stream_predicate_sql("version.media_streams", mode))
            .is_some()
        || (has_user_id && (vr.rule_is_played.is_some() || vr.rule_is_favorite.is_some()))
}

fn push_virtual_scalar_and_media_predicates(
    qb: &mut QueryBuilder<Postgres>,
    vr: &VirtualLibraryQuery,
) {
    if let Some(min_rating) = vr.rule_min_community_rating.filter(|v| v.is_finite()) {
        qb.push(" AND media_items.community_rating >= ")
            .push_bind(min_rating);
    }
    if let Some(max_rating) = vr.rule_max_community_rating.filter(|v| v.is_finite()) {
        qb.push(" AND media_items.community_rating <= ")
            .push_bind(max_rating);
    }
    if let Some(min_year) = vr.min_production_year {
        qb.push(" AND media_items.production_year >= ")
            .push_bind(min_year);
    }
    if let Some(max_year) = vr.max_production_year {
        qb.push(" AND media_items.production_year <= ")
            .push_bind(max_year);
    }
    if let Some(min_ticks) = vr.min_runtime_ticks {
        qb.push(" AND (")
            .push(EFFECTIVE_RUNTIME_TICKS_SQL)
            .push(") >= ")
            .push_bind(min_ticks);
    }
    if let Some(max_ticks) = vr.max_runtime_ticks {
        qb.push(" AND (")
            .push(EFFECTIVE_RUNTIME_TICKS_SQL)
            .push(") <= ")
            .push_bind(max_ticks);
    }
    if let Some(added_after) = vr.added_after {
        qb.push(" AND media_items.date_created >= ")
            .push_bind(added_after);
    }
    if let Some(width) = vr.min_video_width {
        qb.push(" AND ((version.width IS NOT NULL AND version.width >= ")
            .push_bind(width)
            .push(
                ") OR (media_items.type = 'Series' AND EXISTS (\
                    SELECT 1 FROM media_entities ep \
                    JOIN media_versions epv ON epv.entity_id = ep.id \
                    WHERE ep.type = 'Episode' AND ep.series_id = version.id \
                      AND epv.width IS NOT NULL AND epv.width >= ",
            )
            .push_bind(width)
            .push(")))");
    }
    if let Some(ref mode) = vr.hdr_mode
        && let Some(direct) = hdr_stream_predicate_sql("version.media_streams", mode)
        && let Some(episode) = hdr_stream_predicate_sql("epv.media_streams", mode)
    {
        qb.push(format!(
            " AND ({direct} OR (media_items.type = 'Series' AND EXISTS (\
                SELECT 1 FROM media_entities ep \
                JOIN media_versions epv ON epv.entity_id = ep.id \
                WHERE ep.type = 'Episode' AND ep.series_id = version.id AND {episode}\
            )))"
        ));
    }
}

fn push_virtual_taxonomy_and_user_predicates(
    qb: &mut QueryBuilder<Postgres>,
    vr: &VirtualLibraryQuery,
    q: &ItemQuery,
    hierarchy_id_col: &str,
    can_include_tv_folder: bool,
) {
    let required_genres = normalize_lower_values(vr.required_genres_any.as_deref());
    if !required_genres.is_empty() {
        push_jsonb_name_array_match(qb, "genres", "vg", required_genres, false);
    }
    let excluded_genres = normalize_lower_values(vr.exclude_genres.as_deref());
    if !excluded_genres.is_empty() {
        push_jsonb_name_array_match(qb, "genres", "vxg", excluded_genres, true);
    }
    let required_studios = normalize_lower_values(vr.required_studios_any.as_deref());
    if !required_studios.is_empty() {
        push_jsonb_name_array_match(qb, "studios", "vs", required_studios, false);
    }
    let required_people = normalize_lower_values(Some(&vr.people));
    if !required_people.is_empty() {
        let can_include_series = item_query_can_include_series(q);
        qb.push(
            " AND media_items.id IN (SELECT vp.entity_id FROM person_credits AS vp \
              WHERE LOWER(vp.name) = ANY(",
        )
        .push_bind(required_people.clone())
        .push(")");
        if let Some(v) = q.library_id {
            qb.push(" AND vp.library_id = ").push_bind(v);
        }
        if let Some(ref lib_ids) = q.library_ids
            && !lib_ids.is_empty()
        {
            qb.push(" AND vp.library_id = ANY(")
                .push_bind(lib_ids.clone())
                .push(")");
        }
        if can_include_series {
            qb.push(
                " UNION SELECT vsv.entity_id FROM person_credits AS vcp \
                  JOIN media_entities AS vchild ON vchild.id = vcp.entity_id \
                  JOIN media_versions AS vsv ON vsv.id = vchild.series_id \
                  WHERE vchild.series_id IS NOT NULL AND LOWER(vcp.name) = ANY(",
            )
            .push_bind(required_people)
            .push(")");
            if let Some(v) = q.library_id {
                qb.push(" AND vcp.library_id = ").push_bind(v);
            }
            if let Some(ref lib_ids) = q.library_ids
                && !lib_ids.is_empty()
            {
                qb.push(" AND vcp.library_id = ANY(")
                    .push_bind(lib_ids.clone())
                    .push(")");
            }
        }
        qb.push(")");
    }
    for tag in normalize_lower_values(vr.required_tags_all.as_deref()) {
        qb.push(
            " AND jsonb_typeof(media_items.tags) = 'array' \
              AND media_items.tags <> '[]'::jsonb \
              AND linlang_normalized_text_array(media_items.tags) ? ",
        )
        .push_bind(tag);
    }
    let excluded_tags = normalize_lower_values(vr.exclude_tags.as_deref());
    if !excluded_tags.is_empty() {
        qb.push(" AND NOT (linlang_normalized_text_array(media_items.tags) ?| ")
            .push_bind(excluded_tags)
            .push(")");
    }
    let locations = normalize_lower_values(vr.production_locations.as_deref());
    if !locations.is_empty() {
        qb.push(
            " AND EXISTS (SELECT 1 FROM jsonb_array_elements_text(\
                CASE WHEN jsonb_typeof(media_items.extra_data->'ProductionLocations') = 'array' \
                     THEN media_items.extra_data->'ProductionLocations' \
                     ELSE '[]'::jsonb END\
             ) AS loc(value) WHERE LOWER(BTRIM(loc.value)) = ANY(",
        )
        .push_bind(locations)
        .push("))");
    }
    if let Some(uid) = q.user_id {
        if let Some(played) = vr.rule_is_played {
            push_played_filter(qb, uid, played, q, hierarchy_id_col, can_include_tv_folder);
        }
        if let Some(favorite) = vr.rule_is_favorite {
            push_favorite_filter(qb, uid, favorite);
        }
    }
}

fn push_virtual_rule_filter(
    qb: &mut QueryBuilder<Postgres>,
    vr: &VirtualLibraryQuery,
    q: &ItemQuery,
    hierarchy_id_col: &str,
    can_include_tv_folder: bool,
) {
    if !virtual_rule_has_predicates(vr, q.user_id.is_some()) {
        return;
    }
    if !vr.pinned_item_ids.is_empty() {
        qb.push(" AND (media_items.primary_version_id = ANY(")
            .push_bind(vr.pinned_item_ids.clone())
            .push(") OR version.id = ANY(")
            .push_bind(vr.pinned_item_ids.clone())
            .push(") OR (1=1");
        push_virtual_scalar_and_media_predicates(qb, vr);
        push_virtual_taxonomy_and_user_predicates(
            qb,
            vr,
            q,
            hierarchy_id_col,
            can_include_tv_folder,
        );
        qb.push("))");
    } else {
        push_virtual_scalar_and_media_predicates(qb, vr);
        push_virtual_taxonomy_and_user_predicates(
            qb,
            vr,
            q,
            hierarchy_id_col,
            can_include_tv_folder,
        );
    }
}

fn push_taste_taxonomy_score(
    qb: &mut QueryBuilder<Postgres>,
    column: &str,
    alias: &str,
    pairs: &[(String, f32)],
) {
    let (names, weights): (Vec<String>, Vec<f32>) = pairs.iter().cloned().unzip();
    qb.push("COALESCE((SELECT SUM(tw.w)::double precision FROM unnest(")
        .push_bind(names)
        .push("::text[], ")
        .push_bind(weights)
        .push(format!(
            "::real[]) AS tw(name, w) WHERE EXISTS (\
                SELECT 1 FROM jsonb_array_elements(\
                    CASE WHEN jsonb_typeof(media_items.{column}) = 'array' \
                         THEN media_items.{column} ELSE '[]'::jsonb END\
                ) AS {alias}(value) \
                WHERE LOWER(BTRIM(\
                    CASE WHEN jsonb_typeof({alias}.value) = 'string' THEN {alias}.value #>> '{{}}' \
                         WHEN jsonb_typeof({alias}.value) = 'object' THEN COALESCE({alias}.value->>'Name', {alias}.value->>'name', '') \
                         ELSE '' END\
                )) = tw.name\
            )), 0.0::double precision)"
        ));
}

fn push_virtual_pool_projections(qb: &mut QueryBuilder<Postgres>, vr: &VirtualLibraryQuery) {
    if !vr.pinned_item_ids.is_empty() {
        qb.push(", CASE WHEN version.id = ANY(")
            .push_bind(vr.pinned_item_ids.clone())
            .push(") OR media_items.primary_version_id = ANY(")
            .push_bind(vr.pinned_item_ids.clone())
            .push(") THEN 0 ELSE 1 END AS _v_pin_rank, COALESCE(array_position(")
            .push_bind(vr.pinned_item_ids.clone())
            .push(", version.id), array_position(")
            .push_bind(vr.pinned_item_ids.clone())
            .push(", media_items.primary_version_id), 2147483647) AS _v_pin_pos");
    } else {
        qb.push(", 1 AS _v_pin_rank, 2147483647 AS _v_pin_pos");
    }

    match &vr.taste_profile {
        Some(profile) if profile.seed_count > 0 => {
            qb.push(", (");
            let mut has_term = false;
            for (column, alias, bucket) in [
                ("genres", "tg", profile.top_genres.as_slice()),
                ("studios", "ts", profile.top_studios.as_slice()),
                ("tags", "tt", profile.top_tags.as_slice()),
            ] {
                if bucket.is_empty() {
                    continue;
                }
                if has_term {
                    qb.push(" + ");
                }
                push_taste_taxonomy_score(qb, column, alias, bucket);
                has_term = true;
            }
            if has_term {
                qb.push(" + ");
            }
            qb.push(
                "COALESCE(media_items.community_rating::double precision, 6.0::double precision) * 0.5",
            );
            if let Some(ref seed) = vr.deterministic_random_seed {
                qb.push(" + ((hashtextextended(media_items.id::text || ':' || ")
                    .push_bind(seed.clone())
                    .push(", 0::bigint) & 1023)::double precision / 1024.0) * 1.5");
            }
            qb.push(") AS _v_taste_score");
        }
        Some(_) => {
            qb.push(", COALESCE(media_items.community_rating::double precision, 0.0::double precision) AS _v_taste_score");
        }
        None => {
            qb.push(", 0.0::double precision AS _v_taste_score");
        }
    }

    if let Some(ref seed) = vr.deterministic_random_seed {
        qb.push(", hashtextextended(media_items.id::text || ':' || ")
            .push_bind(seed.clone())
            .push(", 0::bigint) AS _v_rand_hash");
    } else {
        qb.push(", 0::bigint AS _v_rand_hash");
    }
}

fn projected_sort_order_parts(
    sql_terms: &[SqlSortTerm],
    prefix: &str,
    stable_id_col: &str,
    primary_dir: &str,
) -> Vec<String> {
    let mut parts = Vec::with_capacity(sql_terms.len() + 1);
    for (index, term) in sql_terms.iter().enumerate() {
        let alias = SqlSortTerm::alias(index);
        if term.is_random {
            parts.push(format!("{prefix}{alias} ASC"));
        } else {
            parts.push(format!(
                "{prefix}{alias} {} NULLS LAST",
                term.direction.sql()
            ));
        }
    }
    parts.push(format!("{prefix}{stable_id_col} {primary_dir}"));
    parts
}

pub(super) fn virtual_pool_order_sql(
    vr: &VirtualLibraryQuery,
    sql_terms: &[SqlSortTerm],
    prefix: &str,
    primary_dir: &str,
) -> String {
    let mut parts = vec![
        format!("{prefix}_v_pin_rank ASC"),
        format!("{prefix}_v_pin_pos ASC"),
    ];
    if vr.taste_profile.is_some() {
        parts.push(format!("{prefix}_v_taste_score DESC"));
        parts.push(format!("{prefix}_v_rand_hash ASC"));
        parts.push(format!("{prefix}_selected_version_id DESC"));
    } else if vr.deterministic_random_seed.is_some() {
        parts.push(format!("{prefix}_v_rand_hash ASC"));
        parts.push(format!("{prefix}_selected_version_id ASC"));
    } else {
        parts.extend(projected_sort_order_parts(
            sql_terms,
            prefix,
            "_selected_version_id",
            primary_dir,
        ));
    }
    parts.join(", ")
}

/// Query parameters for filtering and sorting media items.
#[derive(Debug, Default, Clone)]
pub struct ItemQuery {
    /// A direct ItemsService state flag was supplied for a capability Linlang
    /// does not persist.  Emby evaluates these nullable state fields rather
    /// than inferring them from an item's DTO type, so any comparison must
    /// return no rows instead of silently ignoring the query parameter.
    pub force_empty: bool,
    pub library_id: Option<i64>,
    /// Restrict results to a user-visible set of media libraries. `Some([])`
    /// deliberately means no results rather than no restriction.
    pub library_ids: Option<Vec<i64>>,
    pub parent_id: Option<i64>,
    pub collection_id: Option<i64>,
    pub series_id: Option<i64>,
    pub season_id: Option<i64>,
    pub parent_index_number: Option<i32>,
    pub item_type: Option<String>,
    /// 多类型过滤（优先于 item_type）
    pub item_types: Option<Vec<String>>,
    /// 排除的类型
    pub exclude_item_types: Option<Vec<String>>,
    pub name_contains: Option<String>,
    pub name_starts_with: Option<String>,
    pub name_starts_with_or_greater: Option<String>,
    pub name_less_than: Option<String>,
    /// 启用中文拼音全拼、首字母及简繁混搜（查询 `search_text` GIN 索引）
    pub enable_chinese_search: bool,
    /// 启用中文拼音排序及 A–Z 首字母前缀筛选（使用 `pinyin_sort_name`）
    pub enable_pinyin_sort: bool,
    pub production_year: Option<i32>,
    /// Emby's `Years` query accepts a comma-separated OR list. Keep this
    /// distinct from the single-year internal queries used by recommendations.
    pub production_years: Option<Vec<i32>>,
    pub min_community_rating: Option<f32>,
    pub official_ratings: Option<Vec<String>>,
    /// Parsed `AnyProviderIdEquals` values. Each pair is an OR alternative;
    /// a malformed request is represented by `Some(vec![])` and matches no
    /// media item, as Emby does.
    pub any_provider_id_equals: Option<Vec<(String, String)>>,
    /// Provider-key presence requirements from `HasTmdbId`, `HasTvdbId`, and
    /// `HasImdbId`. Requirements combine with AND semantics.
    pub provider_id_presence: Vec<(String, bool)>,
    pub has_overview: Option<bool>,
    pub issue_filter: Option<crate::repo::scrape_tracking::MetadataIssue>,
    pub has_official_rating: Option<bool>,
    /// `HasParentalRating` considers an episode or season's inherited series
    /// rating when its direct OfficialRating is absent.
    pub has_parental_rating: Option<bool>,
    /// `IsSpecialSeason` is an index-presence filter: Emby matches index zero
    /// and excludes items without an IndexNumber from both true and false.
    pub is_special_season: Option<bool>,
    /// `IsUnaired` only considers items with a PremiereDate. A missing date is
    /// excluded from both true and false results.
    pub is_unaired: Option<bool>,
    /// User-policy limit applied to browse queries. `None` means unrestricted;
    /// Emby treats a negative value as denying every list item.
    pub parental_rating_limit: Option<i32>,
    pub is_folder: Option<bool>,
    /// Emby's `IsHD` query is a width-based video filter. Items without a
    /// probed width are excluded from both true and false values.
    pub is_hd: Option<bool>,
    pub is_4k: Option<bool>,
    pub video_codecs: Option<Vec<String>>,
    pub audio_codecs: Option<Vec<String>>,
    pub subtitle_codecs: Option<Vec<String>>,
    pub containers: Option<Vec<String>>,
    /// `LockData` lives in the persisted Emby-compatible metadata JSON; an
    /// absent value has the same behavior as an explicit false.
    pub is_locked: Option<bool>,
    /// Restrict video items by whether their persisted media probe contains a
    /// subtitle stream. This mirrors the ItemsService `HasSubtitles` query
    /// parameter without requiring media files to be reopened during browse.
    pub has_subtitles: Option<bool>,
    pub is_played: Option<bool>,
    pub is_favorite: Option<bool>,
    pub is_resumable: Option<bool>,
    pub user_id: Option<Uuid>,
    pub person_ids: Option<Vec<String>>,
    pub person_names: Option<Vec<String>>,
    pub person_types: Option<Vec<String>>,
    pub genres: Option<Vec<String>>,
    pub studios: Option<Vec<String>>,
    /// Explicit API tag filters. Emby compares tags without regard to case.
    pub tags: Option<Vec<String>>,
    pub exclude_tags: Option<Vec<String>>,
    /// User-policy tag visibility. An exclusive policy hides matching tags;
    /// an inclusive policy only permits matching tags.
    pub policy_blocked_tags: Option<Vec<String>>,
    pub policy_tag_blocking_mode_inclusive: bool,
    /// Restrict items to those premiering on or after this instant.
    pub min_premiere_date: Option<chrono::DateTime<chrono::Utc>>,
    /// Restrict items to those premiering on or before this instant.
    pub max_premiere_date: Option<chrono::DateTime<chrono::Utc>>,
    pub ids: Option<Vec<i64>>,
    /// Explicit item IDs to omit after every other media scope has been
    /// applied. `None` and `Some(vec![])` both mean no exclusions.
    pub exclude_ids: Option<Vec<i64>>,
    /// Collapse physical playback versions into one client-visible row. Movies
    /// and episodes group by their canonical metadata entity.
    pub collapse_media_versions: bool,
    pub sort_by: Option<String>,
    pub sort_order: Option<String>,
    pub start_index: i64,
    pub limit: Option<i64>,
    /// Avoid the separate aggregate query when the API caller does not need
    /// `TotalRecordCount`. This is significant for broad 500k-item browses.
    pub skip_total_count: bool,
    /// Dynamic virtual smart library rule filters, pinning, deterministic
    /// random pool sampling, and per-user taste ranking.
    pub virtual_rule: Option<VirtualLibraryQuery>,
}

/// Result of a paginated query.
#[derive(Debug)]
pub struct PagedResult<T> {
    pub items: Vec<T>,
    pub total_count: i64,
}

/// Canonicalize an Emby item type name case-insensitively so SQL literal
/// predicates (`'Movie'`, `'Series'`) keep hitting partial indexes even when
/// clients pass lowercase values like `IncludeItemTypes=movie`.
pub fn canonical_item_type(raw: &str) -> String {
    let trimmed = raw.trim();
    match trimmed.to_ascii_lowercase().as_str() {
        "movie" => "Movie".into(),
        "series" => "Series".into(),
        "season" => "Season".into(),
        "episode" => "Episode".into(),
        "video" => "Video".into(),
        "trailer" => "Trailer".into(),
        "boxset" => "BoxSet".into(),
        "playlist" => "Playlist".into(),
        "person" => "Person".into(),
        "musicalbum" => "MusicAlbum".into(),
        "musicartist" => "MusicArtist".into(),
        "audio" => "Audio".into(),
        "folder" => "Folder".into(),
        "collectionfolder" => "CollectionFolder".into(),
        _ => trimmed.to_string(),
    }
}

fn expand_container_aliases(containers: &[String]) -> Vec<String> {
    let mut expanded = Vec::with_capacity(containers.len() * 2);
    let mut push_unique = |token: &str| {
        if !token.is_empty() && !expanded.iter().any(|existing| existing == token) {
            expanded.push(token.to_string());
        }
    };
    for raw in containers {
        for part in raw.split(',') {
            let token = part.trim().to_ascii_lowercase();
            if token.is_empty() {
                continue;
            }
            push_unique(&token);
            match token.as_str() {
                "mkv" => push_unique("matroska"),
                "matroska" => push_unique("mkv"),
                "mp4" => {
                    push_unique("m4v");
                    push_unique("mov");
                }
                "m4v" => push_unique("mp4"),
                "ts" | "m2ts" => push_unique("mpegts"),
                "mpegts" => push_unique("ts"),
                "ogv" => push_unique("ogg"),
                _ => {}
            }
        }
    }
    expanded
}

enum ItemQueryExecution {
    Rows(PagedResult<MediaItemRow>),
    Targets(Vec<(i64, i64)>),
}

pub async fn query_items(pool: &PgPool, q: &ItemQuery) -> AppResult<PagedResult<MediaItemRow>> {
    match execute_item_query(pool, q, false).await? {
        ItemQueryExecution::Rows(result) => Ok(result),
        ItemQueryExecution::Targets(_) => unreachable!("full query returns rows"),
    }
}

/// Evaluate `ItemQuery` (including any virtual library rules, deterministic
/// sampling, pinning, and `max_pool_items` cap) returning only matching
/// `(entity_id, primary_version_id)` pairs without projecting wide JSONB columns.
pub async fn query_matching_targets(pool: &PgPool, q: &ItemQuery) -> AppResult<Vec<(i64, i64)>> {
    if q.force_empty {
        return Ok(Vec::new());
    }
    match execute_item_query(pool, q, true).await? {
        ItemQueryExecution::Targets(targets) => Ok(targets),
        ItemQueryExecution::Rows(_) => unreachable!("targets query returns id pairs"),
    }
}

#[expect(
    clippy::cognitive_complexity,
    reason = "subproject-3: split item query filters and pagination"
)]
async fn execute_item_query(
    pool: &PgPool,
    q: &ItemQuery,
    targets_only: bool,
) -> AppResult<ItemQueryExecution> {
    let mut normalized_query = q.clone();
    if let Some(ref mut item_type) = normalized_query.item_type {
        *item_type = canonical_item_type(item_type);
    }
    if let Some(ref mut item_types) = normalized_query.item_types {
        for item_type in item_types.iter_mut() {
            *item_type = canonical_item_type(item_type);
        }
    }
    if let Some(ref mut exclude_types) = normalized_query.exclude_item_types {
        for item_type in exclude_types.iter_mut() {
            *item_type = canonical_item_type(item_type);
        }
    }
    let q = &normalized_query;

    // User browsing exposes one item per canonical playback group. Different
    // paths identified as the same movie or episode are selectable versions.
    let collapse_media_versions = q.collapse_media_versions;
    let collapse_hierarchy_versions = q
        .item_type
        .as_deref()
        .is_some_and(|item_type| matches!(item_type, "Series" | "Season"))
        || q.item_types.as_ref().is_some_and(|item_types| {
            item_types
                .iter()
                .any(|item_type| matches!(item_type.as_str(), "Series" | "Season"))
        });
    let collapse_collection_members = q.collection_id.is_some();
    let has_virtual_rule = q.virtual_rule.is_some();
    let use_virtual_pool_cte = q.virtual_rule.as_ref().is_some_and(|vr| {
        !vr.pinned_item_ids.is_empty()
            || vr.deterministic_random_seed.is_some()
            || vr.max_pool_items.is_some()
            || vr.taste_profile.is_some()
    });
    let collapse_version_groups = collapse_media_versions
        || collapse_hierarchy_versions
        || collapse_collection_members
        || has_virtual_rule;
    let sort_spec = SortSpec::parse(q.sort_by.as_deref(), q.sort_order.as_deref());
    let entity_fast_path = can_use_entity_primary_version_fast_path(q, collapse_media_versions);
    let catalog_only = item_query_is_catalog_only(q);
    let name_patterns: Option<Vec<_>> = q.name_contains.as_deref().map(|term| {
        search_patterns(term, q.enable_chinese_search, escaped_substring_pattern).collect()
    });
    let effective_limit = effective_item_query_limit(q);
    let use_window_total_count = should_use_window_total_count(q, effective_limit);
    let page_before_projection = entity_fast_path
        || collapse_version_groups
        || (use_window_total_count && !use_virtual_pool_cte);
    let sort_user_id = (sort_spec.needs_user_data() && !entity_fast_path)
        .then_some(q.user_id)
        .flatten();
    let collection_join = if q.collection_id.is_some() {
        " JOIN collection_items member ON member.data_key = media_items.user_data_key"
    } else {
        ""
    };
    let sql_terms =
        if q.collection_id.is_some() && q.sort_by.as_deref().is_none_or(|v| v.trim().is_empty()) {
            vec![
                SqlSortTerm::column("member.sort_order", SortDirection::Ascending),
                SqlSortTerm::column("member.added_at", SortDirection::Ascending),
            ]
        } else {
            sort_spec.sql_terms(
                entity_fast_path,
                sort_user_id.is_some(),
                q.enable_pinyin_sort,
            )
        };
    let projected_sort_cols = sql_terms
        .iter()
        .enumerate()
        .map(|(index, term)| {
            if term.is_random {
                format!(", RANDOM() AS {}", SqlSortTerm::alias(index))
            } else {
                format!(", {} AS {}", term.expr, SqlSortTerm::alias(index))
            }
        })
        .collect::<String>();
    let version_group = if q.collection_id.is_some() {
        "member.data_key"
    } else if collapse_media_versions || has_virtual_rule {
        "CASE WHEN media_items.type IN ('Movie', 'Episode') THEN media_items.id WHEN media_items.type IN ('Series', 'Season') AND version.is_synthetic THEN media_items.id ELSE version.id END"
    } else {
        "CASE WHEN media_items.type IN ('Series', 'Season') AND version.is_synthetic THEN media_items.id ELSE version.id END"
    };

    macro_rules! push_filter {
        ($qb:expr) => {
            if q.force_empty {
                $qb.push(" AND FALSE");
            }
            if let Some(v) = q.library_id {
                $qb.push(" AND media_items.library_id = ").push_bind(v);
            }
            if let Some(ref ids) = q.library_ids {
                if ids.is_empty() {
                    $qb.push(" AND FALSE");
                } else {
                    $qb.push(" AND media_items.library_id = ANY(")
                        .push_bind(ids.clone())
                        .push(")");
                }
            }
            if let Some(id) = q.collection_id {
                $qb.push(" AND member.collection_id = ").push_bind(id);
            }
            if let Some(v) = q.parent_id {
                $qb.push(" AND media_items.parent_id = ").push_bind(v);
            }
            if let Some(v) = q.season_id {
                $qb.push(" AND (media_items.season_id = ")
                    .push_bind(v)
                    .push(" OR media_items.parent_id = ")
                    .push_bind(v)
                    .push(")");
            }
            if let Some(ref ids) = q.ids {
                if !ids.is_empty() {
                    $qb.push(" AND version.id = ANY(").push_bind(ids.clone()).push(")");
                }
            }
            if let Some(ref ids) = q.exclude_ids {
                if !ids.is_empty() {
                    if collapse_version_groups {
                        $qb.push(
                            " AND media_items.id NOT IN (SELECT ex.entity_id FROM media_versions ex WHERE ex.id = ANY(",
                        )
                        .push_bind(ids.clone())
                        .push("))");
                    } else {
                        $qb.push(" AND version.id != ALL(")
                            .push_bind(ids.clone())
                            .push(")");
                    }
                }
            }
            if let Some(v) = q.series_id {
                $qb.push(" AND media_items.series_id = ").push_bind(v);
            }
            if let Some(v) = q.parent_index_number {
                $qb.push(" AND media_items.parent_index_number = ").push_bind(v);
            }
            // 多类型过滤优先。对 Movie/Series 顶层目录查询输出字面量谓词，
            // 让 PostgreSQL 规划器静态证明可命中紧凑部分索引（跳过 14 万集）。
            // 注意不要同时输出 `type IN ('Movie','Series')` 和 `type = 'Movie'`，
            // 否则 PG 会把两个相关条件的选择度相乘导致行数低估而退化为全排序。
            if let Some(ref types) = q.item_types {
                if !types.is_empty() {
                    if types.len() == 1 {
                        match types[0].as_str() {
                            "Movie" => {
                                $qb.push(" AND media_items.type = 'Movie'");
                            }
                            "Series" => {
                                $qb.push(" AND media_items.type = 'Series'");
                            }
                            _ => {
                                $qb.push(" AND media_items.type = ")
                                    .push_bind(types[0].clone());
                            }
                        }
                    } else if catalog_only
                        && types.iter().any(|t| t == "Movie")
                        && types.iter().any(|t| t == "Series")
                    {
                        $qb.push(" AND media_items.type IN ('Movie', 'Series')");
                    } else if catalog_only && types.iter().all(|t| t == "Movie") {
                        $qb.push(" AND media_items.type = 'Movie'");
                    } else if catalog_only && types.iter().all(|t| t == "Series") {
                        $qb.push(" AND media_items.type = 'Series'");
                    } else {
                        $qb.push(" AND media_items.type = ANY(")
                            .push_bind(types.clone())
                            .push(")");
                    }
                }
            } else if let Some(ref v) = q.item_type {
                match v.as_str() {
                    "Movie" => {
                        $qb.push(" AND media_items.type = 'Movie'");
                    }
                    "Series" => {
                        $qb.push(" AND media_items.type = 'Series'");
                    }
                    _ => {
                        $qb.push(" AND media_items.type = ").push_bind(v.clone());
                    }
                }
            }
            // 排除类型
            if let Some(ref types) = q.exclude_item_types {
                if !types.is_empty() {
                    $qb.push(" AND media_items.type != ALL(")
                        .push_bind(types.clone())
                        .push(")");
                }
            }
            if let Some(patterns) = &name_patterns {
                push_item_search_filter(&mut $qb, patterns, entity_fast_path, catalog_only);
            }
            let effective_sort_key_sql = if q.enable_pinyin_sort {
                "COALESCE(NULLIF(media_items.pinyin_sort_name, ''), LOWER(COALESCE(NULLIF(BTRIM(media_items.sort_name), ''), media_items.name)))"
            } else {
                "LOWER(COALESCE(NULLIF(BTRIM(media_items.sort_name), ''), media_items.name))"
            };
            if let Some(ref prefix) = q.name_starts_with {
                if q.enable_pinyin_sort && prefix.trim() == "#" {
                    $qb.push(" AND LEFT(")
                        .push(effective_sort_key_sql)
                        .push(", 1) !~ '^[a-z]$'");
                } else {
                    let pattern = format!("{}%", crate::repo::escape_like(&prefix.to_lowercase()));
                    $qb.push(" AND (LOWER(media_items.name) LIKE ")
                        .push_bind(pattern.clone())
                        .push(" ESCAPE '\\' OR LOWER(COALESCE(media_items.sort_name, '')) LIKE ")
                        .push_bind(pattern)
                        .push(" ESCAPE '\\'");
                    if q.enable_pinyin_sort && !emby_core::chinese::contains_hanzi(prefix) {
                        let norm_prefix = emby_core::chinese::pinyin_sort_key(prefix, None);
                        if !norm_prefix.is_empty() {
                            let escaped_norm = crate::repo::escape_like(&norm_prefix);
                            $qb.push(" OR ")
                                .push(effective_sort_key_sql)
                                .push(" LIKE ")
                                .push_bind(format!("{escaped_norm}%"))
                                .push(" ESCAPE '\\'");
                        }
                    }
                    $qb.push(")");
                }
            }
            if let Some(ref prefix) = q.name_starts_with_or_greater {
                let bound = if q.enable_pinyin_sort {
                    let key = emby_core::chinese::pinyin_sort_key(prefix, None);
                    if key.is_empty() {
                        prefix.to_lowercase()
                    } else {
                        key
                    }
                } else {
                    prefix.to_lowercase()
                };
                $qb.push(" AND ")
                    .push(effective_sort_key_sql)
                    .push(" >= ")
                    .push_bind(bound);
            }
            if let Some(ref bound) = q.name_less_than {
                let bound = if q.enable_pinyin_sort {
                    let key = emby_core::chinese::pinyin_sort_key(bound, None);
                    if key.is_empty() {
                        bound.to_lowercase()
                    } else {
                        key
                    }
                } else {
                    bound.to_lowercase()
                };
                $qb.push(" AND ")
                    .push(effective_sort_key_sql)
                    .push(" < ")
                    .push_bind(bound);
            }
            if let Some(min_rating) = q.min_community_rating {
                $qb.push(" AND media_items.community_rating >= ")
                    .push_bind(min_rating);
            }
            if let Some(ref ratings) = q.official_ratings {
                if !ratings.is_empty() {
                    let lowered = ratings
                        .iter()
                        .map(|rating| rating.to_lowercase())
                        .collect::<Vec<_>>();
                    $qb.push(" AND LOWER(COALESCE(")
                        .push(inherited_official_rating_sql("media_items"))
                        .push(", '')) = ANY(")
                        .push_bind(lowered)
                        .push(")");
                }
            }
            if let Some(v) = q.production_year {
                $qb.push(" AND media_items.production_year = ").push_bind(v);
            }
            if let Some(ref years) = q.production_years {
                if !years.is_empty() {
                    $qb.push(" AND media_items.production_year = ANY(")
                        .push_bind(years.clone())
                        .push(")");
                }
            }
            if let Some(ref provider_filters) = q.any_provider_id_equals {
                if provider_filters.is_empty() {
                    $qb.push(" AND FALSE");
                } else if provider_filters.iter().all(|(provider, _)| {
                    matches!(
                        provider.to_ascii_lowercase().as_str(),
                        "tmdb" | "tvdb" | "imdb" | "bangumi"
                    )
                }) {
                    // Canonical identity providers are normalized for both
                    // deduplication and indexed filtering.
                    $qb.push(" AND EXISTS (SELECT 1 FROM media_entity_provider_ids AS provider WHERE provider.entity_id = media_items.id AND (");
                    for (index, (provider_name, provider_id)) in provider_filters.iter().enumerate() {
                        if index > 0 {
                            $qb.push(" OR ");
                        }
                        $qb.push("(LOWER(provider.provider) = ")
                            .push_bind(provider_name.to_lowercase())
                            .push(" AND LOWER(provider.external_id) = ")
                            .push_bind(provider_id.to_lowercase())
                            .push(")");
                    }
                    $qb.push("))");
                } else {
                    // Keep the API's arbitrary-provider behavior intact.
                    // These values are intentionally not identity keys and
                    // therefore do not belong in media_entity_provider_ids.
                    $qb.push(
                        " AND EXISTS (SELECT 1 FROM jsonb_each_text(CASE WHEN jsonb_typeof(COALESCE(media_items.provider_ids, '{}'::jsonb)) = 'object' THEN COALESCE(media_items.provider_ids, '{}'::jsonb) ELSE '{}'::jsonb END) AS provider(key, value) WHERE ",
                    );
                    for (index, (provider_name, provider_id)) in provider_filters.iter().enumerate() {
                        if index > 0 {
                            $qb.push(" OR ");
                        }
                        $qb.push("(LOWER(provider.key) = ")
                            .push_bind(provider_name.to_lowercase())
                            .push(" AND LOWER(provider.value) = ")
                            .push_bind(provider_id.to_lowercase())
                            .push(")");
                    }
                    $qb.push(")");
                }
            }
            for (provider_name, expected_present) in &q.provider_id_presence {
                $qb.push(
                    " AND (EXISTS (SELECT 1 FROM media_entity_provider_ids AS provider WHERE provider.entity_id = media_items.id AND LOWER(provider.provider) = ",
                )
                .push_bind(provider_name.to_lowercase())
                .push(" AND BTRIM(provider.external_id) <> '')) = ")
                .push_bind(*expected_present);
            }
            if let Some(issue) = q.issue_filter {
                $qb.push(issue.predicate());
            }
            if let Some(expected) = q.has_overview {
                $qb.push(" AND (COALESCE(BTRIM(media_items.overview), '') <> '') = ")
                    .push_bind(expected);
            }
            if let Some(expected) = q.has_official_rating {
                $qb.push(" AND (COALESCE(BTRIM(media_items.official_rating), '') <> '') = ")
                    .push_bind(expected);
            }
            if let Some(expected) = q.has_parental_rating {
                $qb.push(" AND ((")
                    .push(inherited_official_rating_sql("media_items"))
                    .push(") IS NOT NULL) = ")
                    .push_bind(expected);
            }
            if let Some(expected) = q.is_special_season {
                $qb.push(" AND media_items.index_number IS NOT NULL AND (media_items.index_number = 0) = ")
                    .push_bind(expected);
            }
            if let Some(expected) = q.is_unaired {
                $qb.push(" AND media_items.premiere_date IS NOT NULL AND (media_items.premiere_date > NOW()) = ")
                    .push_bind(expected);
            }
            push_parental_rating_filter(&mut $qb, "media_items", q.parental_rating_limit);
            if let Some(v) = q.min_premiere_date {
                $qb.push(" AND media_items.premiere_date >= ").push_bind(v);
            }
            if let Some(v) = q.max_premiere_date {
                $qb.push(" AND media_items.premiere_date <= ").push_bind(v);
            }
            if let Some(v) = q.is_folder {
                $qb.push(" AND media_items.is_folder = ").push_bind(v);
            }
            if let Some(v) = q.is_hd {
                $qb.push(" AND version.width IS NOT NULL AND (version.width >= 1280) = ")
                    .push_bind(v);
            }
            if let Some(v) = q.is_4k {
                $qb.push(" AND version.width IS NOT NULL AND (version.width >= 3800) = ")
                    .push_bind(v);
            }
            if let Some(ref codecs) = q.video_codecs {
                if !codecs.is_empty() {
                    let lowered = codecs.iter().map(|c| c.to_lowercase()).collect::<Vec<_>>();
                    $qb.push(" AND LOWER(COALESCE(version.video_codec, '')) = ANY(")
                        .push_bind(lowered)
                        .push(")");
                }
            }
            if let Some(ref codecs) = q.audio_codecs {
                if !codecs.is_empty() {
                    let lowered = codecs.iter().map(|c| c.to_lowercase()).collect::<Vec<_>>();
                    $qb.push(
                        " AND (LOWER(COALESCE(version.audio_codec, '')) = ANY(",
                    )
                    .push_bind(lowered.clone())
                    .push(
                        ") OR EXISTS (SELECT 1 FROM jsonb_array_elements(CASE WHEN jsonb_typeof(version.media_streams) = 'array' THEN version.media_streams ELSE '[]'::jsonb END) AS stream(value) WHERE LOWER(COALESCE(stream.value->>'Type', stream.value->>'StreamType', '')) = 'audio' AND LOWER(COALESCE(stream.value->>'Codec', '')) = ANY(",
                    )
                    .push_bind(lowered)
                    .push(")))");
                }
            }
            if let Some(ref codecs) = q.subtitle_codecs {
                if !codecs.is_empty() {
                    let lowered = codecs.iter().map(|c| c.to_lowercase()).collect::<Vec<_>>();
                    $qb.push(
                        " AND EXISTS (SELECT 1 FROM jsonb_array_elements(CASE WHEN jsonb_typeof(version.media_streams) = 'array' THEN version.media_streams ELSE '[]'::jsonb END) AS stream(value) WHERE LOWER(COALESCE(stream.value->>'Type', stream.value->>'StreamType', '')) = 'subtitle' AND LOWER(COALESCE(stream.value->>'Codec', '')) = ANY(",
                    )
                    .push_bind(lowered)
                    .push("))");
                }
            }
            if let Some(ref containers) = q.containers {
                let expanded = expand_container_aliases(containers);
                if !expanded.is_empty() {
                    $qb.push(" AND string_to_array(LOWER(COALESCE(version.container, '')), ',') && ")
                        .push_bind(expanded);
                }
            }
            if let Some(v) = q.is_locked {
                $qb.push(" AND media_items.is_locked = ").push_bind(v);
            }
            if let Some(v) = q.has_subtitles {
                if v {
                    $qb.push(" AND version.has_subtitles = TRUE");
                } else {
                    $qb.push(" AND version.has_subtitles = FALSE");
                }
            }
            let has_person_ids = q
                .person_ids
                .as_ref()
                .map(|ids| !ids.is_empty())
                .unwrap_or(false);
            let has_person_names = q
                .person_names
                .as_ref()
                .map(|names| !names.is_empty())
                .unwrap_or(false);
            let has_person_types = q
                .person_types
                .as_ref()
                .map(|types| !types.is_empty())
                .unwrap_or(false);
            if has_person_ids || has_person_names {
                let can_include_series = item_query_can_include_series(q);
                let lowered_names = q.person_names.as_ref().map(|names| {
                    names
                        .iter()
                        .map(|n| n.to_lowercase())
                        .collect::<Vec<String>>()
                });
                macro_rules! push_person_credit_filters {
                    ($alias:literal) => {
                        let mut needs_or = false;
                        if let Some(ref ids) = q.person_ids
                            && !ids.is_empty()
                        {
                            $qb.push(concat!($alias, ".identity_key = ANY("))
                                .push_bind(ids.clone())
                                .push(")");
                            needs_or = true;
                        }
                        if let Some(ref names) = lowered_names
                            && !names.is_empty()
                        {
                            if needs_or {
                                $qb.push(" OR ");
                            }
                            $qb.push(concat!("LOWER(", $alias, ".name) = ANY("))
                                .push_bind(names.clone())
                                .push(")");
                        }
                        $qb.push(")");
                        if let Some(v) = q.library_id {
                            $qb.push(concat!(" AND ", $alias, ".library_id = "))
                                .push_bind(v);
                        }
                        if let Some(ref lib_ids) = q.library_ids
                            && !lib_ids.is_empty()
                        {
                            $qb.push(concat!(" AND ", $alias, ".library_id = ANY("))
                                .push_bind(lib_ids.clone())
                                .push(")");
                        }
                        if has_person_types
                            && let Some(ref types) = q.person_types
                        {
                            $qb.push(concat!(" AND ", $alias, ".person_type = ANY("))
                                .push_bind(types.clone())
                                .push(")");
                        }
                    };
                }
                // Use an uncorrelated top-level IN (SELECT ... [UNION SELECT ...])
                // semi-join so PostgreSQL starts from the actor's few credits in
                // `person_credits` rather than scanning every row in `media_entities`.
                $qb.push(" AND media_items.id IN (SELECT person.entity_id FROM person_credits AS person WHERE (");
                push_person_credit_filters!("person");
                if can_include_series {
                    $qb.push(" UNION SELECT series_version.entity_id FROM person_credits AS child_person JOIN media_entities AS child ON child.id = child_person.entity_id JOIN media_versions AS series_version ON series_version.id = child.series_id WHERE child.series_id IS NOT NULL AND (");
                    push_person_credit_filters!("child_person");
                }
                $qb.push(")");
            }
            for (column, alias, values) in [
                ("genres", "g", q.genres.as_deref()),
                ("studios", "s", q.studios.as_deref()),
            ] {
                let Some(values) = values else { continue };
                let lowered: Vec<String> = values
                    .iter()
                    .map(|value| value.trim().to_lowercase())
                    .filter(|value| !value.is_empty())
                    .collect();
                if !lowered.is_empty() {
                    $qb.push(format!(
                        " AND EXISTS (SELECT 1 FROM jsonb_array_elements(\
                         CASE WHEN jsonb_typeof(media_items.{column}) = 'array' \
                         THEN media_items.{column} ELSE '[]'::jsonb END) AS {alias}(value) \
                         WHERE LOWER(BTRIM(CASE WHEN jsonb_typeof({alias}.value) = 'string' \
                         THEN {alias}.value #>> '{{}}' WHEN jsonb_typeof({alias}.value) = 'object' \
                         THEN COALESCE({alias}.value->>'Name', {alias}.value->>'name', '') \
                         ELSE '' END)) = ANY("
                    ))
                    .push_bind(lowered)
                    .push("))");
                }
            }
            if let Some(ref tags) = q.tags {
                for tag in tags {
                    $qb.push(" AND jsonb_typeof(media_items.tags) = 'array' AND media_items.tags <> '[]'::jsonb AND linlang_normalized_text_array(media_items.tags) ? ")
                        .push_bind(tag.to_lowercase());
                }
            }
            if let Some(ref tags) = q.exclude_tags {
                if !tags.is_empty() {
                    $qb.push(" AND NOT (linlang_normalized_text_array(media_items.tags) ?| ")
                        .push_bind(tags.iter().map(|tag| tag.to_lowercase()).collect::<Vec<_>>())
                        .push(")");
                }
            }
            push_normalized_tag_filter(
                &mut $qb,
                "media_items",
                normalize_policy_tags(q.policy_blocked_tags.as_deref()),
                q.policy_tag_blocking_mode_inclusive,
            );
        };
    }

    // User-specific filters. Items without a user_item_data row are in their
    // default state (not played, not favorite), not absent from false filters.
    // For collapsed multi-version Movie/Episode entities, evaluate user state
    // across all sibling versions of the entity so a watched/favorited/resumable
    // primary version never leaks its unplayed secondary version into `=false`
    // queries.
    let has_user_filters = q.user_id.is_some()
        && (q.is_played.is_some() || q.is_favorite.is_some() || q.is_resumable.is_some());
    let can_include_tv_folder = item_query_can_include_tv_folder(q);
    let hierarchy_id_col = if entity_fast_path {
        "media_items.primary_version_id"
    } else {
        "version.id"
    };
    macro_rules! push_user_filters {
        ($qb:expr, $uid:expr) => {
            if let Some(value) = q.is_played {
                push_played_filter(
                    &mut $qb,
                    $uid,
                    value,
                    q,
                    hierarchy_id_col,
                    can_include_tv_folder,
                );
            }
            if let Some(value) = q.is_favorite {
                push_favorite_filter(&mut $qb, $uid, value);
            }
            if let Some(value) = q.is_resumable {
                $qb.push(" AND ");
                if !value {
                    $qb.push("NOT ");
                }
                push_entity_user_exists(
                    &mut $qb,
                    $uid,
                    "user_data.playback_position_ticks > 0 AND user_data.played = FALSE AND user_data.hide_from_resume = FALSE",
                );
            }
        };
    }

    let primary_dir = sort_spec.primary_direction.sql();
    let start_index = q.start_index.max(0);

    if targets_only {
        if let Some(vr) = q.virtual_rule.as_ref().filter(|_| use_virtual_pool_cte) {
            let mut target_qb = QueryBuilder::<Postgres>::new(format!(
                "WITH pool_all AS (\
                 SELECT DISTINCT ON (_version_group) * \
                 FROM (\
                     SELECT media_items.id AS _selected_entity_id, \
                            version.id AS _selected_version_id, \
                            version.run_time_ticks, \
                            {version_group} AS _version_group\
                            {projected_sort_cols}"
            ));
            push_virtual_pool_projections(&mut target_qb, vr);
            target_qb.push(format!(" FROM {MEDIA_ITEM_FROM}{collection_join}"));
            if let Some(uid) = sort_user_id {
                target_qb
                    .push(" LEFT JOIN user_item_data sort_user_data ON sort_user_data.user_id = ")
                    .push_bind(uid)
                    .push(" AND sort_user_data.data_key = media_items.user_data_key");
            }
            target_qb.push(" WHERE 1=1");
            push_filter!(target_qb);
            if has_user_filters && let Some(uid) = q.user_id {
                push_user_filters!(target_qb, uid);
            }
            push_virtual_rule_filter(
                &mut target_qb,
                vr,
                q,
                hierarchy_id_col,
                can_include_tv_folder,
            );
            let pool_order = virtual_pool_order_sql(vr, &sql_terms, "", primary_dir);
            target_qb.push(
                ") AS version_candidates \
                 ORDER BY _version_group, \
                          _v_pin_rank ASC, \
                          _v_pin_pos ASC, \
                          CASE WHEN run_time_ticks IS NULL THEN 1 ELSE 0 END, \
                          _selected_version_id ASC\
                 ), bounded_pool AS (\
                     SELECT * FROM pool_all ORDER BY ",
            );
            target_qb.push(&pool_order);
            if let Some(cap) = vr.max_pool_items {
                target_qb.push(" LIMIT ").push_bind(cap.max(0));
            }
            target_qb.push(") SELECT _selected_entity_id, _selected_version_id FROM bounded_pool");
            let pairs: Vec<(i64, i64)> = target_qb
                .build_query_as()
                .fetch_all(pool)
                .await
                .map_err(AppError::DatabaseError)?;
            return Ok(ItemQueryExecution::Targets(pairs));
        }

        let mut target_qb: QueryBuilder<Postgres> = if entity_fast_path {
            QueryBuilder::new(
                "SELECT media_items.id, media_items.primary_version_id \
                 FROM media_entities media_items \
                 WHERE media_items.primary_version_id IS NOT NULL",
            )
        } else {
            QueryBuilder::new(format!(
                "SELECT DISTINCT media_items.id, COALESCE(media_items.primary_version_id, version.id) \
                 FROM {MEDIA_ITEM_FROM}{collection_join} WHERE 1=1"
            ))
        };
        push_filter!(target_qb);
        if has_user_filters && let Some(uid) = q.user_id {
            push_user_filters!(target_qb, uid);
        }
        if let Some(ref vr) = q.virtual_rule {
            push_virtual_rule_filter(
                &mut target_qb,
                vr,
                q,
                hierarchy_id_col,
                can_include_tv_folder,
            );
        }
        let pairs: Vec<(i64, i64)> = target_qb
            .build_query_as()
            .fetch_all(pool)
            .await
            .map_err(AppError::DatabaseError)?;
        return Ok(ItemQueryExecution::Targets(pairs));
    }

    let window_total_col = if use_window_total_count {
        ", COUNT(*) OVER()::BIGINT AS __linlang_total_count"
    } else {
        ""
    };
    let page_window_total_col = if use_window_total_count {
        ", page.__linlang_total_count"
    } else {
        ""
    };

    // Count-only queries (`limit == Some(0)`) skip constructing and executing
    // the full data-fetch CTE and wide JSONB projection altogether.
    let (rows, window_total_count) = if effective_limit == Some(0) {
        if q.skip_total_count {
            return Ok(ItemQueryExecution::Rows(PagedResult {
                items: Vec::new(),
                total_count: 0,
            }));
        }
        (Vec::new(), None)
    } else {
        let mut select_qb: QueryBuilder<Postgres> =
            if let Some(vr) = q.virtual_rule.as_ref().filter(|_| use_virtual_pool_cte) {
                let mut qb = QueryBuilder::new(format!(
                    "WITH pool_all AS (\
                     SELECT DISTINCT ON (_version_group) * \
                     FROM (\
                         SELECT version.id AS _selected_version_id, \
                                version.run_time_ticks, \
                                {version_group} AS _version_group\
                                {projected_sort_cols}"
                ));
                push_virtual_pool_projections(&mut qb, vr);
                qb.push(format!(" FROM {MEDIA_ITEM_FROM}{collection_join}"));
                qb
            } else if entity_fast_path {
                QueryBuilder::new(format!(
                    "WITH page AS (\
                     SELECT media_items.id AS _selected_entity_id, \
                            media_items.primary_version_id AS _selected_version_id\
                            {projected_sort_cols}{window_total_col} \
                     FROM media_entities media_items \
                     WHERE media_items.primary_version_id IS NOT NULL"
                ))
            } else if collapse_version_groups {
                QueryBuilder::new(format!(
                    "WITH page AS (\
                     SELECT *{window_total_col} FROM (\
                         SELECT DISTINCT ON (_version_group) * \
                         FROM (\
                             SELECT version.id AS _selected_version_id, \
                                    version.run_time_ticks, \
                                    {version_group} AS _version_group\
                                    {projected_sort_cols} \
                             FROM {MEDIA_ITEM_FROM}{collection_join}"
                ))
            } else if page_before_projection {
                // Narrow uncollapsed windowed search CTE: compute COUNT(*) OVER()
                // and slice OFFSET/LIMIT on IDs + sort keys before fetching wide
                // SELECT_COLS JSONB columns for only the returned page.
                QueryBuilder::new(format!(
                    "WITH page AS (\
                     SELECT version.id AS _selected_version_id\
                            {projected_sort_cols}{window_total_col} \
                     FROM {MEDIA_ITEM_FROM}{collection_join}"
                ))
            } else {
                QueryBuilder::new(format!(
                    "SELECT {SELECT_COLS}{window_total_col} FROM {MEDIA_ITEM_FROM}{collection_join}"
                ))
            };
        if !entity_fast_path {
            if let Some(uid) = sort_user_id {
                select_qb
                    .push(" LEFT JOIN user_item_data sort_user_data ON sort_user_data.user_id = ")
                    .push_bind(uid)
                    .push(" AND sort_user_data.data_key = media_items.user_data_key");
            }
            select_qb.push(" WHERE 1=1");
        }
        push_filter!(select_qb);
        if has_user_filters && let Some(uid) = q.user_id {
            push_user_filters!(select_qb, uid);
        }
        if let Some(ref vr) = q.virtual_rule {
            push_virtual_rule_filter(
                &mut select_qb,
                vr,
                q,
                hierarchy_id_col,
                can_include_tv_folder,
            );
        }

        if let Some(vr) = q.virtual_rule.as_ref().filter(|_| use_virtual_pool_cte) {
            let pool_order = virtual_pool_order_sql(vr, &sql_terms, "", primary_dir);
            let final_order = if vr.has_explicit_client_sort {
                projected_sort_order_parts(&sql_terms, "", "_selected_version_id", primary_dir)
                    .join(", ")
            } else {
                pool_order.clone()
            };
            let outer_final_order = if vr.has_explicit_client_sort {
                projected_sort_order_parts(&sql_terms, "page.", "_selected_version_id", primary_dir)
                    .join(", ")
            } else {
                virtual_pool_order_sql(vr, &sql_terms, "page.", primary_dir)
            };
            select_qb.push(
                ") AS version_candidates \
                 ORDER BY _version_group, \
                          _v_pin_rank ASC, \
                          _v_pin_pos ASC, \
                          CASE WHEN run_time_ticks IS NULL THEN 1 ELSE 0 END, \
                          _selected_version_id ASC\
                 ), bounded_pool AS (\
                     SELECT * FROM pool_all ORDER BY ",
            );
            select_qb.push(&pool_order);
            if let Some(cap) = vr.max_pool_items {
                select_qb.push(" LIMIT ").push_bind(cap.max(0));
            }
            select_qb.push(format!(
                "), page AS (SELECT *{window_total_col} FROM bounded_pool ORDER BY "
            ));
            select_qb.push(&final_order);
            select_qb.push(" OFFSET ").push_bind(start_index);
            if let Some(limit) = effective_limit {
                select_qb.push(" LIMIT ").push_bind(limit);
            }
            select_qb.push(format!(
                ") SELECT {SELECT_COLS}{page_window_total_col} \
                   FROM page \
                   JOIN media_versions version ON version.id = page._selected_version_id \
                   JOIN media_entities media_items ON media_items.id = version.entity_id \
                   ORDER BY {outer_final_order}"
            ));
        } else {
            if collapse_version_groups && !entity_fast_path {
                // PostgreSQL requires the DISTINCT ON key to lead the inner ordering.
                // Prefer the version that has a known duration, so browse responses
                // retain technical metadata when another variant is not probed yet.
                // The outer query below applies the caller's intended browse order.
                select_qb.push(
                    ") AS version_candidates \
                     ORDER BY _version_group, \
                              CASE WHEN run_time_ticks IS NULL THEN 1 ELSE 0 END, \
                              _selected_version_id ASC\
                     ) AS version_groups",
                );
            }

            let use_projected_sort_aliases = collapse_version_groups && !entity_fast_path;
            let stable_id_col = if entity_fast_path {
                "media_items.id"
            } else if collapse_version_groups {
                "_selected_version_id"
            } else {
                "version.id"
            };
            let page_stable_id_col = if entity_fast_path {
                "page._selected_entity_id"
            } else {
                "page._selected_version_id"
            };

            let mut inner_order_parts = Vec::with_capacity(sql_terms.len() + 1);
            for (index, term) in sql_terms.iter().enumerate() {
                if term.is_random {
                    if entity_fast_path || page_before_projection || collapse_version_groups {
                        inner_order_parts.push(format!("{} ASC", SqlSortTerm::alias(index)));
                    } else {
                        inner_order_parts.push("RANDOM()".to_string());
                    }
                } else {
                    let expr = if use_projected_sort_aliases
                        || (entity_fast_path && !term.is_plain_column)
                    {
                        SqlSortTerm::alias(index)
                    } else {
                        term.expr.clone()
                    };
                    inner_order_parts.push(format!("{expr} {} NULLS LAST", term.direction.sql()));
                }
            }
            inner_order_parts.push(format!("{stable_id_col} {primary_dir}"));
            select_qb.push(" ORDER BY ");
            select_qb.push(inner_order_parts.join(", "));
            select_qb.push(" OFFSET ").push_bind(start_index);
            if let Some(limit) = effective_limit {
                select_qb.push(" LIMIT ").push_bind(limit);
            }

            if page_before_projection {
                // Only now fetch the wide API projection (including JSON metadata and
                // parent public-id lookups) for the versions on this page.  Reapply
                // the identical page ordering after the join so the public response
                // preserves the established item sequence.
                let entity_join = if entity_fast_path {
                    "JOIN media_entities media_items ON media_items.id = page._selected_entity_id"
                } else {
                    "JOIN media_entities media_items ON media_items.id = version.entity_id"
                };
                select_qb.push(format!(
                    ") SELECT {SELECT_COLS}{page_window_total_col} \
                       FROM page \
                       JOIN media_versions version ON version.id = page._selected_version_id \
                       {entity_join}"
                ));
                let mut outer_order_parts = Vec::with_capacity(sql_terms.len() + 1);
                for (index, term) in sql_terms.iter().enumerate() {
                    if term.is_random {
                        outer_order_parts.push(format!("page.{} ASC", SqlSortTerm::alias(index)));
                        continue;
                    }
                    outer_order_parts.push(format!(
                        "page.{} {} NULLS LAST",
                        SqlSortTerm::alias(index),
                        term.direction.sql()
                    ));
                }
                outer_order_parts.push(format!("{page_stable_id_col} {primary_dir}"));
                select_qb.push(" ORDER BY ");
                select_qb.push(outer_order_parts.join(", "));
            }
        }

        if use_window_total_count {
            let rows_with_count = select_qb
                .build_query_as::<MediaItemRowWithCount>()
                .fetch_all(pool)
                .await
                .map_err(AppError::DatabaseError)?;
            let total = rows_with_count.first().map(|entry| entry.total_count);
            let rows = rows_with_count.into_iter().map(|entry| entry.row).collect();
            (rows, total)
        } else {
            let rows = select_qb
                .build_query_as::<MediaItemRow>()
                .fetch_all(pool)
                .await
                .map_err(AppError::DatabaseError)?;
            (rows, None)
        }
    };

    let mut total_count = if q.skip_total_count {
        0
    } else if let Some(total) = window_total_count {
        total
    } else if use_window_total_count && start_index == 0 {
        // Windowed search on page 0 returned no rows, so no items matched.
        // Paging past the end (`start_index > 0`) still falls back to COUNT(*).
        0
    } else if let Some(derived) = derived_total_from_page(start_index, effective_limit, rows.len())
    {
        derived
    } else {
        let min_expected = start_index.saturating_add(i64::try_from(rows.len()).unwrap_or(0));
        let compact = if let Some(item_type) = compact_library_total_type(q) {
            // A full-library movie/episode browse is the high-volume client
            // path. The scanner and API mutations maintain this grouped total;
            // fall back to a live count if counts have not been populated yet.
            count_compact_library_items(
                pool,
                q.library_id,
                q.library_ids.as_deref(),
                item_type,
                min_expected,
            )
            .await?
        } else {
            None
        };
        if let Some(total) = compact {
            total
        } else {
            let mut count_qb: QueryBuilder<Postgres> = if entity_fast_path {
                QueryBuilder::new(
                    "SELECT COUNT(*) FROM media_entities media_items WHERE media_items.primary_version_id IS NOT NULL",
                )
            } else if collapse_version_groups {
                QueryBuilder::new(format!(
                    "SELECT COUNT(DISTINCT {version_group}) FROM {MEDIA_ITEM_FROM}{collection_join} WHERE 1=1"
                ))
            } else {
                QueryBuilder::new(format!(
                    "SELECT COUNT(*) FROM {MEDIA_ITEM_FROM}{collection_join} WHERE 1=1"
                ))
            };
            push_filter!(count_qb);
            if has_user_filters && let Some(uid) = q.user_id {
                push_user_filters!(count_qb, uid);
            }
            if let Some(ref vr) = q.virtual_rule {
                push_virtual_rule_filter(
                    &mut count_qb,
                    vr,
                    q,
                    hierarchy_id_col,
                    can_include_tv_folder,
                );
            }
            count_qb
                .build_query_scalar()
                .fetch_one(pool)
                .await
                .map_err(AppError::DatabaseError)?
        }
    };
    if let Some(cap) = q.virtual_rule.as_ref().and_then(|vr| vr.max_pool_items) {
        total_count = total_count.min(cap.max(0));
    }

    Ok(ItemQueryExecution::Rows(PagedResult {
        items: rows,
        total_count,
    }))
}

use super::derived_total_from_page;

pub(super) fn item_query_can_include_series(query: &ItemQuery) -> bool {
    if let Some(item_types) = query.item_types.as_deref() {
        return item_types.iter().any(|item_type| item_type == "Series");
    }
    query
        .item_type
        .as_deref()
        .is_none_or(|item_type| item_type == "Series")
}

pub(super) fn item_query_can_include_tv_folder(query: &ItemQuery) -> bool {
    if let Some(item_types) = query.item_types.as_deref() {
        return item_types
            .iter()
            .any(|item_type| matches!(item_type.as_str(), "Series" | "Season"));
    }
    if let Some(item_type) = query.item_type.as_deref() {
        return matches!(item_type, "Series" | "Season");
    }
    if let Some(excluded) = query.exclude_item_types.as_deref()
        && excluded.iter().any(|item_type| item_type == "Series")
        && excluded.iter().any(|item_type| item_type == "Season")
    {
        return false;
    }
    true
}

/// Returns true when the query explicitly restricts results to a non-empty
/// subset of entity-grouped types (Movie/Series/Season/Episode), has no
/// version-level filters, and orders purely by `media_entities` columns.
/// In that case `media_entities.primary_version_id` is a 1:1 representative
/// of each collapsed group, allowing PostgreSQL to satisfy `ORDER BY ... LIMIT`
/// directly from compact `media_entities` indexes before fetching the chosen
/// page's versions by primary key.
pub(super) fn can_use_entity_primary_version_fast_path(
    q: &ItemQuery,
    collapse_media_versions: bool,
) -> bool {
    if !collapse_media_versions {
        return false;
    }
    let sort_spec = SortSpec::parse(q.sort_by.as_deref(), q.sort_order.as_deref());
    if !sort_spec.is_entity_only() {
        return false;
    }
    if q.collection_id.is_some()
        || q.ids.is_some()
        || q.exclude_ids.is_some()
        || q.is_hd.is_some()
        || q.is_4k.is_some()
        || q.video_codecs.is_some()
        || q.audio_codecs.is_some()
        || q.subtitle_codecs.is_some()
        || q.containers.is_some()
        || q.has_subtitles.is_some()
        || q.virtual_rule.is_some()
    {
        return false;
    }

    let is_entity_grouped_type = |t: &str| matches!(t, "Movie" | "Series" | "Season" | "Episode");
    if let Some(types) = q.item_types.as_deref() {
        !types.is_empty() && types.iter().all(|t| is_entity_grouped_type(t))
    } else if let Some(item_type) = q.item_type.as_deref() {
        is_entity_grouped_type(item_type)
    } else {
        false
    }
}

/// Returns true when the query strictly targets top-level catalog items
/// (`Movie` and/or `Series`), enabling PostgreSQL's partial catalog indexes
/// that exclude 140k+ Season/Episode rows.
pub(super) fn item_query_is_catalog_only(q: &ItemQuery) -> bool {
    let is_catalog_type = |t: &str| matches!(t, "Movie" | "Series");
    if let Some(types) = q.item_types.as_deref() {
        !types.is_empty() && types.iter().all(|t| is_catalog_type(t))
    } else if let Some(item_type) = q.item_type.as_deref() {
        is_catalog_type(item_type)
    } else {
        false
    }
}

/// Returns the item type when a query exactly matches the compact per-library
/// count read model. Keep this deliberately narrow: every other ItemQuery
/// filter must use the live aggregate so Emby response counts stay exact.
pub(super) fn compact_library_total_type(q: &ItemQuery) -> Option<&str> {
    let has_library_scope = q.library_id.is_some()
        || q.library_ids
            .as_deref()
            .is_some_and(|library_ids| !library_ids.is_empty());
    let item_type = q.item_type.as_deref()?;
    if !has_library_scope
        || !q.collapse_media_versions
        || q.force_empty
        || q.collection_id.is_some()
        || q.parent_id.is_some()
        || q.series_id.is_some()
        || q.season_id.is_some()
        || q.parent_index_number.is_some()
        || q.item_types.is_some()
        || q.exclude_item_types.is_some()
        || q.name_contains.is_some()
        || q.name_starts_with.is_some()
        || q.name_starts_with_or_greater.is_some()
        || q.name_less_than.is_some()
        || q.production_year.is_some()
        || q.production_years.is_some()
        || q.min_community_rating.is_some()
        || q.official_ratings.is_some()
        || q.any_provider_id_equals.is_some()
        || !q.provider_id_presence.is_empty()
        || q.has_overview.is_some()
        || q.issue_filter.is_some()
        || q.has_official_rating.is_some()
        || q.has_parental_rating.is_some()
        || q.is_special_season.is_some()
        || q.is_unaired.is_some()
        || q.parental_rating_limit.is_some()
        || q.is_folder != Some(false)
        || q.is_hd.is_some()
        || q.is_4k.is_some()
        || q.video_codecs.is_some()
        || q.audio_codecs.is_some()
        || q.subtitle_codecs.is_some()
        || q.containers.is_some()
        || q.is_locked.is_some()
        || q.has_subtitles.is_some()
        || q.is_played.is_some()
        || q.is_favorite.is_some()
        || q.is_resumable.is_some()
        || q.person_ids.is_some()
        || q.person_names.is_some()
        || q.person_types.is_some()
        || q.genres.is_some()
        || q.studios.is_some()
        || q.tags.is_some()
        || q.exclude_tags.is_some()
        || q.policy_blocked_tags.is_some()
        || q.min_premiere_date.is_some()
        || q.max_premiere_date.is_some()
        || q.ids.is_some()
        || q.exclude_ids.is_some()
        || q.virtual_rule.is_some()
    {
        return None;
    }

    matches!(item_type, "Movie" | "Episode").then_some(item_type)
}

async fn count_compact_library_items(
    pool: &PgPool,
    library_id: Option<i64>,
    library_ids: Option<&[i64]>,
    item_type: &str,
    min_expected: i64,
) -> AppResult<Option<i64>> {
    if !super::counts::has_complete_library_item_counts(pool, library_id, library_ids).await? {
        return Ok(None);
    }
    let count: Option<i64> = sqlx::query_scalar(
        r#"SELECT SUM(item_count)::BIGINT
             FROM library_item_counts
            WHERE ($1::bigint IS NULL OR library_id = $1)
              AND ($2::bigint[] IS NULL OR library_id = ANY($2))
              AND item_type = $3"#,
    )
    .bind(library_id)
    .bind(library_ids)
    .bind(item_type)
    .fetch_one(pool)
    .await?;
    Ok(count.filter(|total| *total >= min_expected))
}

#[cfg(test)]
mod unit_tests {
    use super::*;

    #[test]
    fn window_total_count_targets_non_empty_search_queries_only() {
        let mut query = ItemQuery::default();
        assert!(!should_use_window_total_count(&query, Some(30)));

        query.name_contains = Some("   ".into());
        assert!(!should_use_window_total_count(&query, Some(30)));

        query.name_contains = Some("猫".into());
        assert!(should_use_window_total_count(&query, Some(30)));
        assert!(should_use_window_total_count(&query, None));
        assert!(!should_use_window_total_count(&query, Some(0)));

        query.skip_total_count = true;
        assert!(!should_use_window_total_count(&query, Some(30)));
    }

    #[test]
    fn push_item_search_filter_routes_catalog_cjk_unigrams_to_partial_gin() {
        let render = |term: &str, chinese: bool, catalog_only: bool| {
            let patterns: Vec<_> =
                search_patterns(term, chinese, escaped_substring_pattern).collect();
            let mut qb =
                QueryBuilder::<Postgres>::new("SELECT 1 FROM media_entities media_items WHERE 1=1");
            push_item_search_filter(&mut qb, &patterns, true, catalog_only);
            qb.sql().as_str().to_owned()
        };

        let cat_cjk = render("猫", true, true);
        assert!(cat_cjk.contains("search_entity.type IN ('Movie', 'Series')"));
        assert!(cat_cjk.contains(
            "linlang_search_cjk_unigrams(search_entity.search_text) \
             @> linlang_search_cjk_unigrams("
        ));
        assert!(!cat_cjk.contains("linlang_search_bigrams("));

        let cat_trad = render("貓", true, true);
        assert_eq!(cat_trad.matches("linlang_search_cjk_unigrams(").count(), 4);
        assert!(cat_trad.contains(" UNION "));

        let cat_mixed = render("猫.", true, true);
        assert_eq!(cat_mixed.matches("linlang_search_bigrams(").count(), 2);
        assert_eq!(cat_mixed.matches("linlang_search_cjk_unigrams(").count(), 2);

        let cat_bigram = render("蝙蝠侠", true, true);
        assert_eq!(cat_bigram.matches("linlang_search_bigrams(").count(), 2);
        assert!(!cat_bigram.contains("linlang_search_cjk_unigrams("));

        let non_cat_cjk = render("猫", true, false);
        assert!(!non_cat_cjk.contains("linlang_search_cjk_unigrams("));
        assert!(!non_cat_cjk.contains("search_entity"));

        for short_ascii in ["a", "1"] {
            let sql = render(short_ascii, true, true);
            assert!(
                !sql.contains("linlang_search_cjk_unigrams("),
                "{short_ascii}: {sql}"
            );
            assert!(
                !sql.contains("linlang_search_bigrams("),
                "{short_ascii}: {sql}"
            );
            assert!(!sql.contains("search_entity"), "{short_ascii}: {sql}");
        }
    }
}
