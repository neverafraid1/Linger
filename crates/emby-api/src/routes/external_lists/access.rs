use super::*;

/// Shared authorization check for collection-mode external lists, matching
/// `collections::browse_page` visibility semantics so restricted users with
/// zero visible items / libraries cannot enumerate hidden collection charts.
pub(crate) async fn external_collection_scope(
    state: &ApiState,
    user_id: Uuid,
    is_admin: bool,
    collection: &emby_db::models::CollectionRow,
    source_ids: &[i64],
    access: &UserAccessContext,
) -> AppResult<Option<Vec<i64>>> {
    let col_id = collection.id;
    let admin = is_admin || access.is_admin;
    if !admin && collection.user_id.is_some_and(|owner| owner != user_id) {
        return Ok(None);
    }
    let visible =
        emby_app::smart_collections::visible_physical_library_ids(state, source_ids, access)
            .await?;
    if admin {
        return Ok(Some(visible));
    }
    if visible.is_empty() {
        return Ok(None);
    }
    let page = emby_db::repo::collections::browse_page(
        &state.db,
        &emby_db::repo::collections::CollectionBrowseQuery {
            viewer_user_id: user_id,
            is_admin: false,
            visible_library_ids: &access.visible_library_ids,
            policy: access.visibility_policy(),
            collection_ids: &[col_id],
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
    Ok((page.total_count > 0).then_some(visible))
}

/// Single authoritative ACL gate for external-list virtual item detail reads
/// and proxied poster/backdrop serving.
pub(crate) async fn can_access_external_list_virtual_item(
    state: &ApiState,
    user_id: Uuid,
    is_admin: bool,
    list: &emby_db::repo::external_lists::ExternalListAccess,
) -> AppResult<bool> {
    if !list.show_missing_items {
        return Ok(false);
    }
    match list.output_mode.as_str() {
        "virtual_library" => {
            let Some(lib_id) = list.target_library_id else {
                return Ok(false);
            };
            can_access_library(state, user_id, lib_id).await
        }
        "collection" => {
            let Some(id) = list.target_collection_id else {
                return Ok(false);
            };
            let Some(collection) = emby_db::repo::collections::get_by_id(&state.db, id).await?
            else {
                return Ok(false);
            };
            let access = UserAccessContext::load(state, user_id).await?;
            if is_admin || access.is_admin {
                return Ok(true);
            }
            Ok(external_collection_scope(
                state,
                user_id,
                is_admin,
                &collection,
                &list.source_library_ids,
                &access,
            )
            .await?
            .is_some())
        }
        _ => Ok(false),
    }
}
