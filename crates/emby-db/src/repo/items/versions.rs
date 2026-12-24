//! Canonical entity identity resolution, presentation grouping, and hierarchy merging.
//!
//! # Global Lock Hierarchy
//! Every write transaction touching `media_versions`, `media_presentations`,
//! `media_entities`, and content-addressed user/curation tables MUST obey this
//! strict total order to prevent AB-BA deadlocks (including PostgreSQL's
//! implicit foreign-key `FOR KEY SHARE` locks):
//! 1. Transaction-scoped advisory locks (strictly BEFORE any row locks):
//!    - 1a: `source-group:{library_id}:{item_type}:{source_group}`
//!    - 1b: `presentation:{presentation_id}` (ascending UUID order if multiple)
//!    - 1c: `{library_id}:{item_type}:{provider}:{external_id}` (ascending order)
//!    - 1d: `udk:{scope}` cross-library key scopes (ascending order, Enrich only)
//! 2. Row locks strictly bottom-up, ascending by `id`:
//!    - Replacement inserts take `FOR KEY SHARE` on the library before 2a
//!      to serialize with library deletion and its cascading writes.
//!    - 2a: `media_versions` (`ORDER BY id`, including FK parent/series/season
//!      version rows with `FOR SHARE` alongside mutated versions with `FOR UPDATE`)
//!    - 2b: `media_presentations` (`ORDER BY id FOR UPDATE`)
//!    - 2c: `media_entities` (`ORDER BY id FOR UPDATE` or `FOR SHARE`)
//! 3. Content-addressed state & container tables, strictly AFTER Tier 2:
//!    - 3a: `user_item_data` (`ORDER BY user_id, data_key`)
//!    - 3b: `collections` (`ORDER BY id`) -> `collection_items` (`ORDER BY collection_id, data_key`)
//!    - 3c: `playlists` (`ORDER BY id`) -> `playlist_items` (`ORDER BY playlist_id, entry_id`)

use emby_core::error::{AppError, AppResult};
use serde_json::Value as JsonValue;
use sqlx::{PgPool, Postgres, Transaction};
use std::collections::{BTreeMap, HashMap, HashSet};

pub(super) async fn lock_source_group(
    transaction: &mut Transaction<'_, Postgres>,
    library_id: i64,
    item_type: &str,
    source_group: &str,
) -> AppResult<()> {
    let lock_key = format!("source-group:{library_id}:{item_type}:{source_group}");
    crate::repo::lock_text_advisory_tx(transaction, &lock_key).await?;
    Ok(())
}

pub(super) async fn lock_presentation(
    transaction: &mut Transaction<'_, Postgres>,
    presentation_id: i64,
) -> AppResult<()> {
    crate::repo::lock_text_advisory_tx(transaction, &format!("presentation:{presentation_id}"))
        .await?;
    Ok(())
}

pub(super) async fn lock_provider_identities(
    transaction: &mut Transaction<'_, Postgres>,
    library_id: i64,
    item_type: &str,
    identities: &[(String, String)],
) -> AppResult<()> {
    let mut lock_identities = identities.to_vec();
    lock_identities.sort();
    lock_identities.dedup();
    for (provider, external_id) in &lock_identities {
        let lock_key = format!("{library_id}:{item_type}:{provider}:{external_id}");
        crate::repo::lock_text_advisory_tx(transaction, &lock_key).await?;
    }
    Ok(())
}

/// Acquires `source-group` (if present) and `presentation` advisory locks for
/// `version_id` BEFORE any row locks, retrying if a concurrent split moves
/// `version_id` into a new presentation while waiting.
pub(super) async fn lock_version_scope_advisory(
    transaction: &mut Transaction<'_, Postgres>,
    version_id: i64,
) -> AppResult<(i64, i64, String, bool)> {
    let mut locked_source_group: Option<String> = None;
    let mut locked_presentation: Option<i64> = None;

    for _ in 0..4 {
        let (presentation_id, library_id, item_type, source_group, is_synthetic): (
            i64,
            i64,
            String,
            Option<String>,
            bool,
        ) = sqlx::query_as(
            r#"SELECT version.presentation_id,
                      version.library_id,
                      entity.type,
                      presentation.source_group,
                      version.is_synthetic
                 FROM media_versions version
                 JOIN media_presentations presentation ON presentation.id = version.presentation_id
                 JOIN media_entities entity ON entity.id = version.entity_id
                WHERE version.id = $1"#,
        )
        .bind(version_id)
        .fetch_one(&mut **transaction)
        .await?;

        let normalized_group = source_group
            .as_deref()
            .map(str::trim)
            .filter(|group| !group.is_empty())
            .map(str::to_owned);

        if locked_presentation == Some(presentation_id) && locked_source_group == normalized_group {
            return Ok((presentation_id, library_id, item_type, is_synthetic));
        }

        if let Some(group) = normalized_group.as_deref()
            && locked_source_group.as_deref() != Some(group)
        {
            lock_source_group(transaction, library_id, &item_type, group).await?;
            locked_source_group = Some(group.to_owned());
        }
        if locked_presentation != Some(presentation_id) {
            lock_presentation(transaction, presentation_id).await?;
            locked_presentation = Some(presentation_id);
        }
    }

    Err(AppError::InternalError(
        "Media version presentation changed repeatedly while acquiring locks".into(),
    ))
}

/// Lock a mixed set of `media_versions` rows in strictly ascending UUID order
/// (`FOR UPDATE` for `update_ids`, `FOR SHARE` for `share_only_ids` such as
/// parent/series/season FK targets). Grouping contiguous runs of equal strength
/// guarantees ascending lock acquisition order without lock-upgrade cycles.
pub(super) async fn lock_versions_ordered_mixed(
    transaction: &mut Transaction<'_, Postgres>,
    update_ids: &[i64],
    share_only_ids: &[i64],
) -> AppResult<Vec<(i64, i64)>> {
    let mut plan: BTreeMap<i64, bool> = BTreeMap::new();
    for &id in share_only_ids {
        plan.entry(id).or_insert(false);
    }
    for &id in update_ids {
        plan.insert(id, true);
    }
    if plan.is_empty() {
        return Ok(Vec::new());
    }

    let mut locked = Vec::with_capacity(plan.len());
    let mut iter = plan.into_iter().peekable();
    while let Some((first_id, needs_update)) = iter.next() {
        let mut batch = vec![first_id];
        while let Some(&(_, next_update)) = iter.peek() {
            if next_update != needs_update {
                break;
            }
            if let Some((next_id, _)) = iter.next() {
                batch.push(next_id);
            }
        }
        let sql = if needs_update {
            "SELECT id, presentation_id FROM media_versions WHERE id = ANY($1) ORDER BY id FOR UPDATE"
        } else {
            "SELECT id, presentation_id FROM media_versions WHERE id = ANY($1) ORDER BY id FOR SHARE"
        };
        let rows: Vec<(i64, i64)> = sqlx::query_as(sql)
            .bind(&batch)
            .fetch_all(&mut **transaction)
            .await?;
        locked.extend(rows);
    }
    Ok(locked)
}

pub(super) async fn lock_presentations_ordered(
    transaction: &mut Transaction<'_, Postgres>,
    presentation_ids: &[i64],
) -> AppResult<Vec<i64>> {
    let mut ids = presentation_ids.to_vec();
    ids.sort_unstable();
    ids.dedup();
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let locked = sqlx::query_scalar::<_, i64>(
        "SELECT id FROM media_presentations WHERE id = ANY($1) ORDER BY id FOR UPDATE",
    )
    .bind(&ids)
    .fetch_all(&mut **transaction)
    .await?;
    Ok(locked)
}

pub(super) async fn lock_entities_ordered(
    transaction: &mut Transaction<'_, Postgres>,
    entity_ids: &[i64],
) -> AppResult<Vec<i64>> {
    let mut ids = entity_ids.to_vec();
    ids.sort_unstable();
    ids.dedup();
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let locked = sqlx::query_scalar::<_, i64>(
        "SELECT id FROM media_entities WHERE id = ANY($1) ORDER BY id FOR UPDATE",
    )
    .bind(&ids)
    .fetch_all(&mut **transaction)
    .await?;
    Ok(locked)
}

/// After locking the entities, verify no new sibling can be selected for a
/// deferred primary-version FK check without a prior version lock.
pub(super) async fn version_membership_locked(
    tx: &mut Transaction<'_, Postgres>,
    entities: &[i64],
    locked: &[i64],
) -> AppResult<bool> {
    Ok(sqlx::query_scalar(
        r#"SELECT NOT EXISTS (
               SELECT 1 FROM media_versions
               WHERE entity_id = ANY($1) AND NOT (id = ANY($2))
           )"#,
    )
    .bind(entities)
    .bind(locked)
    .fetch_one(&mut **tx)
    .await?)
}

#[derive(sqlx::FromRow)]
pub(super) struct LockedVersion {
    pub(super) id: i64,
    pub(super) presentation_id: i64,
    pub(super) entity_id: i64,
    pub(super) run_time_ticks: Option<i64>,
    pub(super) path: Option<String>,
}

/// Lock requested rows directly as well as their siblings. A requested row
/// may move while the statement waits. Include replacement FK targets in
/// the same ordered pass.
pub(super) async fn lock_version_families(
    tx: &mut Transaction<'_, Postgres>,
    ids: &[i64],
    parent_ids: &[i64],
) -> AppResult<Vec<LockedVersion>> {
    Ok(sqlx::query_as(
        r#"SELECT id, presentation_id, entity_id, run_time_ticks, path
           FROM media_versions
           WHERE id = ANY($1) OR id = ANY($2)
              OR entity_id = ANY(ARRAY(SELECT entity_id FROM media_versions WHERE id = ANY($1)))
           ORDER BY id FOR UPDATE"#,
    )
    .bind(ids)
    .bind(parent_ids)
    .fetch_all(&mut **tx)
    .await?)
}

/// Clearing a runtime or moving a primary can promote any sibling. Lock the
/// full source set in version order and retry if membership grew while waiting.
pub(super) async fn begin_version_change(
    pool: &PgPool,
    ids: &[i64],
) -> AppResult<Transaction<'static, Postgres>> {
    loop {
        let mut tx = pool.begin().await?;
        let versions = lock_version_families(&mut tx, ids, &[]).await?;
        let locked: Vec<_> = versions.iter().map(|v| v.id).collect();
        let presentations: Vec<_> = versions.iter().map(|v| v.presentation_id).collect();
        let entities: Vec<_> = versions.iter().map(|v| v.entity_id).collect();
        lock_presentations_ordered(&mut tx, &presentations).await?;
        lock_entities_ordered(&mut tx, &entities).await?;
        if version_membership_locked(&mut tx, &entities, &locked).await? {
            return Ok(tx);
        }
        tx.rollback().await?;
    }
}

/// Clone only the local hierarchy shell when a presentation resolves to a
/// conflicting trusted identity. Scraped fields and provider mappings remain
/// canonical and are filled by the incoming metadata update.
pub(super) async fn create_provisional_entity(
    transaction: &mut Transaction<'_, Postgres>,
    source_entity_id: i64,
) -> AppResult<i64> {
    sqlx::query_scalar(
        r#"INSERT INTO media_entities (
               name, sort_name, type, parent_id, series_id, season_id,
               index_number, parent_index_number, date_created, date_modified,
               is_folder, library_id, search_text, pinyin_sort_name
           )
           SELECT name, sort_name, type, parent_id, series_id, season_id,
                  index_number, parent_index_number, NOW(), NOW(),
                  is_folder, library_id, search_text, pinyin_sort_name
             FROM media_entities
            WHERE id = $1
           RETURNING id"#,
    )
    .bind(source_entity_id)
    .fetch_one(&mut **transaction)
    .await
    .map_err(AppError::DatabaseError)
}

pub(super) async fn delete_entity_if_unused(
    transaction: &mut Transaction<'_, Postgres>,
    entity_id: i64,
) -> AppResult<()> {
    let removed = sqlx::query_scalar::<_, i64>(
        r#"DELETE FROM media_entities entity
           WHERE entity.id = $1
             AND NOT EXISTS (
                 SELECT 1 FROM media_versions version WHERE version.entity_id = entity.id
             )
           RETURNING entity.id"#,
    )
    .bind(entity_id)
    .fetch_optional(&mut **transaction)
    .await?;
    if removed.is_some() {
        sqlx::query("DELETE FROM images WHERE owner_type = 'Entity' AND owner_id = $1")
            .bind(entity_id)
            .execute(&mut **transaction)
            .await?;
    }
    Ok(())
}

pub(super) async fn move_presentation_to_entity(
    transaction: &mut Transaction<'_, Postgres>,
    presentation_id: i64,
    current_entity_id: i64,
    target_entity_id: i64,
) -> AppResult<Option<String>> {
    if current_entity_id == target_entity_id {
        return Ok(None);
    }

    let current_entity_key: Option<String> =
        sqlx::query_scalar("SELECT user_data_key FROM media_entities WHERE id = $1")
            .bind(current_entity_id)
            .fetch_optional(&mut **transaction)
            .await?;

    // The composite presentation/version foreign key is deferred so this
    // group move is checked atomically at commit rather than half-applied.
    sqlx::query(
        "UPDATE media_presentations SET entity_id = $2, date_modified = NOW() WHERE id = $1 AND entity_id = $3",
    )
    .bind(presentation_id)
    .bind(target_entity_id)
    .bind(current_entity_id)
    .execute(&mut **transaction)
    .await?;
    let moved = sqlx::query(
        "UPDATE media_versions SET entity_id = $2, date_modified = NOW() WHERE presentation_id = $1 AND entity_id = $3",
    )
    .bind(presentation_id)
    .bind(target_entity_id)
    .bind(current_entity_id)
    .execute(&mut **transaction)
    .await?;
    if moved.rows_affected() == 0 {
        return Err(AppError::InternalError(
            "Presentation changed while updating canonical metadata".into(),
        ));
    }
    let current_still_used = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS (SELECT 1 FROM media_versions WHERE entity_id = $1)",
    )
    .bind(current_entity_id)
    .fetch_one(&mut **transaction)
    .await?;
    delete_entity_if_unused(transaction, current_entity_id).await?;
    Ok((!current_still_used)
        .then_some(current_entity_key)
        .flatten())
}

pub(super) async fn split_version_into_singleton_presentation(
    transaction: &mut Transaction<'_, Postgres>,
    version_id: i64,
    source_presentation_id: i64,
    source_entity_id: i64,
) -> AppResult<(i64, i64)> {
    let entity_id = create_provisional_entity(transaction, source_entity_id).await?;
    let presentation_id: i64 = sqlx::query_scalar(
        r#"INSERT INTO media_presentations (entity_id, library_id, source_group)
           SELECT $2, library_id, NULL
             FROM media_presentations
            WHERE id = $1
           RETURNING id"#,
    )
    .bind(source_presentation_id)
    .bind(entity_id)
    .fetch_one(&mut **transaction)
    .await?;
    let moved = sqlx::query(
        r#"UPDATE media_versions
              SET entity_id = $2,
                  presentation_id = $3,
                  source_group = NULL,
                  date_modified = NOW()
            WHERE id = $1
              AND presentation_id = $4
              AND entity_id = $5"#,
    )
    .bind(version_id)
    .bind(entity_id)
    .bind(presentation_id)
    .bind(source_presentation_id)
    .bind(source_entity_id)
    .execute(&mut **transaction)
    .await?;
    if moved.rows_affected() != 1 {
        return Err(AppError::InternalError(
            "Media version changed while splitting a source package".into(),
        ));
    }
    Ok((presentation_id, entity_id))
}

/// Resolve a scraped identity without changing the local presentation boundary.
/// Matching metadata is shared by moving only the current presentation's
/// versions to the canonical entity; other directory groups remain intact.
pub(super) enum CanonicalResolution {
    Resolved(CanonicalVersion),
    /// A candidate target entity resolved before acquiring Tier 2c row locks
    /// vanished, changed provider identity, conflicted, shifted Episode
    /// coordinates, or changed presentation membership while waiting. Callers
    /// MUST roll back; normal updates retry cleanly while conditional attach
    /// returns `TargetChanged`.
    TargetChanged,
    /// Returned when `abort_if_source_locked` is enabled and the locked source
    /// entity has `is_locked = TRUE`.
    SourceLocked(i64),
}

type ExpectedTarget = (i64, Option<(i64, i32, i32)>);

#[derive(Debug, Clone, Copy, Default)]
pub(super) struct CanonicalResolveOptions {
    pub(super) replace_provider_ids: bool,
    pub(super) write_provider_bindings: bool,
    pub(super) will_sync_key: bool,
    pub(super) expected_target: Option<ExpectedTarget>,
    pub(super) abort_if_source_locked: bool,
    pub(super) reset_before_identify: bool,
}

/// Bulk pre-mutation snapshot of already-locked `media_entities` rows and
/// their normalized `media_entity_provider_ids`, replacing fragmented per-field
/// queries (`is_locked`, `provider_ids`, `user_data_key`, identities, old keys).
struct LockedEntitySnapshot {
    id: i64,
    item_type: String,
    is_locked: bool,
    provider_ids: JsonValue,
    user_data_key: String,
    series_id: Option<i64>,
    parent_index_number: Option<i32>,
    index_number: Option<i32>,
    series_provider_ids: Option<JsonValue>,
    normalized_identities: Vec<(String, String)>,
}

impl LockedEntitySnapshot {
    fn has_provider_ids(&self) -> bool {
        self.provider_ids != serde_json::json!({})
    }

    fn trusted_identities(&self) -> Vec<(String, String)> {
        let mut combined = self.normalized_identities.clone();
        for pair in crate::repo::user_data_key::trusted_provider_pairs_from_json(&self.provider_ids)
        {
            if !combined.contains(&pair) {
                combined.push(pair);
            }
        }
        combined
    }

    fn all_user_data_keys(&self) -> HashSet<String> {
        let mut keys = HashSet::new();
        keys.insert(crate::repo::user_data_key::entity_fallback_key(self.id));
        keys.insert(self.user_data_key.clone());
        let derived = crate::repo::user_data_key::derive_entity_user_data_keys(
            self.id,
            &self.item_type,
            &self.provider_ids,
            self.series_provider_ids.as_ref(),
            self.parent_index_number,
            self.index_number,
        );
        keys.insert(derived.canonical_key);
        keys.extend(derived.alias_keys);
        keys
    }

    fn matches_episode_coords(&self, series: i64, season: i32, episode: i32) -> bool {
        self.item_type == "Episode"
            && self.series_id == Some(series)
            && self.parent_index_number == Some(season)
            && self.index_number == Some(episode)
    }
}

async fn load_locked_entity_snapshots(
    transaction: &mut Transaction<'_, Postgres>,
    entity_ids: &[i64],
) -> AppResult<HashMap<i64, LockedEntitySnapshot>> {
    #[derive(sqlx::FromRow)]
    struct SnapshotRow {
        id: i64,
        r#type: String,
        is_locked: bool,
        provider_ids: JsonValue,
        user_data_key: String,
        series_id: Option<i64>,
        parent_index_number: Option<i32>,
        index_number: Option<i32>,
        series_provider_ids: Option<JsonValue>,
    }

    let mut ids = entity_ids.to_vec();
    ids.sort_unstable();
    ids.dedup();
    if ids.is_empty() {
        return Ok(HashMap::new());
    }

    let rows: Vec<SnapshotRow> = sqlx::query_as(
        r#"SELECT entity.id,
                  entity.type AS "type",
                  entity.is_locked,
                  entity.provider_ids,
                  entity.user_data_key,
                  entity.series_id,
                  entity.parent_index_number,
                  entity.index_number,
                  series_entity.provider_ids AS series_provider_ids
             FROM media_entities entity
             LEFT JOIN media_versions series_version ON series_version.id = entity.series_id
             LEFT JOIN media_entities series_entity ON series_entity.id = series_version.entity_id
            WHERE entity.id = ANY($1)"#,
    )
    .bind(&ids)
    .fetch_all(&mut **transaction)
    .await?;

    let bindings: Vec<(i64, String, String)> = sqlx::query_as(
        "SELECT entity_id, provider, external_id FROM media_entity_provider_ids WHERE entity_id = ANY($1)",
    )
    .bind(&ids)
    .fetch_all(&mut **transaction)
    .await?;

    let mut bindings_by_entity: HashMap<i64, Vec<(String, String)>> = HashMap::new();
    for (entity_id, provider, external_id) in bindings {
        bindings_by_entity
            .entry(entity_id)
            .or_default()
            .push((provider, external_id));
    }

    Ok(rows
        .into_iter()
        .map(|row| {
            let normalized_identities = bindings_by_entity.remove(&row.id).unwrap_or_default();
            (
                row.id,
                LockedEntitySnapshot {
                    id: row.id,
                    item_type: row.r#type,
                    is_locked: row.is_locked,
                    provider_ids: row.provider_ids,
                    user_data_key: row.user_data_key,
                    series_id: row.series_id,
                    parent_index_number: row.parent_index_number,
                    index_number: row.index_number,
                    series_provider_ids: row.series_provider_ids,
                    normalized_identities,
                },
            )
        })
        .collect())
}

/// Acquire Tier 1d cross-library `user_data_key` advisory locks strictly BEFORE
/// any Tier 2 row locks, covering:
/// - incoming provider identities (including `TmdbSeries` and standalone `_id` keys),
/// - `current_entity_id` and `matching_entity_id`'s current keys,
/// - for `Series`: any non-fallback descendant keys (e.g. standalone `episode:tmdb_id:*`),
/// - for `Season`/`Episode`: the parent `Series`'s current `user_data_key`.
async fn acquire_udk_scopes_for_entity_in_tx(
    transaction: &mut Transaction<'_, Postgres>,
    current_entity_id: i64,
    matching_entity_id: Option<i64>,
    item_type: &str,
    provider_ids: Option<&JsonValue>,
) -> AppResult<()> {
    let mut udk_scopes = provider_ids
        .map(|pids| {
            crate::repo::user_data_key::cross_library_scopes_for_provider_ids(item_type, pids)
        })
        .unwrap_or_default();
    let mut key_probe_entities = vec![current_entity_id];
    if let Some(target_id) = matching_entity_id {
        key_probe_entities.push(target_id);
    }
    let mut probed_keys: Vec<String> =
        sqlx::query_scalar("SELECT user_data_key FROM media_entities WHERE id = ANY($1)")
            .bind(&key_probe_entities)
            .fetch_all(&mut **transaction)
            .await?;

    if item_type.eq_ignore_ascii_case("Series") {
        let child_keys: Vec<String> = sqlx::query_scalar(
            r#"SELECT DISTINCT child.user_data_key
                 FROM media_entities child
                 JOIN media_versions sv ON sv.id = child.series_id
                WHERE sv.entity_id = ANY($1)
                  AND child.user_data_key NOT LIKE 'entity:%'"#,
        )
        .bind(&key_probe_entities)
        .fetch_all(&mut **transaction)
        .await?;
        probed_keys.extend(child_keys);
    } else if item_type.eq_ignore_ascii_case("Season") || item_type.eq_ignore_ascii_case("Episode")
    {
        let parent_keys: Vec<String> = sqlx::query_scalar(
            r#"SELECT DISTINCT se.user_data_key
                 FROM media_entities child
                 JOIN media_versions sv ON sv.id = child.series_id
                 JOIN media_entities se ON se.id = sv.entity_id
                WHERE child.id = ANY($1)
                  AND se.user_data_key NOT LIKE 'entity:%'"#,
        )
        .bind(&key_probe_entities)
        .fetch_all(&mut **transaction)
        .await?;
        probed_keys.extend(parent_keys);
    }

    for key in &probed_keys {
        if let Some(scope) = crate::repo::user_data_key::cross_library_key_lock_scope(key) {
            udk_scopes.push(scope);
        }
    }
    crate::repo::user_data_key::lock_udk_scopes_advisory(transaction, &udk_scopes).await
}

/// Verify an external target entity after Tier 2c locks are acquired:
/// it must still exist, hold non-empty `provider_ids`, own at least one
/// matching incoming provider without stronger-provider conflicts, and (for
/// conditional Episode reuse) match expected coordinates on BOTH target and source.
#[allow(clippy::too_many_arguments)]
async fn verify_post_lock_target(
    transaction: &mut Transaction<'_, Postgres>,
    library_id: i64,
    item_type: &str,
    identities: &[(String, String)],
    source: &LockedEntitySnapshot,
    target: &LockedEntitySnapshot,
    expected_target: Option<ExpectedTarget>,
) -> AppResult<bool> {
    // The initial provider lookup is only a plan. Series merges can reparent
    // either season while we wait for the two entity locks.
    if item_type == "Season" && source.series_id != target.series_id {
        return Ok(false);
    }
    if !target.has_provider_ids() {
        return Ok(false);
    }
    let mut positive_match = false;
    for (provider, external_id) in identities {
        let owns_match = target
            .normalized_identities
            .iter()
            .any(|(p, id)| p == provider && id == external_id);
        let owns_conflict = target
            .normalized_identities
            .iter()
            .any(|(p, id)| p == provider && id != external_id);
        if owns_conflict {
            // Conditional reuse (`expected_target.is_some()`) rejects ANY
            // conflicting provider (even weaker IMDb). Normal updates only
            // reject conflicts on providers stronger than the matched ID;
            // weaker conflicting providers are stripped by `bind_canonical_provider_ids`.
            if expected_target.is_some() || !positive_match {
                return Ok(false);
            }
            continue;
        }
        if !positive_match {
            let owner = provider_owner_tx(
                transaction,
                library_id,
                item_type,
                provider,
                external_id,
                Some(source.id),
            )
            .await?;
            if owner.is_some_and(|id| id != target.id) {
                return Ok(false);
            }
        }
        if owns_match {
            positive_match = true;
        }
    }
    if !positive_match {
        return Ok(false);
    }
    if let Some((_, Some((exp_series, exp_season, exp_ep)))) = expected_target
        && (!target.matches_episode_coords(exp_series, exp_season, exp_ep)
            || !source.matches_episode_coords(exp_series, exp_season, exp_ep))
    {
        return Ok(false);
    }
    Ok(true)
}

pub(super) async fn required_entity_id_for_version_tx(
    tx: &mut Transaction<'_, Postgres>,
    version_id: i64,
) -> AppResult<i64> {
    let id = sqlx::query_scalar("SELECT entity_id FROM media_versions WHERE id = $1")
        .bind(version_id)
        .fetch_one(&mut **tx)
        .await?;
    Ok(id)
}

pub(super) async fn clear_entity_provider_identity_tx(
    tx: &mut Transaction<'_, Postgres>,
    entity_id: i64,
) -> AppResult<()> {
    sqlx::query("DELETE FROM media_entity_provider_ids WHERE entity_id = $1")
        .bind(entity_id)
        .execute(&mut **tx)
        .await?;
    sqlx::query(
        r#"UPDATE media_entities
              SET provider_ids = '{}'::jsonb,
                  tmdb_collection_id = NULL,
                  tmdb_collection_name = NULL,
                  date_modified = NOW()
            WHERE id = $1"#,
    )
    .bind(entity_id)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Detach or clear `current_entity_id` before re-binding or redirecting:
/// - If `split_multi_version_on_conflict` is true and the presentation has >1
///   version, split ONLY `version_id` into a singleton presentation.
/// - Otherwise, if `current_entity_id` is shared with other presentations,
///   detach the whole presentation onto a fresh provisional entity.
/// - Otherwise (unshared singleton), clear provider bindings in place so
///   existing artwork and unedited metadata stay intact.
async fn detach_or_clear_source_entity(
    transaction: &mut Transaction<'_, Postgres>,
    version_id: i64,
    presentation_id: i64,
    current_entity_id: i64,
    presentation_version_count: usize,
    split_multi_version_on_conflict: bool,
) -> AppResult<(i64, i64)> {
    if split_multi_version_on_conflict && presentation_version_count > 1 {
        return split_version_into_singleton_presentation(
            transaction,
            version_id,
            presentation_id,
            current_entity_id,
        )
        .await;
    }

    let shared_elsewhere = sqlx::query_scalar::<_, bool>(
        r#"SELECT EXISTS (
               SELECT 1
                 FROM media_versions other
                WHERE other.entity_id = $1
                  AND other.presentation_id <> $2
           )"#,
    )
    .bind(current_entity_id)
    .bind(presentation_id)
    .fetch_one(&mut **transaction)
    .await?;
    if shared_elsewhere {
        let provisional_entity_id =
            create_provisional_entity(transaction, current_entity_id).await?;
        let _ = move_presentation_to_entity(
            transaction,
            presentation_id,
            current_entity_id,
            provisional_entity_id,
        )
        .await?;
        return Ok((presentation_id, provisional_entity_id));
    }

    clear_entity_provider_identity_tx(transaction, current_entity_id).await?;
    Ok((presentation_id, current_entity_id))
}

/// Matching a season requires the same parent series. Binding a provider
/// still checks the library-wide unique identity, even across series.
async fn provider_owner_tx(
    tx: &mut Transaction<'_, Postgres>,
    library_id: i64,
    item_type: &str,
    provider: &str,
    external_id: &str,
    match_source: Option<i64>,
) -> AppResult<Option<i64>> {
    let owner = sqlx::query_scalar(
        r#"SELECT p.entity_id
             FROM media_entity_provider_ids p
            WHERE p.library_id = $1
              AND p.media_type = $2
              AND p.provider = $3
              AND p.external_id = $4
              AND ($5::bigint IS NULL OR EXISTS (
                  SELECT 1 FROM media_entities candidate
                  JOIN media_entities source ON source.id = $5
                  WHERE candidate.id = p.entity_id
                    AND candidate.series_id IS NOT DISTINCT FROM source.series_id
              ))"#,
    )
    .bind(library_id)
    .bind(item_type)
    .bind(provider)
    .bind(external_id)
    .bind(match_source.filter(|_| item_type == "Season"))
    .fetch_optional(&mut **tx)
    .await?;
    Ok(owner)
}

async fn provider_conflict_tx(
    tx: &mut Transaction<'_, Postgres>,
    entity_id: i64,
    provider: &str,
    external_id: &str,
) -> AppResult<bool> {
    let conflict = sqlx::query_scalar(
        r#"SELECT EXISTS (
               SELECT 1
                 FROM media_entity_provider_ids
                WHERE entity_id = $1
                  AND provider = $2
                  AND external_id <> $3
           )"#,
    )
    .bind(entity_id)
    .bind(provider)
    .bind(external_id)
    .fetch_one(&mut **tx)
    .await?;
    Ok(conflict)
}

/// Persist non-conflicting normalized `media_entity_provider_ids` bindings for
/// `entity_id` and return the filtered `provider_ids` JSONB with any rejected
/// conflicting providers removed.
#[allow(clippy::too_many_arguments)]
async fn bind_canonical_provider_ids(
    transaction: &mut Transaction<'_, Postgres>,
    entity_id: i64,
    library_id: i64,
    item_type: &str,
    identities: Vec<(String, String)>,
    provider_ids: Option<&JsonValue>,
    replace_existing: bool,
    write_bindings: bool,
) -> AppResult<Option<JsonValue>> {
    let mut rejected_providers = HashSet::new();
    if write_bindings {
        if replace_existing {
            sqlx::query("DELETE FROM media_entity_provider_ids WHERE entity_id = $1")
                .bind(entity_id)
                .execute(&mut **transaction)
                .await?;
        }
        for (provider, external_id) in identities {
            let target_conflict =
                provider_conflict_tx(transaction, entity_id, &provider, &external_id).await?;
            if target_conflict {
                rejected_providers.insert(provider);
                continue;
            }
            let identity_owner = provider_owner_tx(
                transaction,
                library_id,
                item_type,
                &provider,
                &external_id,
                None,
            )
            .await?;
            if identity_owner.is_some_and(|owner| owner != entity_id) {
                rejected_providers.insert(provider);
                continue;
            }
            sqlx::query(
                r#"INSERT INTO media_entity_provider_ids
                       (entity_id, library_id, media_type, provider, external_id)
                   VALUES ($1, $2, $3, $4, $5)
                   ON CONFLICT DO NOTHING"#,
            )
            .bind(entity_id)
            .bind(library_id)
            .bind(item_type)
            .bind(provider)
            .bind(external_id)
            .execute(&mut **transaction)
            .await?;
        }
    }
    let mut canonical_provider_ids = provider_ids.cloned();
    if let Some(provider_ids) = canonical_provider_ids
        .as_mut()
        .and_then(JsonValue::as_object_mut)
    {
        provider_ids
            .retain(|provider, _| !rejected_providers.contains(&provider.to_ascii_lowercase()));
    }
    Ok(canonical_provider_ids)
}

async fn matching_provider_owner(
    transaction: &mut Transaction<'_, Postgres>,
    library_id: i64,
    item_type: &str,
    source_id: i64,
    identities: &[(String, String)],
) -> AppResult<Option<i64>> {
    for (identity_index, (provider, external_id)) in identities.iter().enumerate() {
        let candidate = provider_owner_tx(
            transaction,
            library_id,
            item_type,
            provider,
            external_id,
            Some(source_id),
        )
        .await?;
        if let Some(candidate) = candidate {
            let mut compatible = true;
            for (stronger_provider, stronger_external_id) in
                identities.iter().take(identity_index + 1)
            {
                let conflict = provider_conflict_tx(
                    transaction,
                    candidate,
                    stronger_provider,
                    stronger_external_id,
                )
                .await?;
                if conflict {
                    compatible = false;
                    break;
                }
            }
            if compatible {
                return Ok(Some(candidate));
            }
        }
    }

    Ok(None)
}

struct CanonicalLockPlan<'a> {
    version_id: i64,
    presentation_id: i64,
    current_entity_id: i64,
    matching_entity_id: Option<i64>,
    target_synthetic_version_id: Option<i64>,
    item_type: &'a str,
    is_synthetic: bool,
    reset_before_identify: bool,
}

struct CanonicalLocks {
    presentation_size: usize,
    locked_entities: Vec<i64>,
    locked_descendant_entity_ids: Vec<i64>,
    source_series_child_entities: Vec<i64>,
}

async fn lock_canonical_rows(
    transaction: &mut Transaction<'_, Postgres>,
    plan: &CanonicalLockPlan<'_>,
) -> AppResult<Option<CanonicalLocks>> {
    let CanonicalLockPlan {
        version_id,
        presentation_id,
        current_entity_id,
        matching_entity_id,
        target_synthetic_version_id,
        item_type,
        is_synthetic,
        reset_before_identify,
    } = *plan;
    // Tier 2a: lock presentation siblings + target synthetic version +
    // (when resetting a Series atomically) descendant versions (`FOR UPDATE`)
    // alongside parent/series/season FK targets (`FOR SHARE`) in ascending ID order.
    // Moving the primary may promote a sibling in a different presentation.
    // Lock those candidates before the entity, so the deferred ownership FK
    // never has to wait on a reassignment holding a sibling at commit.
    let mut version_ids_to_update: Vec<i64> =
        sqlx::query_scalar("SELECT id FROM media_versions WHERE entity_id = $1")
            .bind(current_entity_id)
            .fetch_all(&mut **transaction)
            .await?;
    if let Some(target_id) = target_synthetic_version_id {
        version_ids_to_update.push(target_id);
    }
    if reset_before_identify && item_type == "Series" {
        let descendant_versions: Vec<i64> = sqlx::query_scalar(
            r#"SELECT v.id
                 FROM media_versions v
                 JOIN media_entities e ON e.id = v.entity_id
                WHERE e.series_id = $1
                  AND e.type IN ('Season', 'Episode')"#,
        )
        .bind(version_id)
        .fetch_all(&mut **transaction)
        .await?;
        version_ids_to_update.extend(descendant_versions);
    }
    let parent_fk_versions: Option<(Option<i64>, Option<i64>, Option<i64>)> =
        sqlx::query_as("SELECT parent_id, series_id, season_id FROM media_entities WHERE id = $1")
            .bind(current_entity_id)
            .fetch_optional(&mut **transaction)
            .await?;
    let share_only_versions: Vec<i64> = parent_fk_versions
        .into_iter()
        .flat_map(|(parent_id, series_id, season_id)| {
            [parent_id, series_id, season_id].into_iter().flatten()
        })
        .collect();
    let locked_versions =
        lock_versions_ordered_mixed(transaction, &version_ids_to_update, &share_only_versions)
            .await?;
    if let Some(target_id) = target_synthetic_version_id
        && !locked_versions.iter().any(|(id, _)| *id == target_id)
    {
        return Ok(None);
    }
    if !locked_versions.contains(&(version_id, presentation_id)) {
        return Ok(None);
    }
    let presentation_size = locked_versions
        .iter()
        .filter(|(_, pid)| *pid == presentation_id)
        .count();

    // Tier 2b -> 2c: lock presentations, then all participating entities in ascending ID order.
    let mut presentations_to_lock = vec![presentation_id];
    if reset_before_identify && item_type == "Series" {
        presentations_to_lock.extend(locked_versions.iter().map(|(_, pid)| *pid));
    }
    lock_presentations_ordered(transaction, &presentations_to_lock).await?;
    let mut entities_to_lock = vec![current_entity_id];
    let mut locked_descendant_entity_ids = Vec::new();
    let mut source_series_child_entities = Vec::new();
    if let Some(target_entity_id) = matching_entity_id
        && target_entity_id != current_entity_id
    {
        entities_to_lock.push(target_entity_id);
        if is_synthetic && matches!(item_type, "Series" | "Season") {
            let child_entities: Vec<i64> = sqlx::query_scalar(
                "SELECT id FROM media_entities WHERE parent_id = $1 OR series_id = $1 OR season_id = $1",
            )
            .bind(version_id)
            .fetch_all(&mut **transaction)
            .await?;
            if item_type == "Series" {
                locked_descendant_entity_ids.extend(child_entities.iter().copied());
                source_series_child_entities.extend(child_entities.iter().copied());
            }
            entities_to_lock.extend(child_entities);
        }
    }
    if item_type == "Series" {
        let mut series_version_ids = vec![version_id];
        if let Some(target_id) = target_synthetic_version_id {
            series_version_ids.push(target_id);
        }
        let series_children: Vec<i64> = sqlx::query_scalar(
            "SELECT id FROM media_entities WHERE series_id = ANY($1) AND type IN ('Season', 'Episode')",
        )
        .bind(&series_version_ids)
        .fetch_all(&mut **transaction)
        .await?;
        locked_descendant_entity_ids.extend(series_children.iter().copied());
        entities_to_lock.extend(series_children);
    }
    locked_descendant_entity_ids.sort_unstable();
    locked_descendant_entity_ids.dedup();
    source_series_child_entities.sort_unstable();
    source_series_child_entities.dedup();
    let locked_entities = lock_entities_ordered(transaction, &entities_to_lock).await?;

    let locked_ids: Vec<_> = locked_versions.iter().map(|v| v.0).collect();
    if !version_membership_locked(transaction, &[current_entity_id], &locked_ids).await? {
        return Ok(None);
    }
    let live = required_entity_id_for_version_tx(transaction, version_id).await?;
    if live != current_entity_id {
        return Ok(None);
    }

    Ok(Some(CanonicalLocks {
        presentation_size,
        locked_entities,
        locked_descendant_entity_ids,
        source_series_child_entities,
    }))
}

pub(super) struct LockedReset {
    pub(super) transaction: Transaction<'static, Postgres>,
    pub(super) presentation_id: i64,
    pub(super) entity_id: i64,
    pub(super) descendant_ids: Vec<i64>,
}

/// A reset can detach the same presentation as a normal provider change.
pub(super) async fn lock_reset_source(pool: &PgPool, version_id: i64) -> AppResult<LockedReset> {
    for _ in 0..4 {
        let mut transaction = pool.begin().await?;
        let (presentation_id, _, item_type, is_synthetic) =
            lock_version_scope_advisory(&mut transaction, version_id).await?;
        let entity_id = required_entity_id_for_version_tx(&mut transaction, version_id).await?;
        let plan = CanonicalLockPlan {
            version_id,
            presentation_id,
            current_entity_id: entity_id,
            matching_entity_id: None,
            target_synthetic_version_id: None,
            item_type: &item_type,
            is_synthetic,
            reset_before_identify: false,
        };
        if let Some(locks) = lock_canonical_rows(&mut transaction, &plan).await? {
            return Ok(LockedReset {
                transaction,
                presentation_id,
                entity_id,
                descendant_ids: locks.locked_descendant_entity_ids,
            });
        }
        transaction.rollback().await?;
    }
    Err(AppError::InternalError(
        "Version membership changed repeatedly while resetting provider identity".into(),
    ))
}

fn source_has_conflict(
    source_snapshot: &LockedEntitySnapshot,
    target_snapshot: Option<&LockedEntitySnapshot>,
    identities: &[(String, String)],
) -> bool {
    let source_identities = source_snapshot.trusted_identities();
    let mut strongest_current_match = None;
    let mut strongest_current_conflict = None;
    for (identity_index, (provider, external_id)) in identities.iter().enumerate() {
        if source_identities
            .iter()
            .any(|(p, id)| p == provider && id == external_id)
            && strongest_current_match.is_none()
        {
            strongest_current_match = Some(identity_index);
        }
        if source_identities
            .iter()
            .any(|(p, id)| p == provider && id != external_id)
            && strongest_current_conflict.is_none()
        {
            strongest_current_conflict = Some(identity_index);
        }
    }

    let incoming_conflicts_source = strongest_current_conflict
        .is_some_and(|conflict| strongest_current_match.is_none_or(|matching| conflict < matching));
    let source_conflicts_with_target = target_snapshot.is_some_and(|target| {
        let target_identities = target.trusted_identities();
        source_identities.iter().any(|(sp, sid)| {
            target_identities
                .iter()
                .any(|(tp, tid)| tp == sp && tid != sid)
        })
    });
    incoming_conflicts_source || source_conflicts_with_target
}

async fn reset_unlocked_descendants(
    transaction: &mut Transaction<'_, Postgres>,
    version_id: i64,
) -> AppResult<Vec<i64>> {
    let unlocked_descendants: Vec<(i64, Option<i64>)> = sqlx::query_as(
        r#"SELECT id, primary_version_id
             FROM media_entities
            WHERE series_id = $1
              AND type IN ('Season', 'Episode')
              AND is_locked = FALSE
            ORDER BY CASE type WHEN 'Season' THEN 0 ELSE 1 END,
                     parent_index_number NULLS LAST,
                     index_number NULLS LAST,
                     id"#,
    )
    .bind(version_id)
    .fetch_all(&mut **transaction)
    .await?;
    let unlocked_ids: Vec<i64> = unlocked_descendants.iter().map(|(id, _)| *id).collect();
    if !unlocked_ids.is_empty() {
        sqlx::query("DELETE FROM media_entity_provider_ids WHERE entity_id = ANY($1)")
            .bind(&unlocked_ids)
            .execute(&mut **transaction)
            .await?;
        sqlx::query(
            r#"UPDATE media_entities
                  SET provider_ids = '{}'::jsonb,
                      tmdb_collection_id = NULL,
                      tmdb_collection_name = NULL,
                      date_modified = NOW()
                WHERE id = ANY($1)"#,
        )
        .bind(&unlocked_ids)
        .execute(&mut **transaction)
        .await?;
    }
    sqlx::query("DELETE FROM remote_episode_catalog WHERE series_id = $1")
        .bind(version_id)
        .execute(&mut **transaction)
        .await?;
    Ok(unlocked_descendants
        .into_iter()
        .filter_map(|(_, primary_version_id)| primary_version_id)
        .collect())
}

async fn resolve_without_provider_change(
    transaction: &mut Transaction<'_, Postgres>,
    version_id: i64,
    provider_ids: Option<&JsonValue>,
    will_sync_key: bool,
    abort_if_source_locked: bool,
) -> AppResult<CanonicalResolution> {
    // When updating Episode/Season coordinates (`index_number` /
    // `parent_index_number`) or `TmdbSeries` without changing normalized
    // `provider_ids`, still acquire Tier 1d cross-library key scopes BEFORE
    // Tier 2 row locks so concurrent upgrades share the same advisory lock.
    let probed_entity = if will_sync_key {
        let (entity_id, item_type): (i64, String) = sqlx::query_as(
            r#"SELECT v.entity_id, e.type
                 FROM media_versions v
                 JOIN media_entities e ON e.id = v.entity_id
                WHERE v.id = $1"#,
        )
        .bind(version_id)
        .fetch_one(&mut **transaction)
        .await?;
        acquire_udk_scopes_for_entity_in_tx(transaction, entity_id, None, &item_type, provider_ids)
            .await?;
        Some(entity_id)
    } else {
        None
    };

    // Even an ordinary metadata update may need a deferred FK lock on a
    // sibling primary. Acquire the entire family before the shared entity.
    let versions = lock_version_families(transaction, &[version_id], &[]).await?;
    let entity_id = versions
        .iter()
        .find(|version| version.id == version_id)
        .map(|version| version.entity_id)
        .ok_or_else(|| AppError::NotFound(format!("Item {version_id} not found")))?;
    if probed_entity.is_some_and(|id| id != entity_id) {
        return Ok(CanonicalResolution::TargetChanged);
    }
    lock_entities_ordered(transaction, &[entity_id]).await?;
    let locked: Vec<_> = versions.iter().map(|version| version.id).collect();
    if !version_membership_locked(transaction, &[entity_id], &locked).await? {
        return Ok(CanonicalResolution::TargetChanged);
    }
    if abort_if_source_locked
        && sqlx::query_scalar::<_, bool>("SELECT is_locked FROM media_entities WHERE id = $1")
            .bind(entity_id)
            .fetch_one(&mut **transaction)
            .await?
    {
        return Ok(CanonicalResolution::SourceLocked(entity_id));
    }
    Ok(CanonicalResolution::Resolved(CanonicalVersion {
        entity_id,
        version_id,
        provider_ids: provider_ids.cloned(),
        locked_descendant_entity_ids: Vec::new(),
        key_sync_extra: crate::repo::user_data_key::KeySyncExtra::default(),
        unlocked_descendant_representative_ids: Vec::new(),
        redirected_to_existing_entity: false,
        target_is_locked: false,
        source_conflicted: false,
    }))
}

pub(super) async fn canonical_entity_for_version_with_options(
    transaction: &mut Transaction<'_, Postgres>,
    version_id: i64,
    provider_ids: Option<&JsonValue>,
    options: CanonicalResolveOptions,
) -> AppResult<CanonicalResolution> {
    let CanonicalResolveOptions {
        replace_provider_ids,
        write_provider_bindings,
        will_sync_key,
        expected_target,
        abort_if_source_locked,
        reset_before_identify,
    } = options;
    let identities = provider_ids
        .map(crate::repo::user_data_key::trusted_provider_pairs_from_json)
        .unwrap_or_default();
    if identities.is_empty() && !replace_provider_ids {
        return resolve_without_provider_change(
            transaction,
            version_id,
            provider_ids,
            will_sync_key,
            abort_if_source_locked,
        )
        .await;
    }

    // Tier 1a -> 1b -> 1c: acquire source-group, presentation, and sorted
    // provider advisory locks BEFORE taking any row locks.
    let (mut presentation_id, library_id, item_type, is_synthetic) =
        lock_version_scope_advisory(transaction, version_id).await?;
    lock_provider_identities(transaction, library_id, &item_type, &identities).await?;

    // Resolve current entity & candidate target under Tier 1a-1c before Tier 1d
    // so cross-library key scopes can be locked strictly BEFORE any Tier 2 rows.
    let mut current_entity_id = required_entity_id_for_version_tx(transaction, version_id).await?;

    let matching_entity_id = matching_provider_owner(
        transaction,
        library_id,
        &item_type,
        current_entity_id,
        &identities,
    )
    .await?;

    if let Some((expected_id, _)) = expected_target
        && matching_entity_id != Some(expected_id)
    {
        return Ok(CanonicalResolution::TargetChanged);
    }

    // Tier 1d: always acquire sorted cross-library `user_data_key` advisory locks
    // strictly BEFORE any Tier 2 row locks.
    acquire_udk_scopes_for_entity_in_tx(
        transaction,
        current_entity_id,
        matching_entity_id,
        &item_type,
        provider_ids,
    )
    .await?;

    let target_synthetic_version_id = if is_synthetic
        && matches!(item_type.as_str(), "Series" | "Season")
        && let Some(target_entity_id) = matching_entity_id
        && target_entity_id != current_entity_id
    {
        let found = sqlx::query_scalar::<_, i64>(
            r#"SELECT id
                 FROM media_versions
                WHERE entity_id = $1
                  AND is_synthetic = TRUE
                ORDER BY id ASC
                LIMIT 1"#,
        )
        .bind(target_entity_id)
        .fetch_optional(&mut **transaction)
        .await?;
        match found {
            Some(id) => Some(id),
            None => return Ok(CanonicalResolution::TargetChanged),
        }
    } else {
        None
    };

    let Some(CanonicalLocks {
        presentation_size,
        locked_entities,
        locked_descendant_entity_ids,
        source_series_child_entities,
    }) = lock_canonical_rows(
        transaction,
        &CanonicalLockPlan {
            version_id,
            presentation_id,
            current_entity_id,
            matching_entity_id,
            target_synthetic_version_id,
            item_type: &item_type,
            is_synthetic,
            reset_before_identify,
        },
    )
    .await?
    else {
        return Ok(CanonicalResolution::TargetChanged);
    };
    let initial_entity_id = current_entity_id;

    // Load ONE bulk pre-mutation snapshot for source (and external target, if any).
    let mut snapshot_ids = vec![initial_entity_id];
    if let Some(target_id) = matching_entity_id {
        snapshot_ids.push(target_id);
    }
    let snapshots = load_locked_entity_snapshots(transaction, &snapshot_ids).await?;
    let Some(source_snapshot) = snapshots.get(&initial_entity_id) else {
        return Ok(CanonicalResolution::TargetChanged);
    };
    if abort_if_source_locked && source_snapshot.is_locked {
        return Ok(CanonicalResolution::SourceLocked(initial_entity_id));
    }

    let redirected_to_existing_entity =
        matching_entity_id.is_some_and(|target| target != initial_entity_id);
    let target_snapshot = if let Some(target_id) = matching_entity_id
        && (expected_target.is_some() || redirected_to_existing_entity)
    {
        if !locked_entities.contains(&target_id) {
            return Ok(CanonicalResolution::TargetChanged);
        }
        let Some(target) = snapshots.get(&target_id) else {
            return Ok(CanonicalResolution::TargetChanged);
        };
        if !verify_post_lock_target(
            transaction,
            library_id,
            &item_type,
            &identities,
            source_snapshot,
            target,
            expected_target,
        )
        .await?
        {
            return Ok(CanonicalResolution::TargetChanged);
        }
        Some(target)
    } else {
        None
    };

    let source_conflicted = source_has_conflict(source_snapshot, target_snapshot, &identities);
    let allow_source_absorption = !replace_provider_ids && !source_conflicted;
    let target_is_locked =
        redirected_to_existing_entity && target_snapshot.is_some_and(|target| target.is_locked);

    // Build pre-mutation isolation rules BEFORE clearing or moving the source.
    let mut key_sync_extra = crate::repo::user_data_key::KeySyncExtra::default();
    if !allow_source_absorption && redirected_to_existing_entity {
        let mut forbidden = source_snapshot.all_user_data_keys();
        if !source_series_child_entities.is_empty() {
            let child_old_keys: Vec<String> =
                sqlx::query_scalar("SELECT user_data_key FROM media_entities WHERE id = ANY($1)")
                    .bind(&source_series_child_entities)
                    .fetch_all(&mut **transaction)
                    .await?;
            forbidden.extend(child_old_keys);
            key_sync_extra
                .reidentify_entity_ids
                .extend(source_series_child_entities.iter().copied());
        }
        if let Some(target) = target_snapshot {
            let target_old_keys = target.all_user_data_keys();
            forbidden.retain(|key| !target_old_keys.contains(key));
        }
        key_sync_extra.forbidden_source_keys.extend(forbidden);
    }

    let unlocked_descendant_representative_ids = if reset_before_identify && item_type == "Series" {
        reset_unlocked_descendants(transaction, version_id).await?
    } else {
        Vec::new()
    };

    if reset_before_identify || source_conflicted {
        (presentation_id, current_entity_id) = detach_or_clear_source_entity(
            transaction,
            version_id,
            presentation_id,
            current_entity_id,
            presentation_size,
            !reset_before_identify,
        )
        .await?;
    }

    let mut canonical_version_id = version_id;
    if let Some(target_entity_id) = matching_entity_id
        && target_entity_id != current_entity_id
    {
        if is_synthetic && matches!(item_type.as_str(), "Series" | "Season") {
            let target_version_id = target_synthetic_version_id.ok_or_else(|| {
                AppError::InternalError(
                    "Synthetic hierarchy metadata target version was not locked".into(),
                )
            })?;
            let preserve_target_catalog =
                target_is_locked || replace_provider_ids || source_conflicted;
            merge_synthetic_hierarchy_references(
                transaction,
                version_id,
                target_version_id,
                preserve_target_catalog,
            )
            .await?;
            if allow_source_absorption && item_type == "Series" {
                key_sync_extra
                    .repointed_descendant_ids
                    .extend(source_series_child_entities);
            }
            if let Some(old_key) = remove_redundant_synthetic_hierarchy_version(
                transaction,
                version_id,
                presentation_id,
                current_entity_id,
                target_version_id,
            )
            .await?
                && allow_source_absorption
            {
                key_sync_extra
                    .absorbed_source_keys
                    .push((old_key, target_entity_id));
            }
            canonical_version_id = target_version_id;
        } else {
            if is_synthetic {
                let target_synthetic = sqlx::query_scalar::<_, bool>(
                    "SELECT EXISTS (SELECT 1 FROM media_versions WHERE entity_id = $1 AND is_synthetic = TRUE)",
                )
                .bind(target_entity_id)
                .fetch_one(&mut **transaction)
                .await?;
                if target_synthetic {
                    return Err(AppError::InternalError(
                        "Cannot merge two synthetic hierarchy entities with the same provider identity"
                            .into(),
                    ));
                }
            }
            if let Some(old_key) = move_presentation_to_entity(
                transaction,
                presentation_id,
                current_entity_id,
                target_entity_id,
            )
            .await?
                && allow_source_absorption
            {
                key_sync_extra
                    .absorbed_source_keys
                    .push((old_key, target_entity_id));
            }
        }
        current_entity_id = target_entity_id;
    }

    let effective_write_bindings =
        write_provider_bindings && !(redirected_to_existing_entity && target_is_locked);
    let canonical_provider_ids = bind_canonical_provider_ids(
        transaction,
        current_entity_id,
        library_id,
        &item_type,
        identities,
        provider_ids,
        replace_provider_ids && !redirected_to_existing_entity,
        effective_write_bindings,
    )
    .await?;

    Ok(CanonicalResolution::Resolved(CanonicalVersion {
        entity_id: current_entity_id,
        version_id: canonical_version_id,
        provider_ids: canonical_provider_ids,
        locked_descendant_entity_ids,
        key_sync_extra,
        unlocked_descendant_representative_ids,
        redirected_to_existing_entity,
        target_is_locked,
        source_conflicted,
    }))
}

pub(super) struct CanonicalVersion {
    pub(super) entity_id: i64,
    pub(super) version_id: i64,
    pub(super) provider_ids: Option<JsonValue>,
    pub(super) locked_descendant_entity_ids: Vec<i64>,
    pub(super) key_sync_extra: crate::repo::user_data_key::KeySyncExtra,
    pub(super) unlocked_descendant_representative_ids: Vec<i64>,
    pub(super) redirected_to_existing_entity: bool,
    pub(super) target_is_locked: bool,
    pub(super) source_conflicted: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachCanonicalOutcome {
    /// Successfully bound `version_id` onto `expected_target_entity_id`; returns
    /// the surviving addressable version ID.
    Attached(i64),
    /// The expected target entity was deleted, reset, or rejected by stronger
    /// provider conflict rules; transaction was rolled back cleanly with zero
    /// mutations so caller should proceed with a normal scrape.
    TargetChanged,
}

/// Conditionally bind `version_id` onto `expected_target_entity_id` using the
/// incoming file's own `incoming_provider_ids` so all stronger-provider conflict
/// checks in [`canonical_entity_for_version_with_options`] remain enforced.
///
/// After acquiring entity locks (and BEFORE moving any presentation), verifies
/// that `expected_target_entity_id` still exists, still owns at least one
/// matching incoming provider identity, has zero provider conflicts, and (when
/// `expected_episode_coords` is provided) both target and source still hold the
/// expected Episode coordinates. Rolls back cleanly and returns
/// [`AttachCanonicalOutcome::TargetChanged`] on any mismatch.
pub async fn attach_version_to_existing_entity(
    pool: &PgPool,
    version_id: i64,
    expected_target_entity_id: i64,
    incoming_provider_ids: &JsonValue,
    expected_episode_coords: Option<(i64, i32, i32)>,
) -> AppResult<AttachCanonicalOutcome> {
    let incoming_identities =
        crate::repo::user_data_key::trusted_provider_pairs_from_json(incoming_provider_ids);
    if incoming_identities.is_empty() {
        return Ok(AttachCanonicalOutcome::TargetChanged);
    }

    let mut transaction = pool.begin().await?;
    let CanonicalResolution::Resolved(canonical) = canonical_entity_for_version_with_options(
        &mut transaction,
        version_id,
        Some(incoming_provider_ids),
        CanonicalResolveOptions {
            replace_provider_ids: false,
            write_provider_bindings: false,
            will_sync_key: true,
            expected_target: Some((expected_target_entity_id, expected_episode_coords)),
            abort_if_source_locked: false,
            reset_before_identify: false,
        },
    )
    .await?
    else {
        transaction.rollback().await?;
        return Ok(AttachCanonicalOutcome::TargetChanged);
    };

    if canonical.entity_id != expected_target_entity_id {
        transaction.rollback().await?;
        return Ok(AttachCanonicalOutcome::TargetChanged);
    }

    if !canonical.locked_descendant_entity_ids.is_empty()
        || canonical.key_sync_extra.has_pending_work()
    {
        let mut entities_to_sync = canonical.locked_descendant_entity_ids;
        entities_to_sync.sort_unstable();
        entities_to_sync.dedup();
        crate::repo::user_data_key::sync_locked_entities_user_data_keys(
            &mut transaction,
            &entities_to_sync,
            &canonical.key_sync_extra,
            crate::repo::user_data_key::KeySyncMode::Enrich,
        )
        .await?;
    }
    transaction.commit().await?;
    Ok(AttachCanonicalOutcome::Attached(canonical.version_id))
}

/// Return the one client-visible synthetic version for a canonical TV
/// hierarchy entity. Metadata persistence uses this after identity resolution
/// so remote episode catalogues and child propagation do not follow an alias.
pub async fn canonical_hierarchy_version_id(
    pool: &PgPool,
    version_id: i64,
) -> AppResult<Option<i64>> {
    sqlx::query_scalar(
        r#"SELECT canonical.id
             FROM media_versions source
             JOIN media_entities entity ON entity.id = source.entity_id
             JOIN media_versions canonical
               ON canonical.entity_id = source.entity_id
              AND canonical.is_synthetic = TRUE
            WHERE source.id = $1
              AND source.is_synthetic = TRUE
              AND entity.type IN ('Series', 'Season')
            ORDER BY canonical.id ASC
            LIMIT 1"#,
    )
    .bind(version_id)
    .fetch_optional(pool)
    .await
    .map_err(AppError::DatabaseError)
}

/// When two synthetic series or season entities resolve to one provider
/// identity, retain one addressable hierarchy version and repoint all
/// descendants before moving the duplicate presentation to that entity.
///
/// When `preserve_target_catalog` is true (target Series is locked or source
/// was manually re-identified), discard the source's stale remote episode
/// catalogue without overwriting the surviving target's catalogue.
async fn merge_synthetic_hierarchy_references(
    transaction: &mut Transaction<'_, Postgres>,
    source_version_id: i64,
    target_version_id: i64,
    preserve_target_catalog: bool,
) -> AppResult<()> {
    for column in ["parent_id", "series_id", "season_id"] {
        sqlx::query(trusted_sql!(
            "UPDATE media_entities SET {column} = $2 WHERE {column} = $1"
        ))
        .bind(source_version_id)
        .bind(target_version_id)
        .execute(&mut **transaction)
        .await?;
    }

    if !preserve_target_catalog {
        sqlx::query(
            r#"INSERT INTO remote_episode_catalog (
                   series_id, provider, season_number, episode_number, name,
                   overview, premiere_date, production_year, updated_at
               )
               SELECT $2, provider, season_number, episode_number, name,
                      overview, premiere_date, production_year, updated_at
                 FROM remote_episode_catalog
                WHERE series_id = $1
               ON CONFLICT (series_id, season_number, episode_number)
               DO NOTHING"#,
        )
        .bind(source_version_id)
        .bind(target_version_id)
        .execute(&mut **transaction)
        .await?;
    }
    sqlx::query("DELETE FROM remote_episode_catalog WHERE series_id = $1")
        .bind(source_version_id)
        .execute(&mut **transaction)
        .await?;
    Ok(())
}

/// Move version-scoped runtime references (`sessions`, `activity_log`) before
/// deleting old versions. User playstate, collection membership, and playlist
/// entries are content-addressed via `media_entities.user_data_key` and survive
/// version deletion without per-version migration.
pub(super) async fn migrate_version_references(
    tx: &mut Transaction<'_, Postgres>,
    old_ids: &[i64],
    new_ids: &[i64],
) -> AppResult<()> {
    if old_ids.is_empty() {
        return Ok(());
    }
    for (table, column) in [
        ("sessions", "now_playing_item_id"),
        ("activity_log", "item_id"),
    ] {
        sqlx::query(trusted_sql!(
            "UPDATE {table} t SET {column} = m.new_id
             FROM UNNEST($1::bigint[], $2::bigint[]) AS m(old_id, new_id)
             WHERE t.{column} = m.old_id"
        ))
        .bind(old_ids)
        .bind(new_ids)
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

/// Remove the duplicate, non-playable hierarchy node after its children have
/// been repointed. Synthetic containers are singleton presentations, so
/// retaining both versions would expose the same Series/Season twice.
/// Returns the deleted entity's `user_data_key` so the outer transaction can
/// merge it once at the end under the unified key-sync lifecycle.
async fn remove_redundant_synthetic_hierarchy_version(
    transaction: &mut Transaction<'_, Postgres>,
    source_version_id: i64,
    source_presentation_id: i64,
    source_entity_id: i64,
    target_version_id: i64,
) -> AppResult<Option<String>> {
    let (presentation_versions, entity_versions): (i64, i64) = sqlx::query_as(
        r#"SELECT
               (SELECT COUNT(*) FROM media_versions WHERE presentation_id = $1),
               (SELECT COUNT(*) FROM media_versions WHERE entity_id = $2)"#,
    )
    .bind(source_presentation_id)
    .bind(source_entity_id)
    .fetch_one(&mut **transaction)
    .await?;
    if presentation_versions != 1 || entity_versions != 1 {
        return Err(AppError::InternalError(
            "Refusing to remove a non-singleton synthetic hierarchy presentation".into(),
        ));
    }

    let source_entity_key: Option<String> =
        sqlx::query_scalar("SELECT user_data_key FROM media_entities WHERE id = $1")
            .bind(source_entity_id)
            .fetch_optional(&mut **transaction)
            .await?;

    migrate_version_references(transaction, &[source_version_id], &[target_version_id]).await?;

    sqlx::query("DELETE FROM images WHERE owner_type = 'Entity' AND owner_id = $1")
        .bind(source_entity_id)
        .execute(&mut **transaction)
        .await?;
    sqlx::query("DELETE FROM media_versions WHERE id = $1")
        .bind(source_version_id)
        .execute(&mut **transaction)
        .await?;
    sqlx::query("DELETE FROM media_presentations WHERE id = $1")
        .bind(source_presentation_id)
        .execute(&mut **transaction)
        .await?;
    sqlx::query("DELETE FROM media_entities WHERE id = $1")
        .bind(source_entity_id)
        .execute(&mut **transaction)
        .await?;
    Ok(source_entity_key)
}

pub enum MergeVersionsResult {
    Merged(Vec<String>),
    MissingItem(i64),
    Incompatible,
}

/// Manually merge selected playable versions into a primary version's
/// canonical entity and presentation group inside one transaction.
///
/// Obeys the global bottom-up lock order (`media_versions` ->
/// `media_presentations` -> `media_entities`, ascending by `id`) and validates
/// live ownership after locking so concurrent metadata updates or deletes
/// cannot cause TOCTOU corruption or AB-BA deadlocks.
pub async fn merge_versions_into_primary(
    pool: &PgPool,
    primary_version_id: i64,
    secondary_version_ids: &[i64],
) -> AppResult<MergeVersionsResult> {
    let mut requested_ids = Vec::with_capacity(secondary_version_ids.len() + 1);
    requested_ids.push(primary_version_id);
    for &id in secondary_version_ids {
        if id != primary_version_id && !requested_ids.contains(&id) {
            requested_ids.push(id);
        }
    }
    if requested_ids.len() < 2 {
        return Ok(MergeVersionsResult::Merged(Vec::new()));
    }

    let mut tx = begin_version_change(pool, &requested_ids).await?;
    let locked_versions: Vec<(i64, i64, i64, i64, String, bool)> = sqlx::query_as(
        r#"SELECT version.id,
                  version.entity_id,
                  version.presentation_id,
                  version.library_id,
                  entity.type,
                  entity.is_folder
             FROM media_versions version
             JOIN media_entities entity ON entity.id = version.entity_id
            WHERE version.id = ANY($1)
            ORDER BY version.id"#,
    )
    .bind(&requested_ids)
    .fetch_all(&mut *tx)
    .await?;

    let mut by_id = std::collections::HashMap::with_capacity(locked_versions.len());
    for row in locked_versions {
        by_id.insert(row.0, row);
    }
    for &id in &requested_ids {
        if !by_id.contains_key(&id) {
            tx.rollback().await?;
            return Ok(MergeVersionsResult::MissingItem(id));
        }
    }

    let primary = by_id[&primary_version_id].clone();
    let (_, primary_entity_id, primary_presentation_id, primary_library_id, ref primary_type, _) =
        primary;
    if by_id
        .values()
        .any(|row| row.3 != primary_library_id || row.4 != *primary_type || row.5)
    {
        tx.rollback().await?;
        return Ok(MergeVersionsResult::Incompatible);
    }

    // Multiple versions sharing one presentation must have a non-null
    // `source_group` to satisfy `media_versions_singleton_presentation_unique`
    // (`UNIQUE (presentation_id) WHERE source_group IS NULL`). Reuse the
    // primary presentation's group if it already has one, otherwise assign a
    // deterministic manual group key.
    let existing_group: Option<String> =
        sqlx::query_scalar("SELECT source_group FROM media_presentations WHERE id = $1")
            .bind(primary_presentation_id)
            .fetch_one(&mut *tx)
            .await?;
    let merged_source_group = existing_group
        .filter(|group| !group.trim().is_empty())
        .unwrap_or_else(|| format!("manual:{primary_presentation_id}"));

    sqlx::query(
        "UPDATE media_presentations SET source_group = $2, date_modified = NOW() WHERE id = $1 AND source_group IS NULL",
    )
    .bind(primary_presentation_id)
    .bind(&merged_source_group)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE media_versions SET source_group = $2, date_modified = NOW() WHERE presentation_id = $1 AND source_group IS NULL",
    )
    .bind(primary_presentation_id)
    .bind(&merged_source_group)
    .execute(&mut *tx)
    .await?;

    let secondary_ids: Vec<i64> = requested_ids
        .iter()
        .copied()
        .filter(|id| *id != primary_version_id)
        .collect();
    let secondary_presentation_ids: Vec<i64> = secondary_ids
        .iter()
        .map(|id| by_id[id].2)
        .filter(|presentation_id| *presentation_id != primary_presentation_id)
        .collect();
    let secondary_entity_ids: Vec<i64> = secondary_ids
        .iter()
        .map(|id| by_id[id].1)
        .filter(|entity_id| *entity_id != primary_entity_id)
        .collect();

    sqlx::query(
        "UPDATE media_versions SET entity_id = $2, presentation_id = $3, source_group = $4, date_modified = NOW() WHERE id = ANY($1)",
    )
    .bind(&secondary_ids)
    .bind(primary_entity_id)
    .bind(primary_presentation_id)
    .bind(&merged_source_group)
    .execute(&mut *tx)
    .await?;
    if !secondary_presentation_ids.is_empty() {
        sqlx::query(
            r#"DELETE FROM media_presentations presentation
               WHERE presentation.id = ANY($1)
                 AND NOT EXISTS (
                     SELECT 1 FROM media_versions version
                     WHERE version.presentation_id = presentation.id
                 )"#,
        )
        .bind(&secondary_presentation_ids)
        .execute(&mut *tx)
        .await?;
    }
    let removed_image_paths: Vec<String> = if !secondary_entity_ids.is_empty() {
        let unused_secondary_entities: Vec<(i64, String)> = sqlx::query_as(
            r#"SELECT entity.id, entity.user_data_key
               FROM media_entities entity
               WHERE entity.id = ANY($1)
                 AND NOT EXISTS (
                     SELECT 1 FROM media_versions version WHERE version.entity_id = entity.id
                 )
               ORDER BY entity.id"#,
        )
        .bind(&secondary_entity_ids)
        .fetch_all(&mut *tx)
        .await?;
        let provisional_source_keys: Vec<String> = unused_secondary_entities
            .iter()
            .filter(|&(id, key)| *key == crate::repo::user_data_key::entity_fallback_key(*id))
            .map(|(_id, key)| key.clone())
            .collect();
        sqlx::query(
            r#"DELETE FROM media_entities entity
               WHERE entity.id = ANY($1)
                 AND NOT EXISTS (
                     SELECT 1 FROM media_versions version WHERE version.entity_id = entity.id
                 )"#,
        )
        .bind(&secondary_entity_ids)
        .execute(&mut *tx)
        .await?;
        crate::repo::user_data_key::merge_absorbed_entity_keys_into_target(
            &mut tx,
            &provisional_source_keys,
            primary_entity_id,
        )
        .await?;
        sqlx::query_scalar(
            r#"DELETE FROM images image
               WHERE image.owner_type = 'Entity'
                 AND image.owner_id = ANY($1)
                 AND NOT EXISTS (
                     SELECT 1 FROM media_entities entity WHERE entity.id = image.owner_id
                 )
               RETURNING image.path"#,
        )
        .bind(&secondary_entity_ids)
        .fetch_all(&mut *tx)
        .await?
    } else {
        Vec::new()
    };
    tx.commit().await?;
    Ok(MergeVersionsResult::Merged(removed_image_paths))
}
