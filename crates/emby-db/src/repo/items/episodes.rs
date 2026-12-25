//! Lightweight episode-browse fast path for `/Shows/{id}/Episodes`.
//!
//! Standard show episode browsing (`ItemProjection::ShowBrowse` with typical
//! `Fields=Overview,PrimaryImageAspectRatio`) discards heavy JSONB columns such
//! as `people`, `media_sources`, `media_streams`, `chapters`, `genres`,
//! `studios`, `tags`, `external_urls`, `remote_trailers`, and `locked_fields`.
//! Replacing those columns with `'[]'::jsonb` placeholders in SQL avoids wide
//! TOAST reads on the 9 unreferenced JSONB columns (`people`, `media_streams`,
//! `chapters`, `genres`, `studios`, `tags`, `external_urls`, `remote_trailers`,
//! `locked_fields`) and eliminates network transfer and multi-pass JSON
//! deserialization of all 10 wide columns while keeping `MediaItemRow` decoding
//! and `media_source_run_time_ticks` identical to `SELECT_COLS`.

use emby_core::error::{AppError, AppResult};
use sqlx::{PgPool, Postgres, QueryBuilder};

use super::{
    ItemQuery, PagedResult,
    sort::{SortKey, SortSpec, SqlSortTerm},
};
use crate::models::MediaItemRow;
use crate::repo::{normalize_policy_tags, push_normalized_tag_filter, push_parental_rating_filter};

const MAX_EPISODE_BROWSE_LIMIT: i64 = 100_000;

/// Lightweight [`MediaItemRow`] projection for collapsed episode listings whose
/// requested fields do not expose wide JSONB columns.
///
/// Must stay column-compatible with [`super::SELECT_COLS`] and [`MediaItemRow`].
pub const SELECT_COLS_EPISODE_LITE: &str = r#"
    version.id, version.entity_id, version.presentation_id,
    media_items.guid, media_items.etag,
    media_items.name, media_items.original_title, media_items.sort_name,
    media_items.type as "type",
    media_items.parent_id,
    media_items.series_id,
    media_items.season_id,
    media_items.index_number, media_items.parent_index_number,
    media_items.production_year, media_items.community_rating, media_items.official_rating,
    media_items.date_created, GREATEST(media_items.date_modified, version.date_modified) AS date_modified,
    media_items.premiere_date, media_items.end_date,
    version.run_time_ticks, media_items.is_folder, version.path, media_items.library_id,
    media_items.overview, media_items.tagline,
    version.video_codec, version.audio_codec, version.width, version.height, version.average_frame_rate,
    version.container, version.size,
    CASE
        WHEN jsonb_typeof(version.media_sources) <> 'array' OR jsonb_array_length(version.media_sources) = 0 THEN NULL
        WHEN pg_input_is_valid(NULLIF(BTRIM(version.media_sources->0->>'RunTimeTicks'), ''), 'bigint')
        THEN NULLIF(BTRIM(version.media_sources->0->>'RunTimeTicks'), '')::BIGINT
        WHEN jsonb_array_length(version.media_sources) = 1 THEN NULL
        ELSE (
            SELECT NULLIF(BTRIM(source.value->>'RunTimeTicks'), '')::BIGINT
            FROM jsonb_array_elements(version.media_sources) AS source(value)
            WHERE pg_input_is_valid(NULLIF(BTRIM(source.value->>'RunTimeTicks'), ''), 'bigint')
            LIMIT 1
        )
    END AS media_source_run_time_ticks,
    '[]'::jsonb AS media_sources, '[]'::jsonb AS media_streams,
    media_items.provider_ids, media_items.image_tags,
    media_items.backdrop_image_tags,
    '[]'::jsonb AS people, '[]'::jsonb AS genres, '[]'::jsonb AS studios,
    '[]'::jsonb AS tags, '[]'::jsonb AS chapters,
    '[]'::jsonb AS external_urls, '[]'::jsonb AS remote_trailers,
    '[]'::jsonb AS locked_fields,
    COALESCE(media_items.extra_data, '{}'::jsonb) || COALESCE(version.extra_data, '{}'::jsonb) AS extra_data,
    media_items.is_locked,
    media_items.tmdb_collection_id,
    media_items.tmdb_collection_name,
    version.strm_target,
    version.intro_start_ticks,
    version.intro_end_ticks,
    version.credits_start_ticks
"#;

fn is_standard_episode_sort(sort_spec: &SortSpec) -> bool {
    !sort_spec.clauses.is_empty()
        && sort_spec.clauses.iter().all(|clause| {
            matches!(
                clause.key,
                SortKey::ParentIndexNumber
                    | SortKey::IndexNumber
                    | SortKey::SortName
                    | SortKey::DateCreated
            )
        })
}

/// Returns `true` when `q` is a clean collapsed series/season episode listing
/// eligible for [`query_episodes_lite`] (no search, ID, user-state, taxonomy,
/// or version-level filters, and standard episode ordering).
pub fn can_use_episode_browse_fast_path(q: &ItemQuery) -> bool {
    if !q.collapse_media_versions || q.force_empty {
        return false;
    }
    let is_episode_type = q
        .item_type
        .as_deref()
        .is_some_and(|item_type| item_type.eq_ignore_ascii_case("Episode"));
    if !is_episode_type || q.item_types.is_some() {
        return false;
    }
    if q.exclude_item_types
        .as_deref()
        .is_some_and(|types| !types.is_empty())
    {
        return false;
    }
    if q.series_id.is_none() && q.season_id.is_none() {
        return false;
    }
    if q.library_id.is_some()
        || q.parent_id.is_some()
        || q.collection_id.is_some()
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
        || q.is_folder.is_some()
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
        || q.min_premiere_date.is_some()
        || q.max_premiere_date.is_some()
        || q.ids.is_some()
        || q.exclude_ids.is_some()
        || q.virtual_rule.is_some()
    {
        return false;
    }
    let sort_spec = SortSpec::parse(q.sort_by.as_deref(), q.sort_order.as_deref());
    is_standard_episode_sort(&sort_spec)
}

fn push_episode_browse_filters(qb: &mut QueryBuilder<Postgres>, q: &ItemQuery) {
    if let Some(ref ids) = q.library_ids {
        if ids.is_empty() {
            qb.push(" AND FALSE");
        } else {
            qb.push(" AND media_items.library_id = ANY(")
                .push_bind(ids.clone())
                .push(")");
        }
    }
    if let Some(series_id) = q.series_id {
        qb.push(" AND media_items.series_id = ")
            .push_bind(series_id);
    }
    if let Some(season_id) = q.season_id {
        qb.push(" AND (media_items.season_id = ")
            .push_bind(season_id)
            .push(" OR media_items.parent_id = ")
            .push_bind(season_id)
            .push(")");
    }
    if let Some(parent_index_number) = q.parent_index_number {
        qb.push(" AND media_items.parent_index_number = ")
            .push_bind(parent_index_number);
    }
    push_parental_rating_filter(qb, "media_items", q.parental_rating_limit);
    push_normalized_tag_filter(
        qb,
        "media_items",
        normalize_policy_tags(q.policy_blocked_tags.as_deref()),
        q.policy_tag_blocking_mode_inclusive,
    );
}

use super::derived_total_from_page;

/// Executes a lightweight, collapsed episode listing for a series or season
/// using [`SELECT_COLS_EPISODE_LITE`], enforcing visibility, parental-rating,
/// tag-policy, and primary-version collapse rules while skipping redundant
/// `SELECT COUNT(*)` queries whenever the total is known from the page.
///
/// Falls back transparently to [`super::query_items`] if `q` is not eligible.
pub async fn query_episodes_lite(
    pool: &PgPool,
    q: &ItemQuery,
) -> AppResult<PagedResult<MediaItemRow>> {
    if !can_use_episode_browse_fast_path(q) {
        return super::query_items(pool, q).await;
    }
    if q.library_ids.as_deref().is_some_and(|ids| ids.is_empty())
        || q.parental_rating_limit.is_some_and(|limit| limit < 0)
    {
        return Ok(PagedResult {
            items: Vec::new(),
            total_count: 0,
        });
    }

    let sort_spec = SortSpec::parse(q.sort_by.as_deref(), q.sort_order.as_deref());
    let sql_terms = sort_spec.sql_terms(true, false, q.enable_pinyin_sort);
    let primary_dir = sort_spec.primary_direction.sql();
    let start_index = q.start_index.max(0);
    let effective_limit = q
        .limit
        .map(|limit| limit.clamp(0, MAX_EPISODE_BROWSE_LIMIT));

    if effective_limit == Some(0) {
        if q.skip_total_count {
            return Ok(PagedResult {
                items: Vec::new(),
                total_count: 0,
            });
        }
        let total_count = count_episodes(pool, q).await?;
        return Ok(PagedResult {
            items: Vec::new(),
            total_count,
        });
    }

    let rows: Vec<MediaItemRow> = if start_index == 0 && effective_limit.is_none() {
        let mut select_qb = QueryBuilder::<Postgres>::new(format!(
            "SELECT {SELECT_COLS_EPISODE_LITE} \
             FROM media_entities media_items \
             JOIN media_versions version ON version.id = media_items.primary_version_id \
             WHERE media_items.type = 'Episode' \
               AND media_items.primary_version_id IS NOT NULL"
        ));
        push_episode_browse_filters(&mut select_qb, q);
        let mut order_parts = Vec::with_capacity(sql_terms.len() + 1);
        for term in &sql_terms {
            order_parts.push(format!("{} {} NULLS LAST", term.expr, term.direction.sql()));
        }
        order_parts.push(format!("media_items.id {primary_dir}"));
        select_qb.push(" ORDER BY ");
        select_qb.push(order_parts.join(", "));
        select_qb
            .build_query_as::<MediaItemRow>()
            .fetch_all(pool)
            .await
            .map_err(AppError::DatabaseError)?
    } else {
        let projected_sort_cols = sql_terms
            .iter()
            .enumerate()
            .map(|(index, term)| format!(", {} AS {}", term.expr, SqlSortTerm::alias(index)))
            .collect::<String>();
        let mut select_qb = QueryBuilder::<Postgres>::new(format!(
            "WITH page AS (\
             SELECT media_items.id AS _selected_entity_id, \
                    media_items.primary_version_id AS _selected_version_id\
                    {projected_sort_cols} \
             FROM media_entities media_items \
             WHERE media_items.type = 'Episode' \
               AND media_items.primary_version_id IS NOT NULL"
        ));
        push_episode_browse_filters(&mut select_qb, q);
        let mut inner_order_parts = Vec::with_capacity(sql_terms.len() + 1);
        for (index, term) in sql_terms.iter().enumerate() {
            let expr = if !term.is_plain_column {
                SqlSortTerm::alias(index)
            } else {
                term.expr.clone()
            };
            inner_order_parts.push(format!("{expr} {} NULLS LAST", term.direction.sql()));
        }
        inner_order_parts.push(format!("media_items.id {primary_dir}"));
        select_qb.push(" ORDER BY ");
        select_qb.push(inner_order_parts.join(", "));
        select_qb.push(" OFFSET ").push_bind(start_index);
        if let Some(limit) = effective_limit {
            select_qb.push(" LIMIT ").push_bind(limit);
        }
        select_qb.push(format!(
            ") SELECT {SELECT_COLS_EPISODE_LITE} \
               FROM page \
               JOIN media_versions version ON version.id = page._selected_version_id \
               JOIN media_entities media_items ON media_items.id = page._selected_entity_id"
        ));
        let mut outer_order_parts = Vec::with_capacity(sql_terms.len() + 1);
        for (index, term) in sql_terms.iter().enumerate() {
            outer_order_parts.push(format!(
                "page.{} {} NULLS LAST",
                SqlSortTerm::alias(index),
                term.direction.sql()
            ));
        }
        outer_order_parts.push(format!("page._selected_entity_id {primary_dir}"));
        select_qb.push(" ORDER BY ");
        select_qb.push(outer_order_parts.join(", "));
        select_qb
            .build_query_as::<MediaItemRow>()
            .fetch_all(pool)
            .await
            .map_err(AppError::DatabaseError)?
    };

    let total_count = if q.skip_total_count {
        0
    } else if let Some(derived) = derived_total_from_page(start_index, effective_limit, rows.len())
    {
        derived
    } else {
        count_episodes(pool, q).await?
    };

    Ok(PagedResult {
        items: rows,
        total_count,
    })
}

async fn count_episodes(pool: &PgPool, q: &ItemQuery) -> AppResult<i64> {
    let mut count_qb = QueryBuilder::<Postgres>::new(
        "SELECT COUNT(*) \
         FROM media_entities media_items \
         WHERE media_items.type = 'Episode' \
           AND media_items.primary_version_id IS NOT NULL",
    );
    push_episode_browse_filters(&mut count_qb, q);
    count_qb
        .build_query_scalar::<i64>()
        .fetch_one(pool)
        .await
        .map_err(AppError::DatabaseError)
}

#[cfg(test)]
mod tests {
    use super::can_use_episode_browse_fast_path;
    use crate::repo::items::ItemQuery;

    fn base_episode_query() -> ItemQuery {
        ItemQuery {
            item_type: Some("Episode".into()),
            series_id: Some(67257),
            library_ids: Some(vec![10, 20]),
            sort_by: Some("ParentIndexNumber".into()),
            sort_order: Some("Ascending".into()),
            collapse_media_versions: true,
            ..Default::default()
        }
    }

    #[test]
    fn fast_path_accepts_clean_series_and_season_episode_queries() {
        assert!(can_use_episode_browse_fast_path(&base_episode_query()));

        let mut season_query = base_episode_query();
        season_query.series_id = None;
        season_query.season_id = Some(67258);
        season_query.sort_by = Some("IndexNumber".into());
        season_query.enable_pinyin_sort = true;
        season_query.parental_rating_limit = Some(8);
        season_query.policy_blocked_tags = Some(vec!["nsfw".into()]);
        assert!(can_use_episode_browse_fast_path(&season_query));

        for sort_by in [
            "ParentIndexNumber",
            "IndexNumber",
            "SortName",
            "DateCreated",
        ] {
            let mut q = base_episode_query();
            q.sort_by = Some(sort_by.into());
            q.parent_index_number = Some(1);
            assert!(
                can_use_episode_browse_fast_path(&q),
                "expected fast path for sort_by={sort_by}"
            );
        }
    }

    #[test]
    fn fast_path_rejects_unscoped_filtered_uncollapsed_and_nonstandard_sort_queries() {
        type QueryMutation = fn(&mut ItemQuery);
        let cases: &[(&str, QueryMutation)] = &[
            ("collapse_media_versions=false", |q| {
                q.collapse_media_versions = false;
            }),
            ("force_empty=true", |q| q.force_empty = true),
            ("non-episode type", |q| q.item_type = Some("Season".into())),
            ("no series or season scope", |q| {
                q.series_id = None;
                q.season_id = None;
            }),
            ("search_term", |q| q.name_contains = Some("pilot".into())),
            ("ids", |q| q.ids = Some(vec![1])),
            ("exclude_ids", |q| q.exclude_ids = Some(vec![1])),
            ("is_played", |q| q.is_played = Some(false)),
            ("is_favorite", |q| q.is_favorite = Some(true)),
            ("has_overview", |q| q.has_overview = Some(true)),
            ("has_subtitles", |q| q.has_subtitles = Some(true)),
            ("is_special_season", |q| q.is_special_season = Some(false)),
            ("min_community_rating", |q| {
                q.min_community_rating = Some(7.5);
            }),
            ("production_years", |q| {
                q.production_years = Some(vec![2024])
            }),
            ("genres", |q| q.genres = Some(vec!["Drama".into()])),
            ("studios", |q| q.studios = Some(vec!["HBO".into()])),
            ("tags", |q| q.tags = Some(vec!["vip".into()])),
            ("official_ratings", |q| {
                q.official_ratings = Some(vec!["TV-14".into()]);
            }),
            ("runtime sort", |q| q.sort_by = Some("Runtime".into())),
            ("premiere date sort", |q| {
                q.sort_by = Some("PremiereDate".into());
            }),
            ("random sort", |q| q.sort_by = Some("Random".into())),
        ];

        for &(label, mutate) in cases {
            let mut q = base_episode_query();
            mutate(&mut q);
            assert!(
                !can_use_episode_browse_fast_path(&q),
                "expected fast path rejection for {label}"
            );
        }
    }
}
