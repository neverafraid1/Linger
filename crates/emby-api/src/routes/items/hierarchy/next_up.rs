use super::*;

#[allow(clippy::too_many_arguments)]
pub async fn next_up_episode_rows(
    state: &ApiState,
    user_id: Uuid,
    visible_library_ids: &[i64],
    tag_policy: Option<&crate::routes::access::TagVisibilityPolicy>,
    series_id: i64,
    rating_limit: Option<i32>,
    start_index: i64,
    limit: i64,
    include_total_count: bool,
) -> AppResult<(Vec<emby_db::models::MediaItemRow>, i32)> {
    next_up_episode_rows_projected(
        state,
        user_id,
        visible_library_ids,
        tag_policy,
        series_id,
        rating_limit,
        start_index,
        limit,
        include_total_count,
        false,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn next_up_episode_rows_projected(
    state: &ApiState,
    user_id: Uuid,
    visible_library_ids: &[i64],
    tag_policy: Option<&crate::routes::access::TagVisibilityPolicy>,
    series_id: i64,
    rating_limit: Option<i32>,
    start_index: i64,
    limit: i64,
    include_total_count: bool,
    lite_projection: bool,
) -> AppResult<(Vec<emby_db::models::MediaItemRow>, i32)> {
    // Emby only populates this feed for an explicitly selected series. It starts
    // after the most recently played regular episode; timestamps rounded to the
    // same second fall back to the earlier episode in series order.
    emby_db::repo::items::get_next_up_for_series_projected(
        &state.db,
        user_id,
        series_id,
        visible_library_ids,
        tag_policy.map(|policy| policy.tags.as_slice()),
        tag_policy.is_some_and(|policy| policy.inclusive),
        rating_limit,
        start_index,
        limit,
        include_total_count,
        lite_projection,
    )
    .await
}

/// Builds Emby's global Next Up fallback. A nonempty `SeriesId` that does not
/// resolve to a Series switches the server into this mode, where each watched
/// show contributes only the episode following its most recently played one.
pub async fn next_up_global_episode_rows(
    state: &ApiState,
    user_id: Uuid,
    visible_library_ids: &[i64],
    tag_policy: Option<&crate::routes::access::TagVisibilityPolicy>,
    rating_limit: Option<i32>,
    start_index: i64,
    limit: i64,
) -> AppResult<(Vec<emby_db::models::MediaItemRow>, i32)> {
    next_up_global_scoped_episode_rows(
        state,
        user_id,
        visible_library_ids,
        None,
        tag_policy,
        rating_limit,
        start_index,
        limit,
        true,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn next_up_global_scoped_episode_rows(
    state: &ApiState,
    user_id: Uuid,
    visible_library_ids: &[i64],
    allowed_series_ids: Option<&[i64]>,
    tag_policy: Option<&crate::routes::access::TagVisibilityPolicy>,
    rating_limit: Option<i32>,
    start_index: i64,
    limit: i64,
    include_total_count: bool,
) -> AppResult<(Vec<emby_db::models::MediaItemRow>, i32)> {
    next_up_global_scoped_episode_rows_projected(
        state,
        user_id,
        visible_library_ids,
        allowed_series_ids,
        tag_policy,
        rating_limit,
        start_index,
        limit,
        include_total_count,
        false,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn next_up_global_scoped_episode_rows_projected(
    state: &ApiState,
    user_id: Uuid,
    visible_library_ids: &[i64],
    allowed_series_ids: Option<&[i64]>,
    tag_policy: Option<&crate::routes::access::TagVisibilityPolicy>,
    rating_limit: Option<i32>,
    start_index: i64,
    limit: i64,
    include_total_count: bool,
    lite_projection: bool,
) -> AppResult<(Vec<emby_db::models::MediaItemRow>, i32)> {
    emby_db::repo::items::get_next_up_global_scoped_projected(
        &state.db,
        user_id,
        visible_library_ids,
        allowed_series_ids,
        tag_policy.map(|policy| policy.tags.as_slice()),
        tag_policy.is_some_and(|policy| policy.inclusive),
        rating_limit,
        start_index,
        limit,
        include_total_count,
        lite_projection,
    )
    .await
}
