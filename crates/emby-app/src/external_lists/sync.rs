use super::*;

use crate::smart_collections::physical_library_ids;

fn truncate_error_message(message: &str, max_chars: usize) -> String {
    let mut out: String = message.chars().take(max_chars).collect();
    if message.chars().count() > max_chars {
        out.push_str("...");
    }
    out
}

pub(super) enum SyncStepError {
    Cancelled,
    Failed(AppError),
}

pub(super) fn ordered_collection_version_ids(
    list: &ExternalListRow,
    persisted_items: &[ExternalListItemRow],
    matched_map: &HashMap<i64, i64>,
) -> Vec<i64> {
    let cap = resolve_max_items(list.max_items);
    let mut ordered_ids = Vec::with_capacity(list.pinned_item_ids.len() + matched_map.len());
    let mut seen = HashSet::with_capacity(list.pinned_item_ids.len() + matched_map.len());
    for &pinned_id in &list.pinned_item_ids {
        if ordered_ids.len() >= cap {
            break;
        }
        if pinned_id > 0 && seen.insert(pinned_id) {
            ordered_ids.push(pinned_id);
        }
    }
    for item in persisted_items {
        if ordered_ids.len() >= cap {
            break;
        }
        if !matches_collection_type(&item.media_type, &list.collection_type) {
            continue;
        }
        if let Some(&version_id) = matched_map.get(&item.id)
            && seen.insert(version_id)
        {
            ordered_ids.push(version_id);
        }
    }
    ordered_ids
}

fn planned_collection_replacement(
    list: &ExternalListRow,
    persisted_items: &[ExternalListItemRow],
    matched_map: &HashMap<i64, i64>,
) -> Option<(i64, Vec<i64>)> {
    if list.output_mode != "collection" {
        return None;
    }
    let collection_id = list.target_collection_id?;
    Some((
        collection_id,
        ordered_collection_version_ids(list, persisted_items, matched_map),
    ))
}

struct RuntimeSyncSnapshot {
    tmdb_api_key: Option<String>,
    tmdb_api_base_override: Option<String>,
    trakt_client_id: Option<String>,
    preferred_language: String,
    has_proxy: bool,
    http_proxy: Option<String>,
}

async fn load_runtime_sync_snapshot(state: &AppState) -> RuntimeSyncSnapshot {
    let (tmdb_api_key, tmdb_api_base_override, preferred_language, http_proxy) = {
        let rt = state.runtime_config.read().await;
        (
            non_empty_config_value(rt.tmdb_api_key.clone()),
            non_empty_config_value(rt.tmdb_api_base_override.clone()),
            non_empty_config_value(rt.preferred_metadata_language.clone())
                .unwrap_or_else(|| "zh-CN".to_owned()),
            non_empty_config_value(rt.http_proxy.clone()),
        )
    };
    RuntimeSyncSnapshot {
        tmdb_api_key,
        tmdb_api_base_override,
        trakt_client_id: None,
        preferred_language,
        has_proxy: http_proxy.is_some(),
        http_proxy,
    }
}

async fn sync_external_list_inner(
    state: &AppState,
    list: &ExternalListRow,
    snap: &mut RuntimeSyncSnapshot,
    cancel_rx: Option<&watch::Receiver<bool>>,
) -> Result<SyncExternalListOutcome, SyncStepError> {
    if is_cancelled(cancel_rx) {
        return Err(SyncStepError::Cancelled);
    }
    let client = http_client(state).await.map_err(SyncStepError::Failed)?;

    let mut fetched_items = match list.provider.as_str() {
        "mdblist" => fetch_mdblist_items(&client, list, snap.has_proxy)
            .await
            .map_err(SyncStepError::Failed)?,
        "tmdb_list" => {
            fetch_tmdb_list_items(
                state,
                &client,
                list,
                snap.tmdb_api_key.as_deref(),
                snap.tmdb_api_base_override.as_deref(),
                snap.has_proxy,
                &snap.preferred_language,
                cancel_rx,
            )
            .await?
        }
        "trakt_list" => {
            let creds = resolve_trakt_credentials(state)
                .await
                .map_err(SyncStepError::Failed)?;
            snap.trakt_client_id = Some(creds.client_id.clone());
            fetch_trakt_list_items(&creds, &client, list, snap.has_proxy, cancel_rx).await?
        }
        other => {
            return Err(SyncStepError::Failed(AppError::ValidationError(format!(
                "不支持的外部榜单来源: {other}"
            ))));
        }
    };

    if is_cancelled(cancel_rx) {
        return Err(SyncStepError::Cancelled);
    }

    let effective_library_ids = physical_library_ids(state, &list.source_library_ids, None, None)
        .await
        .map_err(SyncStepError::Failed)?;

    if matches!(list.provider.as_str(), "mdblist" | "trakt_list") {
        let existing_items = external_lists::list_items(&state.db, list.id)
            .await
            .map_err(SyncStepError::Failed)?;
        merge_existing_enriched_metadata(&mut fetched_items, &existing_items);

        if list.show_missing_items
            && let Some(api_key) = snap.tmdb_api_key.as_deref()
        {
            enrich_missing_mdblist_items(
                state,
                &client,
                list.id,
                &effective_library_ids,
                api_key,
                snap.tmdb_api_base_override.as_deref(),
                snap.has_proxy,
                &snap.preferred_language,
                &mut fetched_items,
                cancel_rx,
            )
            .await?;
        }
    }

    if is_cancelled(cancel_rx) {
        return Err(SyncStepError::Cancelled);
    }

    external_lists::replace_items(&state.db, list.id, &fetched_items)
        .await
        .map_err(SyncStepError::Failed)?;
    let persisted_items = external_lists::list_items(&state.db, list.id)
        .await
        .map_err(SyncStepError::Failed)?;
    let matched_map = external_lists::match_items_to_local_versions(
        &state.db,
        &persisted_items,
        &effective_library_ids,
        VisibilityPolicy::default(),
    )
    .await
    .map_err(SyncStepError::Failed)?;

    let total_entries = persisted_items.len();
    let matched_entries = matched_map.len();
    let replacement = planned_collection_replacement(list, &persisted_items, &matched_map);
    let (list, synced_collection_items) = external_lists::complete_sync_and_replace_collection(
        &state.db,
        list.id,
        "ok",
        None,
        i32::try_from(total_entries).unwrap_or(i32::MAX),
        i32::try_from(matched_entries).unwrap_or(i32::MAX),
        Some(Utc::now()),
        replacement
            .as_ref()
            .map(|(col_id, ids)| (*col_id, ids.as_slice())),
    )
    .await
    .map_err(SyncStepError::Failed)?;

    state.invalidate_media_read_cache().await;

    Ok(SyncExternalListOutcome {
        list,
        total_entries,
        matched_entries,
        synced_collection_items,
    })
}

/// Recompute local matches while holding the same lock as the upstream sync.
pub async fn refresh_local_matches_and_collection_locked(
    state: &AppState,
    list: &ExternalListRow,
    _sync_guard: &tokio::sync::OwnedMutexGuard<()>,
) -> AppResult<SyncExternalListOutcome> {
    let effective_library_ids =
        physical_library_ids(state, &list.source_library_ids, None, None).await?;
    let persisted_items = external_lists::list_items(&state.db, list.id).await?;
    let matched_map = external_lists::match_items_to_local_versions(
        &state.db,
        &persisted_items,
        &effective_library_ids,
        VisibilityPolicy::default(),
    )
    .await?;
    let cap = resolve_max_items(list.max_items);
    let eligible_items: Vec<ExternalListItemRow> = persisted_items
        .into_iter()
        .filter(|item| matches_collection_type(&item.media_type, &list.collection_type))
        .take(cap)
        .collect();
    let total_entries = eligible_items.len();
    let matched_entries = eligible_items
        .iter()
        .filter(|item| matched_map.contains_key(&item.id))
        .count();
    let replacement = if list.last_synced_at.is_some() {
        planned_collection_replacement(list, &eligible_items, &matched_map)
    } else {
        None
    };
    let (list, synced_collection_items) = external_lists::complete_sync_and_replace_collection(
        &state.db,
        list.id,
        &list.last_sync_status,
        list.last_error.as_deref(),
        i32::try_from(total_entries).unwrap_or(i32::MAX),
        i32::try_from(matched_entries).unwrap_or(i32::MAX),
        None,
        replacement
            .as_ref()
            .map(|(col_id, ids)| (*col_id, ids.as_slice())),
    )
    .await?;

    Ok(SyncExternalListOutcome {
        list,
        total_entries,
        matched_entries,
        synced_collection_items,
    })
}

pub async fn sync_external_list(
    state: &AppState,
    list_id: i64,
) -> AppResult<SyncExternalListOutcome> {
    sync_external_list_cancelable(state, list_id, None)
        .await?
        .ok_or_else(|| AppError::ServiceUnavailable("External list sync cancelled".into()))
}

async fn sync_external_list_cancelable(
    state: &AppState,
    list_id: i64,
    cancel_rx: Option<&watch::Receiver<bool>>,
) -> AppResult<Option<SyncExternalListOutcome>> {
    let lock = sync_lock_for_list(list_id);
    let _guard = lock.lock().await;
    if is_cancelled(cancel_rx) {
        return Ok(None);
    }

    let list = external_lists::get_by_id(&state.db, list_id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("外部榜单 {list_id} 不存在")))?;
    let mut snap = load_runtime_sync_snapshot(state).await;

    match sync_external_list_inner(state, &list, &mut snap, cancel_rx).await {
        Ok(outcome) => Ok(Some(outcome)),
        Err(SyncStepError::Cancelled) => Ok(None),
        Err(SyncStepError::Failed(err)) => {
            // A failure can occur after persisted items were replaced.
            state.invalidate_media_read_cache().await;
            let mut secrets: Vec<&str> = Vec::new();
            if let Some(key) = snap.tmdb_api_key.as_deref() {
                secrets.push(key);
            }
            if let Some(trakt_key) = snap.trakt_client_id.as_deref() {
                secrets.push(trakt_key);
            }
            if let Some(proxy) = snap.http_proxy.as_deref() {
                secrets.push(proxy);
            }
            let redacted = redact_error_secrets(&err.to_string(), &secrets);
            let err_msg = truncate_error_message(&redacted, MAX_ERROR_MESSAGE_CHARS);
            if let Err(status_err) = external_lists::update_sync_status(
                &state.db,
                list.id,
                "error",
                Some(&err_msg),
                list.total_entries,
                list.matched_entries,
                None,
            )
            .await
            {
                warn!(
                    list_id = list.id,
                    %status_err,
                    "Failed to record external list sync error status"
                );
            }
            Err(err)
        }
    }
}

pub async fn sync_due_external_lists_cancelable(
    state: &AppState,
    cancel_rx: Option<&watch::Receiver<bool>>,
) -> AppResult<(usize, usize)> {
    let due_lists = external_lists::list_due_for_refresh(&state.db, Utc::now()).await?;
    let mut succeeded = 0usize;
    let mut failed = 0usize;

    for list in due_lists {
        if is_cancelled(cancel_rx) {
            info!(
                succeeded,
                failed, "Cancelled scheduled external list sync between lists"
            );
            break;
        }
        match sync_external_list_cancelable(state, list.id, cancel_rx).await {
            Ok(Some(outcome)) => {
                succeeded += 1;
                info!(
                    list_id = list.id,
                    name = %list.name,
                    total = outcome.total_entries,
                    matched = outcome.matched_entries,
                    "Synced due external list"
                );
            }
            Ok(None) => {
                info!(
                    list_id = list.id,
                    name = %list.name,
                    "Cancelled scheduled external list sync"
                );
                break;
            }
            Err(error) => {
                failed += 1;
                warn!(
                    list_id = list.id,
                    name = %list.name,
                    %error,
                    "Failed to sync due external list"
                );
            }
        }
    }

    Ok((succeeded, failed))
}
