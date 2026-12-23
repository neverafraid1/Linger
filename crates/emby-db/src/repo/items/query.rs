//! Dynamic Emby catalog query builder and compact index fast paths.

use emby_core::error::{AppError, AppResult};
use sqlx::PgPool;
use uuid::Uuid;

use super::{
    ENTITY_SEARCH_TEXT_SQL, MEDIA_ITEM_FROM, SELECT_COLS, inherited_official_rating_sql,
    inherited_parental_rating_value_sql,
    sort::{SortDirection, SortSpec, SqlSortTerm},
};
use crate::models::MediaItemRow;

// Real Emby accepts five-digit Items pages (verified through 12,000 rows).
// Keep a high finite ceiling so one authenticated request cannot force an
// effectively unbounded allocation while normal Emby clients retain their
// requested page size.
pub(super) const MAX_ITEM_QUERY_LIMIT: i64 = 100_000;
const MAX_INTERNAL_ITEM_QUERY_LIMIT: i64 = 100_000;

pub(super) fn escaped_substring_pattern(value: &str) -> String {
    let escaped = value
        .to_lowercase()
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_");
    format!("%{escaped}%")
}

pub(super) fn effective_item_query_limit(query: &ItemQuery) -> Option<i64> {
    query.limit.map(|limit| {
        limit.clamp(
            0,
            if query.allow_large_page {
                MAX_INTERNAL_ITEM_QUERY_LIMIT
            } else {
                MAX_ITEM_QUERY_LIMIT
            },
        )
    })
}

/// Query parameters for filtering and sorting media items.
#[derive(Debug, Default, Clone)]
pub struct ItemQuery {
    /// A direct ItemsService state flag was supplied for a capability Linlang
    /// does not persist.  Emby evaluates these nullable state fields rather
    /// than inferring them from an item's DTO type, so any comparison must
    /// return no rows instead of silently ignoring the query parameter.
    pub force_empty: bool,
    /// Internal batch jobs page explicitly and can opt into a larger batch.
    /// API request parsing must leave this false so one client cannot ask the
    /// database to materialize an unbounded response.
    pub allow_large_page: bool,
    pub library_id: Option<Uuid>,
    /// Restrict results to a user-visible set of media libraries. `Some([])`
    /// deliberately means no results rather than no restriction.
    pub library_ids: Option<Vec<Uuid>>,
    pub parent_id: Option<Uuid>,
    pub collection_id: Option<Uuid>,
    pub series_id: Option<Uuid>,
    pub season_id: Option<Uuid>,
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
    pub ids: Option<Vec<Uuid>>,
    /// Explicit item IDs to omit after every other media scope has been
    /// applied. `None` and `Some(vec![])` both mean no exclusions.
    pub exclude_ids: Option<Vec<Uuid>>,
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

pub async fn query_items(pool: &PgPool, q: &ItemQuery) -> AppResult<PagedResult<MediaItemRow>> {
    use sqlx::QueryBuilder;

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
    let collapse_version_groups =
        collapse_media_versions || collapse_hierarchy_versions || collapse_collection_members;
    let sort_spec = SortSpec::parse(q.sort_by.as_deref(), q.sort_order.as_deref());
    let entity_fast_path = can_use_entity_primary_version_fast_path(q, collapse_media_versions);
    let catalog_only = item_query_is_catalog_only(q);
    let excludes_episodes = item_query_excludes_episodes(q);
    let has_no_file_paths = item_query_has_no_file_paths(q);
    // A user browsing a movie or episode library normally needs a single
    // representative version for each playback group.  Selecting the full
    // JSON-heavy DTO before DISTINCT ON makes PostgreSQL carry every media
    // row through that sort even though a page returns only a few items.
    // When all filters and ordering live on media_entities, we can page
    // directly over media_entities.primary_version_id without scanning or
    // sorting media_versions at all.
    let page_before_projection =
        entity_fast_path || should_page_before_projection(q, collapse_version_groups);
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
    } else if collapse_media_versions {
        "CASE WHEN media_items.type IN ('Movie', 'Episode') THEN media_items.id WHEN media_items.type IN ('Series', 'Season') AND version.is_synthetic THEN media_items.id ELSE version.id END"
    } else {
        "CASE WHEN media_items.type IN ('Series', 'Season') AND version.is_synthetic THEN media_items.id ELSE version.id END"
    };
    let mut select_qb: QueryBuilder<sqlx::Postgres> = if entity_fast_path {
        QueryBuilder::new(format!(
            "WITH page AS (\
                 SELECT media_items.id AS _selected_entity_id, \
                        media_items.primary_version_id AS _selected_version_id\
                        {projected_sort_cols} \
                 FROM media_entities media_items \
                 WHERE media_items.primary_version_id IS NOT NULL"
        ))
    } else if page_before_projection {
        QueryBuilder::new(format!(
            "WITH page AS (\
                 SELECT * FROM (\
                     SELECT DISTINCT ON (_version_group) * \
                     FROM (\
                         SELECT version.id AS _selected_version_id, \
                                version.public_id, \
                                version.run_time_ticks, \
                                {version_group} AS _version_group\
                                {projected_sort_cols} \
                         FROM {MEDIA_ITEM_FROM}{collection_join}"
        ))
    } else {
        QueryBuilder::new(format!(
            "SELECT {SELECT_COLS} FROM {MEDIA_ITEM_FROM}{collection_join}"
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
            if let Some(ref v) = q.name_contains {
                let pattern = escaped_substring_pattern(v);
                let normalized_chinese = if q.enable_chinese_search {
                    let norm = emby_core::chinese::normalize_search_query(v);
                    (!norm.is_empty()).then_some(norm)
                } else {
                    None
                };
                let compact_chinese = if q.enable_chinese_search {
                    let compact = emby_core::chinese::compact_search_query(v);
                    (!compact.is_empty()
                        && normalized_chinese.as_deref() != Some(compact.as_str()))
                    .then_some(compact)
                } else {
                    None
                };
                let normalized_pattern = normalized_chinese
                    .as_deref()
                    .map(escaped_substring_pattern);
                let compact_pattern = compact_chinese
                    .as_deref()
                    .map(escaped_substring_pattern);
                // Build a narrow candidate set from indexed expressions
                // before joining the wide API projection. When searching top-level
                // catalog items (Movie/Series), narrow both branches onto the
                // compact partial GIN indexes so Episode titles/paths are never
                // scanned and discarded.
                let entity_scope_clause = if catalog_only {
                    "search_entity.type IN ('Movie', 'Series') AND search_entity.primary_version_id IS NOT NULL AND "
                } else {
                    ""
                };
                let version_scope_clause = if excludes_episodes {
                    "search_version.path IS NOT NULL AND search_version.entity_type IS DISTINCT FROM 'Episode' AND "
                } else {
                    "search_version.path IS NOT NULL AND "
                };
                if entity_fast_path {
                    $qb.push(" AND media_items.id IN (SELECT search_entity.id FROM media_entities search_entity WHERE ")
                        .push(entity_scope_clause)
                        .push("linlang_search_bigrams(")
                        .push(ENTITY_SEARCH_TEXT_SQL)
                        .push(") @> linlang_search_bigrams(")
                        .push_bind(v.clone())
                        .push(") AND LOWER(")
                        .push(ENTITY_SEARCH_TEXT_SQL)
                        .push(") LIKE ")
                        .push_bind(pattern.clone())
                        .push(" ESCAPE '\\'");
                    if let (Some(norm), Some(norm_pattern)) =
                        (normalized_chinese.clone(), normalized_pattern.clone())
                    {
                        $qb.push(" UNION SELECT search_entity.id FROM media_entities search_entity WHERE ")
                            .push(entity_scope_clause)
                            .push("search_entity.search_text <> '' AND linlang_search_bigrams(search_entity.search_text) @> linlang_search_bigrams(")
                            .push_bind(norm)
                            .push(") AND search_entity.search_text LIKE ")
                            .push_bind(norm_pattern)
                            .push(" ESCAPE '\\'");
                    }
                    if let (Some(compact), Some(compact_pat)) =
                        (compact_chinese.clone(), compact_pattern.clone())
                    {
                        $qb.push(" UNION SELECT search_entity.id FROM media_entities search_entity WHERE ")
                            .push(entity_scope_clause)
                            .push("search_entity.search_text <> '' AND linlang_search_bigrams(search_entity.search_text) @> linlang_search_bigrams(")
                            .push_bind(compact)
                            .push(") AND search_entity.search_text LIKE ")
                            .push_bind(compact_pat)
                            .push(" ESCAPE '\\'");
                    }
                    if !has_no_file_paths {
                        $qb.push(" UNION SELECT search_version.entity_id FROM media_versions search_version WHERE ")
                            .push(version_scope_clause)
                            .push("linlang_search_bigrams(search_version.path) @> linlang_search_bigrams(")
                            .push_bind(v.clone())
                            .push(") AND LOWER(search_version.path) LIKE ")
                            .push_bind(pattern)
                            .push(" ESCAPE '\\'");
                    }
                    $qb.push(")");
                } else {
                    $qb.push(" AND version.id IN (SELECT search_version.id FROM media_entities search_entity JOIN media_versions search_version ON search_version.entity_id = search_entity.id WHERE ")
                        .push(entity_scope_clause)
                        .push("linlang_search_bigrams(")
                        .push(ENTITY_SEARCH_TEXT_SQL)
                        .push(") @> linlang_search_bigrams(")
                        .push_bind(v.clone())
                        .push(") AND LOWER(")
                        .push(ENTITY_SEARCH_TEXT_SQL)
                        .push(") LIKE ")
                        .push_bind(pattern.clone())
                        .push(" ESCAPE '\\'");
                    if let (Some(norm), Some(norm_pattern)) =
                        (normalized_chinese, normalized_pattern)
                    {
                        $qb.push(" UNION SELECT search_version.id FROM media_entities search_entity JOIN media_versions search_version ON search_version.entity_id = search_entity.id WHERE ")
                            .push(entity_scope_clause)
                            .push("search_entity.search_text <> '' AND linlang_search_bigrams(search_entity.search_text) @> linlang_search_bigrams(")
                            .push_bind(norm)
                            .push(") AND search_entity.search_text LIKE ")
                            .push_bind(norm_pattern)
                            .push(" ESCAPE '\\'");
                    }
                    if let (Some(compact), Some(compact_pat)) =
                        (compact_chinese, compact_pattern)
                    {
                        $qb.push(" UNION SELECT search_version.id FROM media_entities search_entity JOIN media_versions search_version ON search_version.entity_id = search_entity.id WHERE ")
                            .push(entity_scope_clause)
                            .push("search_entity.search_text <> '' AND linlang_search_bigrams(search_entity.search_text) @> linlang_search_bigrams(")
                            .push_bind(compact)
                            .push(") AND search_entity.search_text LIKE ")
                            .push_bind(compact_pat)
                            .push(" ESCAPE '\\'");
                    }
                    if !has_no_file_paths {
                        $qb.push(" UNION SELECT search_version.id FROM media_versions search_version WHERE ")
                            .push(version_scope_clause)
                            .push("linlang_search_bigrams(search_version.path) @> linlang_search_bigrams(")
                            .push_bind(v.clone())
                            .push(") AND LOWER(search_version.path) LIKE ")
                            .push_bind(pattern)
                            .push(" ESCAPE '\\'");
                    }
                    $qb.push(")");
                }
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
                    let escaped = prefix
                        .to_lowercase()
                        .replace('\\', "\\\\")
                        .replace('%', "\\%")
                        .replace('_', "\\_");
                    let pattern = format!("{escaped}%");
                    $qb.push(" AND (LOWER(media_items.name) LIKE ")
                        .push_bind(pattern.clone())
                        .push(" ESCAPE '\\' OR LOWER(COALESCE(media_items.sort_name, '')) LIKE ")
                        .push_bind(pattern)
                        .push(" ESCAPE '\\'");
                    if q.enable_pinyin_sort && !emby_core::chinese::contains_hanzi(prefix) {
                        let norm_prefix = emby_core::chinese::pinyin_sort_key(prefix, None);
                        if !norm_prefix.is_empty() {
                            let escaped_norm = norm_prefix
                                .replace('\\', "\\\\")
                                .replace('%', "\\%")
                                .replace('_', "\\_");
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
                        "tmdb" | "tvdb" | "imdb"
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
            if let Some(limit) = q.parental_rating_limit {
                if limit < 0 {
                    $qb.push(" AND FALSE");
                } else {
                    $qb.push(" AND (")
                        .push(inherited_parental_rating_value_sql("media_items"))
                        .push(") <= ")
                        .push_bind(limit);
                }
            }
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
                $qb.push(
                    " AND (version.media_streams @> '[{\"Type\":\"Subtitle\"}]'::jsonb) = ",
                )
                .push_bind(v);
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
                // Use an uncorrelated top-level IN (SELECT ... [UNION SELECT ...])
                // semi-join so PostgreSQL starts from the actor's few credits in
                // `person_credits` rather than scanning every row in `media_entities`.
                $qb.push(" AND media_items.id IN (SELECT person.entity_id FROM person_credits AS person WHERE (");
                let mut needs_or = false;
                if let Some(ref ids) = q.person_ids {
                    if !ids.is_empty() {
                        $qb.push("person.identity_key = ANY(")
                            .push_bind(ids.clone())
                            .push(")");
                        needs_or = true;
                    }
                }
                if let Some(ref names) = lowered_names {
                    if !names.is_empty() {
                        if needs_or {
                            $qb.push(" OR ");
                        }
                        $qb.push("LOWER(person.name) = ANY(")
                            .push_bind(names.clone())
                            .push(")");
                    }
                }
                $qb.push(")");
                if let Some(v) = q.library_id {
                    $qb.push(" AND person.library_id = ").push_bind(v);
                }
                if let Some(ref lib_ids) = q.library_ids {
                    if !lib_ids.is_empty() {
                        $qb.push(" AND person.library_id = ANY(")
                            .push_bind(lib_ids.clone())
                            .push(")");
                    }
                }
                if has_person_types {
                    if let Some(ref types) = q.person_types {
                        $qb.push(" AND person.person_type = ANY(")
                            .push_bind(types.clone())
                            .push(")");
                    }
                }
                if can_include_series {
                    $qb.push(" UNION SELECT series_version.entity_id FROM person_credits AS child_person JOIN media_entities AS child ON child.id = child_person.entity_id JOIN media_versions AS series_version ON series_version.id = child.series_id WHERE child.series_id IS NOT NULL AND (");
                    let mut needs_or = false;
                    if let Some(ref ids) = q.person_ids {
                        if !ids.is_empty() {
                            $qb.push("child_person.identity_key = ANY(")
                                .push_bind(ids.clone())
                                .push(")");
                            needs_or = true;
                        }
                    }
                    if let Some(ref names) = lowered_names {
                        if !names.is_empty() {
                            if needs_or {
                                $qb.push(" OR ");
                            }
                            $qb.push("LOWER(child_person.name) = ANY(")
                                .push_bind(names.clone())
                                .push(")");
                        }
                    }
                    $qb.push(")");
                    if let Some(v) = q.library_id {
                        $qb.push(" AND child_person.library_id = ").push_bind(v);
                    }
                    if let Some(ref lib_ids) = q.library_ids {
                        if !lib_ids.is_empty() {
                            $qb.push(" AND child_person.library_id = ANY(")
                                .push_bind(lib_ids.clone())
                                .push(")");
                        }
                    }
                    if has_person_types {
                        if let Some(ref types) = q.person_types {
                            $qb.push(" AND child_person.person_type = ANY(")
                                .push_bind(types.clone())
                                .push(")");
                        }
                    }
                }
                $qb.push(")");
            }
            if let Some(ref genres) = q.genres {
                let lowered: Vec<String> = genres
                    .iter()
                    .map(|g| g.trim().to_lowercase())
                    .filter(|g| !g.is_empty())
                    .collect();
                if !lowered.is_empty() {
                    $qb.push(
                        " AND EXISTS (SELECT 1 FROM jsonb_array_elements(CASE WHEN jsonb_typeof(media_items.genres) = 'array' THEN media_items.genres ELSE '[]'::jsonb END) AS g(value) WHERE LOWER(BTRIM(CASE WHEN jsonb_typeof(g.value) = 'string' THEN g.value #>> '{}' WHEN jsonb_typeof(g.value) = 'object' THEN COALESCE(g.value->>'Name', g.value->>'name', '') ELSE '' END)) = ANY(",
                    )
                    .push_bind(lowered)
                    .push("))");
                }
            }
            if let Some(ref studios) = q.studios {
                let lowered: Vec<String> = studios
                    .iter()
                    .map(|s| s.trim().to_lowercase())
                    .filter(|s| !s.is_empty())
                    .collect();
                if !lowered.is_empty() {
                    $qb.push(
                        " AND EXISTS (SELECT 1 FROM jsonb_array_elements(CASE WHEN jsonb_typeof(media_items.studios) = 'array' THEN media_items.studios ELSE '[]'::jsonb END) AS s(value) WHERE LOWER(BTRIM(CASE WHEN jsonb_typeof(s.value) = 'string' THEN s.value #>> '{}' WHEN jsonb_typeof(s.value) = 'object' THEN COALESCE(s.value->>'Name', s.value->>'name', '') ELSE '' END)) = ANY(",
                    )
                    .push_bind(lowered)
                    .push("))");
                }
            }
            if let Some(ref tags) = q.tags {
                for tag in tags {
                    $qb.push(" AND linlang_normalized_text_array(media_items.tags) ? ")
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
            if let Some(tags) = crate::repo::normalize_policy_tags(q.policy_blocked_tags.as_deref())
            {
                if q.policy_tag_blocking_mode_inclusive {
                    $qb.push(" AND linlang_normalized_text_array(media_items.tags) ?| ")
                        .push_bind(tags);
                } else {
                    $qb.push(" AND NOT (linlang_normalized_text_array(media_items.tags) ?| ")
                        .push_bind(tags)
                        .push(")");
                }
            }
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
    macro_rules! push_entity_or_version_user_exists {
        ($qb:expr, $uid:expr, $cond:expr) => {
            $qb.push("EXISTS (SELECT 1 FROM user_item_data user_data WHERE user_data.user_id = ")
                .push_bind($uid)
                .push(" AND user_data.data_key = media_items.user_data_key AND ")
                .push($cond)
                .push(")");
        };
    }
    macro_rules! push_ep_policy_filters {
        ($qb:expr) => {
            if let Some(limit) = q.parental_rating_limit {
                if limit < 0 {
                    $qb.push(" AND FALSE");
                } else {
                    $qb.push(" AND (")
                        .push(super::inherited_parental_rating_value_sql("ep"))
                        .push(") <= ")
                        .push_bind(limit);
                }
            }
            if let Some(tags) = crate::repo::normalize_policy_tags(q.policy_blocked_tags.as_deref())
            {
                if q.policy_tag_blocking_mode_inclusive {
                    $qb.push(" AND linlang_normalized_text_array(ep.tags) ?| ")
                        .push_bind(tags);
                } else {
                    $qb.push(" AND NOT (linlang_normalized_text_array(ep.tags) ?| ")
                        .push_bind(tags)
                        .push(")");
                }
            }
        };
    }
    macro_rules! push_user_filters {
        ($qb:expr, $uid:expr) => {
            if let Some(value) = q.is_played {
                if can_include_tv_folder {
                    // For Series and Season folders, played status derives from
                    // policy-visible child episodes (all visible episodes
                    // watched and at least one visible episode present),
                    // matching `get_tv_folder_counts` and Emby's UI badge.
                    $qb.push(" AND ");
                    if !value {
                        $qb.push("NOT ");
                    }
                    $qb.push(format!(
                        "(CASE \
                             WHEN media_items.type = 'Series' THEN \
                                 EXISTS (SELECT 1 FROM media_entities ep WHERE ep.type = 'Episode' AND ep.series_id = {hierarchy_id_col}"
                    ));
                    push_ep_policy_filters!($qb);
                    $qb.push(format!(
                        ") AND NOT EXISTS ( \
                                     SELECT 1 FROM media_entities ep \
                                     WHERE ep.type = 'Episode' AND ep.series_id = {hierarchy_id_col}"
                    ));
                    push_ep_policy_filters!($qb);
                    $qb.push(
                        " AND NOT EXISTS ( \
                                           SELECT 1 FROM user_item_data epu \
                                           WHERE epu.data_key = ep.user_data_key AND epu.user_id = ",
                    )
                    .push_bind($uid)
                    .push(format!(
                        " AND epu.played = TRUE \
                                       ) \
                                 ) \
                             WHEN media_items.type = 'Season' THEN \
                                 EXISTS (SELECT 1 FROM media_entities ep WHERE ep.type = 'Episode' AND (ep.parent_id = {hierarchy_id_col} OR ep.season_id = {hierarchy_id_col})"
                    ));
                    push_ep_policy_filters!($qb);
                    $qb.push(format!(
                        ") AND NOT EXISTS ( \
                                     SELECT 1 FROM media_entities ep \
                                     WHERE ep.type = 'Episode' AND (ep.parent_id = {hierarchy_id_col} OR ep.season_id = {hierarchy_id_col})"
                    ));
                    push_ep_policy_filters!($qb);
                    $qb.push(
                        " AND NOT EXISTS ( \
                                           SELECT 1 FROM user_item_data epu \
                                           WHERE epu.data_key = ep.user_data_key AND epu.user_id = ",
                    )
                    .push_bind($uid)
                    .push(" AND epu.played = TRUE)) ELSE ");
                    push_entity_or_version_user_exists!($qb, $uid, "user_data.played = TRUE");
                    $qb.push(" END)");
                } else {
                    $qb.push(" AND ");
                    if !value {
                        $qb.push("NOT ");
                    }
                    push_entity_or_version_user_exists!($qb, $uid, "user_data.played = TRUE");
                }
            }
            if let Some(value) = q.is_favorite {
                $qb.push(" AND ");
                if !value {
                    $qb.push("NOT ");
                }
                push_entity_or_version_user_exists!($qb, $uid, "user_data.is_favorite = TRUE");
            }
            if let Some(value) = q.is_resumable {
                $qb.push(" AND ");
                if !value {
                    $qb.push("NOT ");
                }
                push_entity_or_version_user_exists!(
                    $qb,
                    $uid,
                    "user_data.playback_position_ticks > 0 AND user_data.played = FALSE AND user_data.hide_from_resume = FALSE"
                );
            }
        };
    }

    push_filter!(select_qb);
    if has_user_filters && let Some(uid) = q.user_id {
        push_user_filters!(select_qb, uid);
    }

    if collapse_version_groups && !entity_fast_path {
        // PostgreSQL requires the DISTINCT ON key to lead the inner ordering.
        // Prefer the version that has a known duration, so browse responses
        // retain technical metadata when another variant is not probed yet.
        // The outer query below applies the caller's intended browse order.
        select_qb.push(
            ") AS version_candidates \
             ORDER BY _version_group, \
                      CASE WHEN run_time_ticks IS NULL THEN 1 ELSE 0 END, \
                      public_id ASC\
             ) AS version_groups",
        );
    }

    let use_projected_sort_aliases = collapse_version_groups && !entity_fast_path;
    let primary_dir = sort_spec.primary_direction.sql();
    let stable_id_col = if entity_fast_path {
        "media_items.id"
    } else if page_before_projection {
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
            let expr = if use_projected_sort_aliases || (entity_fast_path && !term.is_plain_column)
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
    let start_index = q.start_index.max(0);
    select_qb.push(" OFFSET ").push_bind(start_index);
    // A missing Limit in an Emby list request means the caller did not ask
    // for pagination.  Do not silently turn that into a 50-item page: doing
    // so breaks episode queues and makes TotalRecordCount disagree with the
    // returned list.  Explicit limits remain bounded at the public API cap.
    let effective_limit = effective_item_query_limit(q);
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
            ") SELECT {SELECT_COLS} \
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

    let rows = select_qb
        .build_query_as::<MediaItemRow>()
        .fetch_all(pool)
        .await
        .map_err(AppError::DatabaseError)?;

    let total_count = if q.skip_total_count {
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
            let mut count_qb: QueryBuilder<sqlx::Postgres> = if entity_fast_path {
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
            count_qb
                .build_query_scalar()
                .fetch_one(pool)
                .await
                .map_err(AppError::DatabaseError)?
        }
    };

    Ok(PagedResult {
        items: rows,
        total_count,
    })
}

/// Returns the exact total record count directly from the fetched page whenever
/// no additional rows can exist beyond what was already returned (unpaged
/// queries starting at 0, or partial pages strictly smaller than `LIMIT`).
pub(super) fn derived_total_from_page(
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

/// Returns true when `Episode` cannot appear in the query result, allowing
/// path-based search to use the compact non-Episode partial GIN index.
pub(super) fn item_query_excludes_episodes(q: &ItemQuery) -> bool {
    if let Some(types) = q.item_types.as_deref() {
        !types.is_empty() && !types.iter().any(|t| t == "Episode")
    } else if let Some(item_type) = q.item_type.as_deref() {
        item_type != "Episode"
    } else if let Some(excluded) = q.exclude_item_types.as_deref() {
        excluded.iter().any(|t| t == "Episode")
    } else {
        false
    }
}

/// Returns true when all requested types are synthetic hierarchy folders
/// (`Series`/`Season`) that never have a physical file path on `media_versions`.
pub(super) fn item_query_has_no_file_paths(q: &ItemQuery) -> bool {
    let is_folder_only_type = |t: &str| matches!(t, "Series" | "Season");
    if let Some(types) = q.item_types.as_deref() {
        !types.is_empty() && types.iter().all(|t| is_folder_only_type(t))
    } else if let Some(item_type) = q.item_type.as_deref() {
        is_folder_only_type(item_type)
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
    {
        return None;
    }

    matches!(item_type, "Movie" | "Episode").then_some(item_type)
}

pub(super) fn should_page_before_projection(_q: &ItemQuery, collapse_version_groups: bool) -> bool {
    collapse_version_groups
}

async fn count_compact_library_items(
    pool: &PgPool,
    library_id: Option<Uuid>,
    library_ids: Option<&[Uuid]>,
    item_type: &str,
    min_expected: i64,
) -> AppResult<Option<i64>> {
    if !super::counts::has_complete_library_item_counts(pool, library_id, library_ids).await? {
        return Ok(None);
    }
    let count: Option<i64> = sqlx::query_scalar(
        r#"SELECT SUM(item_count)::BIGINT
             FROM library_item_counts
            WHERE ($1::uuid IS NULL OR library_id = $1)
              AND ($2::uuid[] IS NULL OR library_id = ANY($2))
              AND item_type = $3"#,
    )
    .bind(library_id)
    .bind(library_ids)
    .bind(item_type)
    .fetch_one(pool)
    .await?;
    Ok(count.filter(|total| *total >= min_expected))
}
