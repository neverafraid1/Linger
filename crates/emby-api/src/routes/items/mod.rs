//! ItemsService + UserLibraryService route handlers.

mod delete;
mod download;
mod dto;
mod hierarchy;
mod parent;
mod people;
mod projection;
mod query;
mod update;
mod user_data;

#[cfg(test)]
mod tests;

use axum::{
    Router,
    routing::{any, get, post},
};

use crate::router::fallback_handler;
use crate::state::ApiState;

pub(crate) use dto::rows_to_list_dtos_with_server_id;
pub use dto::{
    display_media_source_name, normalize_media_streams, row_to_dto, row_to_dto_with_server_id,
};
pub use hierarchy::{
    ItemListOptions, attach_tv_folder_metadata, attach_tv_folder_metadata_for_projection,
    finalize_item_list, next_up_episode_rows, next_up_episode_rows_projected,
    next_up_global_episode_rows, next_up_global_scoped_episode_rows,
    next_up_global_scoped_episode_rows_projected,
};
pub(crate) use hierarchy::{
    ListUserData, can_use_lite_projection_for, sort_media_rows_by_requested_ids,
};
pub use parent::apply_parent_or_library_filter;
pub(crate) use parent::{ResolvedParent, apply_parent_or_library_filter_detailed};
pub use people::{
    PersonRecord, find_person_item_dto_for_user, find_person_record_for_user, public_person_id,
};
pub(crate) use people::{person_record_from_stored, person_record_to_dto};
pub use projection::{
    ItemProjection, apply_image_options_to_values, project_item_dto,
    project_item_dto_with_image_options, project_items_with_image_options,
};
pub(crate) use query::{
    BulkMediaIdsQuery, ResumePage, catalog_cache_key_fragment, csv_media_ids, empty_items_value,
    favorite_filter, get_instant_mix, item_type_filters, latest_item_types, paged_items_value,
    played_filter, resumable_filter, resume_item_page,
};
pub(crate) use user_data::{apply_download_capability, attach_user_data_with_access};
pub use user_data::{
    apply_user_download_policy_to_items, attach_user_data, attach_user_data_to_items,
    default_user_data_json, default_user_data_with_favorite, played_percentage, user_data_json,
};

use delete::{
    bulk_delete_items, bulk_delete_items_post, delete_item, delete_item_version, get_delete_info,
};
use download::{download_item, file_item};
use hierarchy::get_user_root;
use query::{
    get_critic_reviews, get_intros, get_item_counts, get_item_prefixes, get_items_intros,
    get_latest_items, get_local_trailers, get_resume_items, get_search_hints, get_special_features,
    get_user_item, get_user_items, leave_shared_item, make_item_private, make_item_public,
    query_items, update_items_access,
};
use update::update_item_handler;
use user_data::{
    favorite_get_not_found, hide_from_resume, item_rating, mark_favorite, unmark_favorite,
};

pub fn router() -> Router<ApiState> {
    Router::new()
        .route("/Items", get(query_items).delete(bulk_delete_items))
        .route("/Search/Hints", any(get_search_hints))
        .route("/Items/Counts", get(get_item_counts))
        .route("/Items/Prefixes", get(get_item_prefixes))
        .route("/Items/Intros", get(get_items_intros))
        .route("/Items/Access", post(update_items_access))
        .route("/Items/Shared/Leave", post(leave_shared_item))
        .route("/Items/Delete", post(bulk_delete_items_post))
        .route(
            "/Items/{id}",
            get(fallback_handler)
                .head(fallback_handler)
                .post(update_item_handler)
                .delete(delete_item),
        )
        .route("/Items/{id}/CriticReviews", get(get_critic_reviews))
        .route("/Items/{id}/Delete", post(delete_item))
        .route("/Items/{id}/DeleteVersion", post(delete_item_version))
        .route("/Items/{id}/DeleteInfo", get(get_delete_info))
        .route("/Items/{id}/InstantMix", get(get_instant_mix))
        .route("/Items/{id}/MakePrivate", post(make_item_private))
        .route("/Items/{id}/MakePublic", post(make_item_public))
        .route("/Items/{id}/Download", get(download_item))
        .route("/Items/{id}/File", get(file_item))
        // UserLibraryService
        .route("/Users/{user_id}/Items", get(get_user_items))
        .route("/Users/{user_id}/Items/Latest", get(get_latest_items))
        .route("/Users/{user_id}/Items/Resume", get(get_resume_items))
        .route("/Users/{user_id}/Items/Root", get(get_user_root))
        .route("/Users/{user_id}/Items/{id}", get(get_user_item))
        .route(
            "/Users/{user_id}/FavoriteItems/{id}",
            get(favorite_get_not_found)
                .post(mark_favorite)
                .delete(unmark_favorite),
        )
        .route(
            "/Users/{user_id}/FavoriteItems/{id}/Delete",
            post(unmark_favorite),
        )
        .route(
            "/Users/{user_id}/Items/{id}/LocalTrailers",
            get(get_local_trailers),
        )
        .route(
            "/Users/{user_id}/Items/{id}/SpecialFeatures",
            get(get_special_features),
        )
        .route("/Users/{user_id}/Items/{id}/Intros", get(get_intros))
        .route(
            "/Users/{user_id}/Items/{id}/HideFromResume",
            post(hide_from_resume),
        )
        .route(
            "/Users/{user_id}/Items/{id}/Rating",
            post(item_rating).delete(item_rating),
        )
        .route(
            "/Users/{user_id}/Items/{id}/Rating/Delete",
            post(item_rating),
        )
}
