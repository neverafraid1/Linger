//! Repository for canonical metadata entities, local presentation groups, and
//! their playable media versions.
//!
//! NOTE: Uses `sqlx::query_as` (runtime type checking) rather than `sqlx::query_as!` macros
//! to avoid requiring a live database connection at compile time.

mod counts;
mod episodes;
mod hierarchy;
mod lookup;
mod query;
mod series_metadata;
mod sort;
mod taste;
mod versions;
mod write;

#[cfg(test)]
mod tests;

pub use counts::{count_by_type_for_user_in_libraries, refresh_library_item_counts};
pub use episodes::{can_use_episode_browse_fast_path, query_episodes_lite};
pub use hierarchy::{
    TvFolderCountRow, get_library_root_entity_counts, get_next_up_for_series,
    get_next_up_for_series_projected, get_next_up_global, get_next_up_global_scoped,
    get_next_up_global_scoped_projected, get_series_backdrop_tags, get_series_child_people,
    get_tv_folder_avg_runtimes, get_tv_folder_child_paths, get_tv_folder_counts,
};
pub use lookup::{
    CatchUpEpisodeRow, CoverCandidate, MarkerEpisodeRow, MarkerSeriesRow, MigrationMediaCandidate,
    MigrationSeasonTarget, PlaybackHistoryItemMeta, PlaylistTarget, ScannerMediaItemRow,
    TvChildMigrationCandidate, count_library_paths_under_prefix, count_library_physical_versions,
    cover_candidates, entity_candidates_by_providers, entity_id_for_version,
    entity_ids_for_versions, existing_version_ids, find_canonical_entity_row_by_provider,
    find_scraped_episode_by_hierarchy, find_synthetic_season_by_number,
    find_synthetic_series_by_name_and_year, find_synthetic_series_by_path,
    find_synthetic_series_by_provider_ids, get_ancestors, get_by_entity_ids,
    get_by_entity_media_source_id, get_by_id, get_by_id_projected, get_by_ids,
    get_by_ids_projected, get_by_path, get_by_path_in_library, get_by_presentation_ids,
    get_episode_ids_by_seasons, get_episode_ids_by_series, get_item_tree_ids, get_item_tree_paths,
    get_provider_ids_for_version, get_recursive_refresh_version_ids, get_scanner_items_by_paths,
    get_similar_items, get_similar_items_projected, is_version_locked, list_episode_intros,
    list_library_paths_under_prefix, list_library_physical_paths_after,
    list_library_video_items_after, list_marker_episodes, list_marker_series,
    list_recent_episodes_for_catch_up_page, locked_hierarchy_targets,
    playback_history_item_meta_by_versions, playlist_targets,
    tv_child_candidates_by_series_providers, user_data_keys_for_versions,
    version_candidates_by_emby_import, version_candidates_by_paths,
};
pub use query::{
    ItemQuery, PagedResult, VirtualLibraryQuery, canonical_item_type, query_items,
    query_matching_targets, query_ordered_version_ids,
};
pub use series_metadata::{
    SeriesHierarchy, propagate_season_name, propagate_series_name, series_hierarchy,
};
pub type VirtualRuleQuery = VirtualLibraryQuery;
pub use sort::{SortClause, SortDirection, SortKey, SortSpec};
pub use taste::{UserTasteProfile, load_user_taste_profile};
pub use versions::{
    AttachCanonicalOutcome, MergeVersionsResult, attach_version_to_existing_entity,
    canonical_hierarchy_version_id, merge_versions_into_primary,
};
pub use write::{
    DeletedMediaCleanup, EpisodeStructureUpdate, MediaItemInsert, MediaItemUpdate, MigrationWrite,
    RenamedPathOutcome, add_entity_tags_for_version, apply_manual_identification, delete,
    delete_many, delete_many_matching_paths, delete_orphaned_synthetic_tv_containers,
    edit_media_streams, insert, insert_migrated_item, insert_with_status,
    invalidate_media_info_for_version, mark_chapters_probed_empty, merge_chapter_images,
    merge_intro_markers, migrate_renamed_directory_paths, migrate_renamed_file_path,
    persist_probed_media, remove_alternate_media_sources, remove_entity_tags_for_version,
    replace_media_content, replace_version_with_insert, reset_metadata_fields_for_versions,
    reset_provider_identity_for_version, set_item_public, sync_external_subtitles, update_chapters,
    update_media_info, update_metadata, update_scanned_display_name, update_strm_target,
    update_tv_episode_structure, update_version_path,
};

pub(super) const MEDIA_ITEM_FROM: &str = r#"
    media_versions version
    JOIN media_entities media_items ON media_items.id = version.entity_id
"#;

fn entity_search_text_sql(alias: &'static str) -> String {
    format!(
        r#"
COALESCE({alias}.name, '') || E'\n' ||
COALESCE({alias}.original_title, '') || E'\n' ||
COALESCE({alias}.sort_name, '') || E'\n' ||
COALESCE({alias}.extra_data->>'SeriesName', '') || E'\n' ||
COALESCE({alias}.extra_data->>'SeasonName', '') || E'\n' ||
COALESCE({alias}.extra_data->>'ParsedName', '')
"#
    )
}

// Keep lightweight and full projections column-compatible. Only the wide
// JSONB fields differ, including for STRM episodes with source-only runtime.
macro_rules! media_projection {
    ($json_columns:literal) => {
        concat!(r#"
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
    version.media_source_run_time_ticks,
"#, $json_columns, r#"    COALESCE(media_items.extra_data, '{}'::jsonb) || COALESCE(version.extra_data, '{}'::jsonb) AS extra_data,
    media_items.is_locked,
    media_items.tmdb_collection_id,
    media_items.tmdb_collection_name,
    version.strm_target,
    version.intro_start_ticks,
    version.intro_end_ticks,
    version.credits_start_ticks
"#)
    };
}

pub(super) const SELECT_COLS: &str = media_projection!(
    r#"    version.media_sources, version.media_streams, media_items.provider_ids, media_items.image_tags,
    media_items.backdrop_image_tags, media_items.people, media_items.genres, media_items.studios,
    media_items.tags, version.chapters, media_items.external_urls, media_items.remote_trailers,
    media_items.locked_fields,
"#
);

/// Lightweight media item projection for list/search/browse requests that omit
/// the 10 wide JSONB columns (`media_sources`, `media_streams`, `people`,
/// `genres`, `studios`, `tags`, `chapters`, `external_urls`, `remote_trailers`,
/// `locked_fields`). Because `media_source_run_time_ticks` is stored inline on
/// `media_versions`, this projection performs zero TOAST reads on those columns.
pub const SELECT_COLS_LITE: &str = media_projection!(
    r#"    '[]'::jsonb AS media_sources, '[]'::jsonb AS media_streams,
    media_items.provider_ids, media_items.image_tags,
    media_items.backdrop_image_tags,
    '[]'::jsonb AS people, '[]'::jsonb AS genres, '[]'::jsonb AS studios,
    '[]'::jsonb AS tags, '[]'::jsonb AS chapters,
    '[]'::jsonb AS external_urls, '[]'::jsonb AS remote_trailers,
    '[]'::jsonb AS locked_fields,
"#
);

/// Backwards-compatible alias used by the dedicated episode browse fast path.
pub const SELECT_COLS_EPISODE_LITE: &str = SELECT_COLS_LITE;

/// Full entity/version projection used whenever a query is decoded into a
/// [`MediaItemRow`]. Keeping it in one place prevents storage migrations from
/// turning less common API paths into runtime decoding failures.
pub fn media_item_select_cols() -> &'static str {
    SELECT_COLS
}

/// Selects [`SELECT_COLS_LITE`] when `lite` is true, or full [`SELECT_COLS`].
pub fn select_cols_for(lite: bool) -> &'static str {
    if lite { SELECT_COLS_LITE } else { SELECT_COLS }
}

/// Returns the exact total record count directly from the fetched page whenever
/// no additional rows can exist beyond what was already returned (unpaged
/// queries starting at 0, or partial pages strictly smaller than `LIMIT`).
pub fn derived_total_from_page(
    start_index: i64,
    effective_limit: Option<i64>,
    row_count: usize,
) -> Option<i64> {
    let count = i64::try_from(row_count).ok()?;
    if start_index == 0 {
        match effective_limit {
            None => Some(count),
            Some(limit) if count < limit => Some(count),
            Some(_) => None,
        }
    } else if count > 0
        && let Some(limit) = effective_limit
        && count < limit
    {
        start_index.checked_add(count)
    } else {
        None
    }
}

/// Numeric value Emby assigns to an item's `OfficialRating` when evaluating
/// `UserPolicy.MaxParentalRating`. Empty ratings are unrated and therefore
/// allowed by a non-negative policy limit; an unrecognized rating is kept out
/// of restricted browse results rather than silently bypassing the policy.
pub const PARENTAL_RATING_VALUE_SQL: &str = r#"
CASE
    WHEN media_items.official_rating IS NULL OR BTRIM(media_items.official_rating) = '' THEN 0
    WHEN UPPER(BTRIM(media_items.official_rating)) IN ('TV-Y', 'APPROVED', 'G', 'E', 'EC', 'TV-G') THEN 1
    WHEN UPPER(BTRIM(media_items.official_rating)) = 'TV-Y7' THEN 3
    WHEN UPPER(BTRIM(media_items.official_rating)) = 'TV-Y7-FV' THEN 4
    WHEN UPPER(BTRIM(media_items.official_rating)) IN ('PG', 'TV-PG') THEN 5
    WHEN UPPER(BTRIM(media_items.official_rating)) IN ('PG-13', 'T') THEN 7
    WHEN UPPER(BTRIM(media_items.official_rating)) IN ('TV-14', 'US:TV-14', 'BR-14', 'BR-16', 'DK-15', 'ES-16', 'GB-15') THEN 8
    WHEN UPPER(BTRIM(media_items.official_rating)) IN ('R', 'M', 'TV-MA', 'BR-18', 'FR-16') THEN 9
    WHEN UPPER(BTRIM(media_items.official_rating)) IN ('NC-17', 'RU-18+') THEN 10
    WHEN UPPER(BTRIM(media_items.official_rating)) IN ('AO', 'RP', 'UR', 'X', 'XXX') THEN 15
    WHEN BTRIM(media_items.official_rating) ~ '^[0-9]+$' THEN BTRIM(media_items.official_rating)::INTEGER
    ELSE 1000
END
"#;

/// Builds the SQL used for Emby's inherited official-rating check. Seasons and
/// episodes commonly have no own rating, so Emby falls back to their series
/// rating before applying the user's browse limit.
pub fn inherited_parental_rating_value_sql(item_alias: &str) -> String {
    let effective_rating = format!(
        "COALESCE({item_alias}.official_rating, (SELECT series_entity.official_rating \
         FROM media_versions series_version \
         JOIN media_entities series_entity ON series_entity.id = series_version.entity_id \
         WHERE series_version.id = {item_alias}.series_id AND series_entity.type = 'Series'))"
    );
    PARENTAL_RATING_VALUE_SQL.replace("media_items.official_rating", &effective_rating)
}

/// Return the item's own official rating, falling back to the containing
/// series. Emby applies this inheritance to `HasParentalRating`, including
/// seasons and episodes whose own metadata deliberately omits the rating.
pub(super) fn inherited_official_rating_sql(item_alias: &str) -> String {
    format!(
        "COALESCE(NULLIF(BTRIM({item_alias}.official_rating), ''), \
         (SELECT NULLIF(BTRIM(series_entity.official_rating), '') \
          FROM media_versions series_version \
          JOIN media_entities series_entity ON series_entity.id = series_version.entity_id \
          WHERE series_version.id = {item_alias}.series_id AND series_entity.type = 'Series'))"
    )
}

/// In-memory counterpart of [`PARENTAL_RATING_VALUE_SQL`] for routes that
/// assemble a user-specific list outside `query_items`.
pub fn parental_rating_value(official_rating: Option<&str>) -> i32 {
    let value = official_rating.map(str::trim).unwrap_or("");
    if value.is_empty() {
        return 0;
    }

    match value.to_ascii_uppercase().as_str() {
        "TV-Y" | "APPROVED" | "G" | "E" | "EC" | "TV-G" => 1,
        "TV-Y7" => 3,
        "TV-Y7-FV" => 4,
        "PG" | "TV-PG" => 5,
        "PG-13" | "T" => 7,
        "TV-14" | "US:TV-14" | "BR-14" | "BR-16" | "DK-15" | "ES-16" | "GB-15" => 8,
        "R" | "M" | "TV-MA" | "BR-18" | "FR-16" => 9,
        "NC-17" | "RU-18+" => 10,
        "AO" | "RP" | "UR" | "X" | "XXX" => 15,
        _ => value.parse::<i32>().unwrap_or(1000),
    }
}

pub fn matches_parental_rating_limit(official_rating: Option<&str>, limit: Option<i32>) -> bool {
    match limit {
        None => true,
        Some(value) if value < 0 => false,
        Some(value) => parental_rating_value(official_rating) <= value,
    }
}

pub fn matches_inherited_parental_rating_limit(
    official_rating: Option<&str>,
    inherited_rating: Option<&str>,
    limit: Option<i32>,
) -> bool {
    matches_parental_rating_limit(official_rating.or(inherited_rating), limit)
}
