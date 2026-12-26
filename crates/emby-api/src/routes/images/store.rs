use super::*;
use emby_app::image_store::{ImageDimensions, ImageStoreContext};
use emby_core::state::AppState;

pub(super) use crate::routes::library::stable_tag;

impl ImageStoreContext for ApiState {
    fn app_state(&self) -> &AppState {
        &self.inner
    }

    async fn validate_image(&self, body: bytes::Bytes) -> AppResult<ImageDimensions> {
        let permit = self.acquire_image_render_permit().await?;
        emby_app::image_store::validate_and_measure_image(body, permit).await
    }
}

pub(super) async fn resolve_image_owner_result(state: &ApiState, id: i64) -> AppResult<ImageOwner> {
    let not_found = || AppError::NotFound(format!("Item or library {id} not found"));
    match resolve_media_resource_kind_cached(&state.inner, id).await? {
        Some(emby_core::state::MediaResourceKind::MediaVersion) => {
            let entity_id = emby_db::repo::items::entity_id_for_version(&state.db, id)
                .await?
                .ok_or_else(not_found)?;
            Ok(ImageOwner {
                storage_type: "Entity",
                storage_id: entity_id,
            })
        }
        Some(emby_core::state::MediaResourceKind::Library) => Ok(ImageOwner {
            storage_type: "Library",
            storage_id: id,
        }),
        Some(emby_core::state::MediaResourceKind::Collection) => Ok(ImageOwner {
            storage_type: "Collection",
            storage_id: id,
        }),
        Some(emby_core::state::MediaResourceKind::Genre) => Ok(ImageOwner {
            storage_type: "Genre",
            storage_id: id,
        }),
        Some(emby_core::state::MediaResourceKind::Person) => Ok(ImageOwner {
            storage_type: "Person",
            storage_id: id,
        }),
        Some(emby_core::state::MediaResourceKind::Playlist) | None => Err(not_found()),
    }
}

pub(super) async fn resolve_image_owner_from_str(
    state: &ApiState,
    id: &str,
) -> AppResult<ImageOwner> {
    if let Some(parsed) = parse_media_id(id) {
        return resolve_image_owner_result(state, parsed).await;
    }
    if let Some(person) = emby_db::repo::people::get_by_identity(&state.db, id).await? {
        return Ok(ImageOwner {
            storage_type: "Person",
            storage_id: person.id,
        });
    }
    Err(AppError::ValidationError("Invalid item ID".into()))
}

pub(super) fn parse_image_owner_id(id: &str) -> AppResult<i64> {
    parse_media_id(id).ok_or_else(|| AppError::ValidationError("Invalid item ID".into()))
}

pub(super) async fn require_image_owner_access(
    state: &ApiState,
    user_id: Uuid,
    is_admin: bool,
    id: i64,
) -> AppResult<ImageOwner> {
    let kind = resolve_media_resource_kind_cached(&state.inner, id).await?;
    require_image_owner_access_for_kind(state, user_id, is_admin, id, kind).await
}

pub(super) async fn require_image_owner_access_for_kind(
    state: &ApiState,
    user_id: Uuid,
    is_admin: bool,
    id: i64,
    kind: Option<emby_core::state::MediaResourceKind>,
) -> AppResult<ImageOwner> {
    let not_found = || AppError::NotFound(format!("Item or library {id} not found"));
    match kind {
        Some(emby_core::state::MediaResourceKind::MediaVersion) => {
            let item = emby_db::repo::items::get_by_id(&state.db, id)
                .await?
                .ok_or_else(not_found)?;
            let allowed = if user_id.is_nil() {
                can_access_library(state, user_id, item.library_id).await?
            } else {
                match crate::routes::access::require_item_row_access(&state.inner, user_id, &item)
                    .await
                {
                    Ok(()) => true,
                    Err(AppError::NotFound(_)) => false,
                    Err(error) => return Err(error),
                }
            };
            if allowed {
                Ok(ImageOwner {
                    storage_type: "Entity",
                    storage_id: item.entity_id,
                })
            } else {
                Err(not_found())
            }
        }
        Some(emby_core::state::MediaResourceKind::Library) => {
            if can_access_library(state, user_id, id).await? {
                Ok(ImageOwner {
                    storage_type: "Library",
                    storage_id: id,
                })
            } else {
                Err(not_found())
            }
        }
        Some(emby_core::state::MediaResourceKind::Collection) => {
            let collection = emby_db::repo::collections::get_by_id(&state.db, id)
                .await?
                .ok_or_else(not_found)?;
            if is_admin || user_id.is_nil() || collection.user_id == Some(user_id) {
                return Ok(ImageOwner {
                    storage_type: "Collection",
                    storage_id: id,
                });
            }
            if collection.user_id.is_none() {
                let access =
                    crate::routes::access::UserAccessContext::for_user(&state.inner, user_id)
                        .await?;
                if access.is_admin {
                    return Ok(ImageOwner {
                        storage_type: "Collection",
                        storage_id: id,
                    });
                }
                if access.visible_library_ids.is_empty() {
                    return Err(not_found());
                }
                if let Some(ext_list) =
                    emby_db::repo::external_lists::get_by_target_collection_id(&state.db, id)
                        .await?
                {
                    if crate::routes::external_lists::external_collection_scope(
                        state,
                        user_id,
                        is_admin,
                        &collection,
                        &ext_list.source_library_ids,
                        &access,
                    )
                    .await?
                    .is_some()
                    {
                        return Ok(ImageOwner {
                            storage_type: "Collection",
                            storage_id: id,
                        });
                    }
                    return Err(not_found());
                }
                let browse = emby_db::repo::collections::browse_page(
                    &state.db,
                    &emby_db::repo::collections::CollectionBrowseQuery {
                        viewer_user_id: user_id,
                        is_admin: false,
                        visible_library_ids: &access.visible_library_ids,
                        policy: access.visibility_policy(),
                        collection_ids: &[id],
                        requested_item_ids: &[],
                        exclude_tokens: &[],
                        include_user_data: false,
                        is_favorite: None,
                        search_term: None,
                        enable_chinese_search: false,
                        enable_pinyin_sort: false,
                        name_starts_with: None,
                        name_starts_with_or_greater: None,
                        name_less_than: None,
                        sort_by: None,
                        sort_order: None,
                        start_index: 0,
                        limit: Some(0),
                    },
                )
                .await?;
                if browse.total_count > 0 {
                    return Ok(ImageOwner {
                        storage_type: "Collection",
                        storage_id: id,
                    });
                }
            }
            Err(not_found())
        }
        Some(emby_core::state::MediaResourceKind::Genre) => Ok(ImageOwner {
            storage_type: "Genre",
            storage_id: id,
        }),
        Some(
            emby_core::state::MediaResourceKind::Playlist
            | emby_core::state::MediaResourceKind::Person,
        )
        | None => Err(not_found()),
    }
}
