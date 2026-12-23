use super::*;
use emby_app::image_store::{ImageDimensions, ImageStoreContext};
use emby_core::state::AppState;

pub(super) use crate::routes::library::stable_tag;

impl ImageStoreContext for ApiState {
    fn app_state(&self) -> &AppState {
        &self.inner
    }

    async fn validate_image(&self, body: &[u8]) -> AppResult<ImageDimensions> {
        let _render_permit = self
            .acquire_image_render_permit()
            .await
            .map_err(|error| AppError::InternalError(error.to_string()))?;
        emby_app::image_store::validate_and_measure_image(body).await
    }
}

pub(super) async fn resolve_image_owner_result(state: &ApiState, id: i64) -> AppResult<ImageOwner> {
    let not_found = || AppError::NotFound(format!("Item or library {id} not found"));
    match resolve_media_resource_kind_cached(&state.inner, id).await? {
        Some(emby_core::state::MediaResourceKind::MediaVersion) => {
            let item = emby_db::repo::items::get_by_id(&state.db, id)
                .await?
                .ok_or_else(not_found)?;
            Ok(ImageOwner {
                storage_type: "Entity",
                storage_id: item.entity_id,
                item_id: Some(id),
            })
        }
        Some(emby_core::state::MediaResourceKind::Library) => Ok(ImageOwner {
            storage_type: "Library",
            storage_id: id,
            item_id: None,
        }),
        Some(emby_core::state::MediaResourceKind::Collection) => Ok(ImageOwner {
            storage_type: "Collection",
            storage_id: id,
            item_id: None,
        }),
        Some(emby_core::state::MediaResourceKind::Genre) => Ok(ImageOwner {
            storage_type: "Genre",
            storage_id: id,
            item_id: None,
        }),
        Some(emby_core::state::MediaResourceKind::Person) => Ok(ImageOwner {
            storage_type: "Person",
            storage_id: id,
            item_id: None,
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
            item_id: None,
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
    id: i64,
) -> AppResult<ImageOwner> {
    let not_found = || AppError::NotFound(format!("Item or library {id} not found"));
    let kind = resolve_media_resource_kind_cached(&state.inner, id).await?;

    match kind {
        Some(emby_core::state::MediaResourceKind::MediaVersion) => {
            let item = emby_db::repo::items::get_by_id(&state.db, id)
                .await?
                .ok_or_else(not_found)?;
            if can_access_library(state, user_id, item.library_id).await? {
                Ok(ImageOwner {
                    storage_type: "Entity",
                    storage_id: item.entity_id,
                    item_id: Some(id),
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
                    item_id: None,
                })
            } else {
                Err(not_found())
            }
        }
        Some(emby_core::state::MediaResourceKind::Collection) => {
            let collection = emby_db::repo::collections::get_by_id(&state.db, id)
                .await?
                .ok_or_else(not_found)?;
            if user_id.is_nil()
                || collection.user_id.is_none()
                || collection.user_id == Some(user_id)
            {
                Ok(ImageOwner {
                    storage_type: "Collection",
                    storage_id: id,
                    item_id: None,
                })
            } else {
                Err(not_found())
            }
        }
        Some(emby_core::state::MediaResourceKind::Genre) => Ok(ImageOwner {
            storage_type: "Genre",
            storage_id: id,
            item_id: None,
        }),
        Some(
            emby_core::state::MediaResourceKind::Playlist
            | emby_core::state::MediaResourceKind::Person,
        )
        | None => Err(not_found()),
    }
}
