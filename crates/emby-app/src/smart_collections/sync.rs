use std::sync::OnceLock;

use emby_core::{
    concurrency::KeyedAsyncLocks,
    error::AppResult,
    virtual_library::{VirtualLibraryConfig, VirtualLibraryMode, VirtualWatchedFilter},
};
use emby_db::repo::items::ItemQuery;
use serde_json::Value;

use super::{rules::apply_rules, scope::physical_library_ids};

static SMART_COLLECTION_SYNC_LOCKS: OnceLock<KeyedAsyncLocks<i64>> = OnceLock::new();

pub async fn lock_smart_collection_sync(collection_id: i64) -> tokio::sync::OwnedMutexGuard<()> {
    SMART_COLLECTION_SYNC_LOCKS
        .get_or_init(KeyedAsyncLocks::default)
        .lock_for(collection_id)
        .lock_owned()
        .await
}

pub fn parse_smart_collection_config(raw: &Value) -> VirtualLibraryConfig {
    serde_json::from_value::<VirtualLibraryConfig>(raw.clone())
        .unwrap_or_default()
        .normalized()
}

const DEFAULT_SMART_COLLECTION_MAX_ITEMS: i64 = 200;
const MAX_SMART_COLLECTION_MAX_ITEMS: i64 = 500;

pub async fn evaluate_smart_collection_matched_ids(
    state: &emby_core::state::AppState,
    collection_id: i64,
    collection_type: &str,
    config: &VirtualLibraryConfig,
) -> AppResult<Vec<i64>> {
    let effective_source_ids = physical_library_ids(
        state,
        &config.source_library_ids,
        None,
        Some(collection_type),
    )
    .await?;
    if effective_source_ids.is_empty() {
        return Ok(Vec::new());
    }
    let effective_max_items = config
        .max_items
        .unwrap_or(DEFAULT_SMART_COLLECTION_MAX_ITEMS)
        .clamp(1, MAX_SMART_COLLECTION_MAX_ITEMS);
    let mut eval_config = config.clone();
    eval_config.mode = VirtualLibraryMode::Rules;
    eval_config.watched_filter = VirtualWatchedFilter::Any;
    eval_config.max_items = Some(effective_max_items);
    let mut query = ItemQuery {
        user_id: None,
        start_index: 0,
        limit: Some(effective_max_items),
        collapse_media_versions: true,
        skip_total_count: true,
        ..Default::default()
    };
    apply_rules(
        state,
        collection_id,
        collection_type,
        &eval_config,
        effective_source_ids,
        None,
        &mut query,
        false,
    )
    .await?;
    emby_db::repo::items::query_ordered_version_ids(&state.db, &query).await
}

pub async fn sync_smart_collection_members_locked(
    state: &emby_core::state::AppState,
    collection_id: i64,
    collection_type: &str,
    config: &VirtualLibraryConfig,
    _guard: &tokio::sync::OwnedMutexGuard<()>,
) -> AppResult<i32> {
    let ordered_version_ids =
        evaluate_smart_collection_matched_ids(state, collection_id, collection_type, config)
            .await?;

    let synced = emby_db::repo::collections::replace_items_ordered(
        &state.db,
        collection_id,
        &ordered_version_ids,
    )
    .await?;
    let matched_count = i32::try_from(synced).unwrap_or(i32::MAX);
    emby_db::repo::smart_collections::update_sync_stats(
        &state.db,
        collection_id,
        matched_count,
        chrono::Utc::now(),
    )
    .await?;
    state.invalidate_media_read_cache().await;
    Ok(matched_count)
}

/// Re-evaluate and synchronize all rule-based smart collections (`BoxSet`s),
/// returning the number of successfully synchronized collections.
pub async fn refresh_all_smart_collections(state: &emby_core::state::AppState) -> AppResult<usize> {
    let rows = emby_db::repo::smart_collections::list_all(&state.db).await?;
    let mut refreshed = 0usize;
    for row in rows {
        let sync_guard = lock_smart_collection_sync(row.collection_id).await;
        let Some(current) =
            emby_db::repo::smart_collections::get_by_collection_id(&state.db, row.collection_id)
                .await?
        else {
            continue;
        };
        let config = parse_smart_collection_config(&current.config);
        match sync_smart_collection_members_locked(
            state,
            current.collection_id,
            &current.collection_type,
            &config,
            &sync_guard,
        )
        .await
        {
            Ok(_) => refreshed += 1,
            Err(error) => {
                tracing::warn!(
                    collection_id = current.collection_id,
                    name = %current.name,
                    %error,
                    "Failed to refresh smart collection"
                );
            }
        }
    }
    Ok(refreshed)
}
