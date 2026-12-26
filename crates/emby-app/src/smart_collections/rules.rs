use emby_core::{
    error::AppResult,
    virtual_library::{
        VirtualHdrFilter, VirtualLibraryConfig, VirtualLibraryMode, VirtualResolutionFilter,
        VirtualWatchedFilter,
    },
};
use emby_db::repo::items::{ItemQuery, VirtualLibraryQuery};
use uuid::Uuid;

use super::scope::visible_physical_library_ids;
use crate::access::UserAccessContext;

pub const TICKS_PER_MINUTE: i64 = 600_000_000;
const UHD_4K_MIN_WIDTH: i32 = 3800;
const HD_MIN_WIDTH: i32 = 1280;

pub fn virtual_library_allowed_types(collection_type: &str) -> Vec<String> {
    match collection_type.trim().to_ascii_lowercase().as_str() {
        "movies" => vec!["Movie".into()],
        "tvshows" => vec!["Series".into()],
        _ => vec!["Movie".into(), "Series".into()],
    }
}

fn apply_allowed_types_to_query(query: &mut ItemQuery, collection_type: &str) -> bool {
    let allowed_types = virtual_library_allowed_types(collection_type);
    let existing: Vec<String> = if let Some(types) = query.item_types.take() {
        types
    } else if let Some(single) = query.item_type.take() {
        vec![single]
    } else {
        Vec::new()
    };
    let final_types: Vec<String> = if existing.is_empty() {
        allowed_types
    } else {
        existing
            .into_iter()
            .filter(|requested| {
                allowed_types
                    .iter()
                    .any(|allowed| allowed.eq_ignore_ascii_case(requested))
            })
            .collect()
    };
    if final_types.is_empty() {
        query.force_empty = true;
        return false;
    }
    if final_types.len() == 1 {
        query.item_type = final_types.into_iter().next();
        query.item_types = None;
    } else {
        query.item_type = None;
        query.item_types = Some(final_types);
    }
    true
}

#[allow(clippy::too_many_arguments)]
pub async fn apply_virtual_library_config_to_item_query(
    state: &emby_core::state::AppState,
    library_id: i64,
    collection_type: &str,
    config: &VirtualLibraryConfig,
    access: &UserAccessContext,
    viewer_user_id: Option<Uuid>,
    query: &mut ItemQuery,
    has_explicit_client_sort: bool,
    check_virtual_library_acl: bool,
) -> AppResult<()> {
    if check_virtual_library_acl && !access.visible_library_ids.contains(&library_id) {
        query.force_empty = true;
        query.library_id = None;
        query.library_ids = Some(Vec::new());
        return Ok(());
    }

    let ids = visible_physical_library_ids(state, &config.source_library_ids, access).await?;
    apply_rules(
        state,
        library_id,
        collection_type,
        config,
        ids,
        viewer_user_id,
        query,
        has_explicit_client_sort,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn apply_rules(
    state: &emby_core::state::AppState,
    library_id: i64,
    collection_type: &str,
    config: &VirtualLibraryConfig,
    effective_source_ids: Vec<i64>,
    viewer_user_id: Option<Uuid>,
    query: &mut ItemQuery,
    has_explicit_client_sort: bool,
) -> AppResult<()> {
    query.library_id = None;
    query.library_ids = Some(effective_source_ids.clone());
    query.collapse_media_versions = true;

    if effective_source_ids.is_empty() || !apply_allowed_types_to_query(query, collection_type) {
        query.force_empty = true;
        return Ok(());
    }

    let effective_user_id = viewer_user_id.or(query.user_id);
    let (rule_is_played, rule_is_favorite) = match config.watched_filter {
        VirtualWatchedFilter::Any => (None, None),
        VirtualWatchedFilter::Unplayed => {
            query.user_id = effective_user_id;
            (Some(false), None)
        }
        VirtualWatchedFilter::Played => {
            query.user_id = effective_user_id;
            (Some(true), None)
        }
        VirtualWatchedFilter::Favorite => {
            query.user_id = effective_user_id;
            (None, Some(true))
        }
    };

    // Count-only queries (`limit == Some(0)`) never need taste-profile scoring
    // because taste scoring only affects ranking, not pool cardinality.
    let skip_taste_load = query.limit == Some(0);
    let taste_profile = if !skip_taste_load && config.mode == VirtualLibraryMode::TasteRecommend {
        if let Some(uid) = effective_user_id {
            query.user_id = Some(uid);
            Some(
                emby_db::repo::items::load_user_taste_profile(
                    &state.db,
                    uid,
                    config.taste_seed_days,
                    &effective_source_ids,
                )
                .await?,
            )
        } else {
            None
        }
    } else {
        None
    };

    let now = chrono::Utc::now();
    let virtual_rule = VirtualLibraryQuery {
        rule_is_played,
        rule_is_favorite,
        deterministic_random_seed: config.random_seed_bucket(library_id, now),
        taste_profile,
        has_explicit_client_sort,
        ..build_virtual_library_rules(config, now)
    };

    if !has_explicit_client_sort {
        query.sort_by = Some(config.default_sort_by.clone());
        query.sort_order = Some(config.default_sort_order.clone());
    }
    query.virtual_rule = Some(virtual_rule);
    Ok(())
}

pub(crate) fn build_virtual_library_rules(
    config: &VirtualLibraryConfig,
    now: chrono::DateTime<chrono::Utc>,
) -> VirtualLibraryQuery {
    VirtualLibraryQuery {
        rule_min_community_rating: config.min_community_rating,
        rule_max_community_rating: config.max_community_rating,
        min_production_year: config.min_year,
        max_production_year: config.max_year,
        min_runtime_ticks: config
            .min_runtime_minutes
            .map(|m| i64::from(m).saturating_mul(TICKS_PER_MINUTE)),
        max_runtime_ticks: config
            .max_runtime_minutes
            .map(|m| i64::from(m).saturating_mul(TICKS_PER_MINUTE)),
        required_genres_any: (!config.genres.is_empty()).then(|| config.genres.clone()),
        exclude_genres: (!config.exclude_genres.is_empty()).then(|| config.exclude_genres.clone()),
        required_studios_any: (!config.studios.is_empty()).then(|| config.studios.clone()),
        people: config.people.clone(),
        external_ids: config.external_ids.clone(),
        required_tags_all: (!config.tags.is_empty()).then(|| config.tags.clone()),
        exclude_tags: (!config.exclude_tags.is_empty()).then(|| config.exclude_tags.clone()),
        production_locations: (!config.production_locations.is_empty())
            .then(|| config.production_locations.clone()),
        added_after: config
            .added_within_days
            .map(|days| now - chrono::Duration::days(i64::from(days))),
        min_video_width: match config.resolution {
            VirtualResolutionFilter::Uhd4k => Some(UHD_4K_MIN_WIDTH),
            VirtualResolutionFilter::Hd => Some(HD_MIN_WIDTH),
            VirtualResolutionFilter::Any => None,
        },
        hdr_mode: match config.hdr_mode {
            VirtualHdrFilter::Any => None,
            VirtualHdrFilter::Hdr => Some("hdr".into()),
            VirtualHdrFilter::DolbyVision => Some("dolby_vision".into()),
            VirtualHdrFilter::Hdr10 => Some("hdr10".into()),
        },
        rule_is_played: None,
        rule_is_favorite: None,
        pinned_item_ids: config.pinned_item_ids.clone(),
        deterministic_random_seed: None,
        max_pool_items: config.max_items,
        taste_profile: None,
        has_explicit_client_sort: true,
    }
}
