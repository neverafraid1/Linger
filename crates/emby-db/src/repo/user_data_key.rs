//! Content-addressed `user_data_key` derivation, locked version-to-key resolution,
//! and transactional state migration.
//!
//! Aligns with Emby's `UserDataKey` model so watch progress, play counts,
//! favorites, ratings, collections, and playlists bind to logical content
//! identity rather than volatile `media_versions(id)` rows.

use emby_core::error::AppResult;
use serde_json::Value as JsonValue;
use sqlx::{PgPool, Postgres, Transaction};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeySyncMode {
    /// Normal first identification or cross-provider enrichment: safely merges
    /// provisional `entity:{id}` and unused provider alias rows into a newly
    /// changed canonical key.
    Enrich,
    /// Explicit identity replacement, re-identification, or metadata reset:
    /// updates `media_entities.user_data_key` only and never merges old keys.
    Reidentify,
}

/// Additional per-transaction key-sync directives produced during canonical
/// entity absorption or re-identification. Normal single-entity updates pass
/// `&KeySyncExtra::default()`.
#[derive(Debug, Default)]
pub struct KeySyncExtra {
    /// `(old_key, target_entity_id)` pairs from non-conflicting source entities
    /// deleted during safe entity absorption.
    pub absorbed_source_keys: Vec<(String, i64)>,
    /// Season/Episode entities repointed from an absorbed Series into a
    /// surviving Series during safe `Enrich` absorption; their prior trusted
    /// coordinate keys migrate cleanly even if the surviving Series didn't copy
    /// the absorbed Series's weaker provider bindings.
    pub repointed_descendant_ids: Vec<i64>,
    /// Specific entities inside `entity_ids` (e.g. repointed children of a
    /// re-identified or conflicted source Series) that MUST sync in
    /// [`KeySyncMode::Reidentify`] mode with zero state migration.
    pub reidentify_entity_ids: Vec<i64>,
    /// Pre-mutation keys owned by a re-identified or conflicted source
    /// entity/descendant that MUST NEVER be migrated as aliases into the target.
    pub forbidden_source_keys: Vec<String>,
}

impl KeySyncExtra {
    pub fn has_pending_work(&self) -> bool {
        !self.absorbed_source_keys.is_empty()
            || !self.repointed_descendant_ids.is_empty()
            || !self.reidentify_entity_ids.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntityUserDataKeys {
    pub canonical_key: String,
    pub alias_keys: Vec<String>,
}

pub fn entity_fallback_key(entity_id: i64) -> String {
    format!("entity:{entity_id}")
}

pub fn is_entity_fallback_key(key: &str) -> bool {
    key.starts_with("entity:")
}

fn normalized_provider_id(provider_ids: &JsonValue, provider: &str) -> Option<String> {
    let ids = provider_ids.as_object()?;
    ids.iter().find_map(|(key, value)| {
        if !key.eq_ignore_ascii_case(provider) {
            return None;
        }
        let trimmed = value.as_str()?.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_ascii_lowercase())
    })
}

fn trusted_provider_ids(value: &JsonValue) -> impl Iterator<Item = (&'static str, String)> {
    ["tmdb", "tvdb", "imdb", "bangumi"]
        .into_iter()
        .filter_map(move |provider| {
            normalized_provider_id(value, provider).map(|id| (provider, id))
        })
}

fn push_unique(candidates: &mut Vec<String>, seen: &mut HashSet<String>, key: String) {
    if seen.insert(key.clone()) {
        candidates.push(key);
    }
}

/// Derive the canonical `user_data_key` and ordered secondary alias keys for
/// a logical media entity.
///
/// For `Season` and `Episode`, when the parent `Series` already carries trusted
/// provider IDs (`series_provider_ids`), the child's own `TmdbSeries` field is
/// intentionally NOT added as an alias so re-identifying a Series never treats
/// a stale `TmdbSeries` from the old show as a mergeable alias of the new show.
pub fn derive_entity_user_data_keys(
    entity_id: i64,
    item_type: &str,
    provider_ids: &JsonValue,
    series_provider_ids: Option<&JsonValue>,
    parent_index_number: Option<i32>,
    index_number: Option<i32>,
) -> EntityUserDataKeys {
    let mut candidates = Vec::new();
    let mut seen = HashSet::new();

    match item_type {
        "Series" => {
            for (provider, id) in trusted_provider_ids(provider_ids) {
                push_unique(
                    &mut candidates,
                    &mut seen,
                    format!("series:{provider}:{id}"),
                );
            }
        }
        "Season" | "Episode" => {
            let (prefix, suffix) = if item_type == "Season" {
                ("season", index_number.map(|season| format!("s{season}")))
            } else {
                (
                    "episode",
                    parent_index_number
                        .zip(index_number)
                        .map(|(season, episode)| format!("s{season}:e{episode}")),
                )
            };
            if let Some(suffix) = suffix {
                for (provider, series_id) in series_provider_ids
                    .into_iter()
                    .flat_map(trusted_provider_ids)
                {
                    push_unique(
                        &mut candidates,
                        &mut seen,
                        format!("{prefix}:{provider}:{series_id}:{suffix}"),
                    );
                }
                if candidates.is_empty()
                    && let Some(series_tmdb) = normalized_provider_id(provider_ids, "TmdbSeries")
                {
                    push_unique(
                        &mut candidates,
                        &mut seen,
                        format!("{prefix}:tmdb:{series_tmdb}:{suffix}"),
                    );
                }
            }
            for (provider, id) in trusted_provider_ids(provider_ids) {
                push_unique(
                    &mut candidates,
                    &mut seen,
                    format!("{prefix}:{provider}_id:{id}"),
                );
            }
        }
        other => {
            // Movies and other non-TV items prefer IMDb over TVDB, with Bangumi lowest priority.
            let prefix = other.trim().to_ascii_lowercase();
            if !prefix.is_empty() {
                for provider in ["tmdb", "imdb", "tvdb", "bangumi"] {
                    if let Some(id) = normalized_provider_id(provider_ids, provider) {
                        push_unique(
                            &mut candidates,
                            &mut seen,
                            format!("{prefix}:{provider}:{id}"),
                        );
                    }
                }
            }
        }
    }

    let mut iter = candidates.into_iter();
    EntityUserDataKeys {
        canonical_key: iter
            .next()
            .unwrap_or_else(|| entity_fallback_key(entity_id)),
        alias_keys: iter.collect(),
    }
}

/// Derives the initial `user_data_key` for an uninserted `media_entities` row.
/// Returns `""` when no provider-backed key exists so PostgreSQL's `BEFORE INSERT`
/// trigger automatically assigns `'entity:' || NEW.id::text` after allocating
/// the identity primary key.
pub fn derive_entity_user_data_key_for_insert(
    item_type: &str,
    provider_ids: &JsonValue,
    series_provider_ids: Option<&JsonValue>,
    parent_index_number: Option<i32>,
    index_number: Option<i32>,
) -> String {
    let derived = derive_entity_user_data_keys(
        0,
        item_type,
        provider_ids,
        series_provider_ids,
        parent_index_number,
        index_number,
    );
    if is_entity_fallback_key(&derived.canonical_key) {
        String::new()
    } else {
        derived.canonical_key
    }
}

/// Determine which source keys may be safely merged into `new_keys.canonical_key`
/// when an entity transitions from `old_key` to `new_keys`.
///
/// Safety invariants:
/// - `KeySyncMode::Reidentify` (explicit re-identification / reset): NEVER merge.
/// - No canonical key change (`old_key == new_keys.canonical_key`): NEVER merge
///   (avoids unnecessary locks/WAL on refreshes and prevents re-copying active
///   cross-library aliases over user edits).
/// - Fallback destination (`entity:{id}`): NEVER merge.
/// - Provisional fallback (`entity:{id}`) or valid alias transition under
///   `KeySyncMode::Enrich`: returns candidate source keys (which `merge_content_keys_in_tx`
///   further restricts to keys with zero live `media_entities` references).
pub fn collect_safe_merge_source_keys(
    entity_id: i64,
    old_key: &str,
    new_keys: &EntityUserDataKeys,
    mode: KeySyncMode,
) -> Vec<String> {
    if mode == KeySyncMode::Reidentify
        || is_entity_fallback_key(&new_keys.canonical_key)
        || old_key == new_keys.canonical_key
    {
        return Vec::new();
    }

    let mut sources = Vec::new();
    let mut seen = HashSet::new();
    let fallback = entity_fallback_key(entity_id);
    if !old_key.is_empty()
        && (old_key == fallback || new_keys.alias_keys.iter().any(|alias| alias == old_key))
        && seen.insert(old_key.to_string())
    {
        sources.push(old_key.to_string());
    }

    for alias in &new_keys.alias_keys {
        if alias != &new_keys.canonical_key && seen.insert(alias.clone()) {
            sources.push(alias.clone());
        }
    }

    sources
}

/// Map a content `user_data_key` to its cross-library advisory lock scope so
/// concurrent upgrades of the SAME trusted source key across two libraries
/// serialize their "last live reference disappeared" migration check.
///
/// Provisional `entity:{uuid}` keys are unique to one entity and can never be
/// shared across libraries, so they return `None` (0 advisory locks).
/// TV `series`/`season`/`episode` keys collapse onto a single show-level scope
/// (`udk:show:{provider}:{id}`) so a 500-episode Series takes 1 lock instead of 500.
pub fn cross_library_key_lock_scope(data_key: &str) -> Option<String> {
    let mut parts = data_key.split(':');
    let kind = parts.next()?;
    if kind == "entity" {
        return None;
    }
    let provider = parts.next()?;
    let external_id = parts.next()?;
    let norm_provider = provider.strip_suffix("_id").unwrap_or(provider);
    if norm_provider.is_empty() || external_id.is_empty() {
        return None;
    }
    match kind {
        "movie" => Some(format!("udk:movie:{norm_provider}:{external_id}")),
        "series" | "season" | "episode" => Some(format!("udk:show:{norm_provider}:{external_id}")),
        _ => Some(format!("udk:{kind}:{norm_provider}:{external_id}")),
    }
}

/// Derive Tier 1d cross-library advisory lock scopes from the exact keys
/// [`derive_entity_user_data_keys`] would emit for `(item_type, provider_ids)`
/// (covering `Tmdb`/`Tvdb`/`Imdb`/`Bangumi` AND standalone `TmdbSeries` on Season/Episode).
pub fn cross_library_scopes_for_provider_ids(
    item_type: &str,
    provider_ids: &JsonValue,
) -> Vec<String> {
    let derived = derive_entity_user_data_keys(0, item_type, provider_ids, None, Some(1), Some(1));
    let mut scopes = Vec::new();
    for key in std::iter::once(derived.canonical_key).chain(derived.alias_keys) {
        if let Some(scope) = cross_library_key_lock_scope(&key) {
            scopes.push(scope);
        }
    }
    scopes.sort();
    scopes.dedup();
    scopes
}

/// Acquire Tier 1d cross-library `user_data_key` advisory locks in ascending
/// lexicographic order BEFORE acquiring any Tier 2 row locks.
pub async fn lock_udk_scopes_advisory(
    tx: &mut Transaction<'_, Postgres>,
    scopes: &[String],
) -> AppResult<()> {
    let mut sorted = scopes.to_vec();
    sorted.sort();
    sorted.dedup();
    for scope in &sorted {
        crate::repo::lock_text_advisory_tx(tx, scope).await?;
    }
    Ok(())
}

/// Live locked snapshot of a `media_versions` row and its canonical `media_entities` row
/// acquired under Tier 2a (`media_versions FOR SHARE`) -> Tier 2c (`media_entities FOR SHARE`).
#[derive(Debug, Clone, sqlx::FromRow)]
struct LockedVersionEntity {
    id: i64,
    user_data_key: String,
    media_type: String,
    provider_ids: JsonValue,
    series_id: Option<i64>,
    parent_index_number: Option<i32>,
    index_number: Option<i32>,
}

async fn lock_version_entity_ids(
    tx: &mut Transaction<'_, Postgres>,
    version_ids: &[i64],
) -> AppResult<(Vec<(i64, i64)>, Vec<i64>)> {
    if version_ids.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }

    let mut unique_versions = version_ids.to_vec();
    unique_versions.sort_unstable();
    unique_versions.dedup();

    // Tier 2a: lock versions in ascending ID order and read live `entity_id`.
    let version_entities: Vec<(i64, i64)> = sqlx::query_as(
        r#"SELECT id, entity_id
             FROM media_versions
            WHERE id = ANY($1)
            ORDER BY id
              FOR SHARE"#,
    )
    .bind(&unique_versions)
    .fetch_all(&mut **tx)
    .await?;

    let mut entity_ids: Vec<i64> = version_entities.iter().map(|(_, e)| *e).collect();
    entity_ids.sort_unstable();
    entity_ids.dedup();

    Ok((version_entities, entity_ids))
}

async fn resolve_locked_version_entities(
    tx: &mut Transaction<'_, Postgres>,
    version_ids: &[i64],
) -> AppResult<HashMap<i64, LockedVersionEntity>> {
    let (version_entities, entity_ids) = lock_version_entity_ids(tx, version_ids).await?;
    if entity_ids.is_empty() {
        return Ok(HashMap::new());
    }
    // Tier 2c: lock live entities in ascending ID order.
    let entity_rows: HashMap<i64, LockedVersionEntity> = sqlx::query_as::<_, LockedVersionEntity>(
        r#"SELECT id, user_data_key, type AS media_type, provider_ids,
                  series_id, parent_index_number, index_number
             FROM media_entities
            WHERE id = ANY($1)
            ORDER BY id
              FOR SHARE"#,
    )
    .bind(&entity_ids)
    .fetch_all(&mut **tx)
    .await?
    .into_iter()
    .map(|entity| (entity.id, entity))
    .collect();

    Ok(version_entities
        .into_iter()
        .filter_map(|(version_id, entity_id)| {
            entity_rows
                .get(&entity_id)
                .map(|info| (version_id, info.clone()))
        })
        .collect())
}

/// Resolve `version_ids -> entity.user_data_key` inside an active transaction
/// while strictly obeying the global lock hierarchy:
/// `Tier 2a (media_versions ORDER BY id FOR SHARE)` ->
/// `Tier 2c (media_entities ORDER BY id FOR SHARE)`.
///
/// Locking `media_versions` FIRST guarantees that a concurrent
/// `move_presentation_to_entity` (which holds `FOR UPDATE` on `media_versions`)
/// commits before we read `version.entity_id`, so we never wait on a deleted
/// provisional entity and silently drop user writes.
pub async fn resolve_version_data_keys_locked(
    tx: &mut Transaction<'_, Postgres>,
    version_ids: &[i64],
) -> AppResult<HashMap<i64, String>> {
    let (versions, entity_ids) = lock_version_entity_ids(tx, version_ids).await?;
    if entity_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let keys: HashMap<_, _> = sqlx::query_as::<_, (i64, String)>(
        "SELECT id, user_data_key FROM media_entities WHERE id = ANY($1) ORDER BY id FOR SHARE",
    )
    .bind(&entity_ids)
    .fetch_all(&mut **tx)
    .await?
    .into_iter()
    .collect();
    Ok(versions
        .into_iter()
        .filter_map(|(version, entity)| keys.get(&entity).map(|key| (version, key.clone())))
        .collect())
}

/// Convenience helper for single-version writes obeying Tier 2a -> Tier 2c.
pub async fn resolve_single_version_data_key_locked(
    tx: &mut Transaction<'_, Postgres>,
    version_id: i64,
) -> AppResult<Option<String>> {
    let mut map = resolve_version_data_keys_locked(tx, &[version_id]).await?;
    Ok(map.remove(&version_id))
}

/// Extracts normalized `(provider_lower, external_id_lower)` pairs for trusted
/// external providers (`Tmdb`, `Tvdb`, `Imdb`, `Bangumi`) from a `provider_ids` JSON object.
pub fn trusted_provider_pairs_from_json(value: &serde_json::Value) -> Vec<(String, String)> {
    trusted_provider_ids(value)
        .map(|(provider, id)| (provider.to_owned(), id))
        .collect()
}

/// A supplied identity needs positive evidence. Extra providers are fine, but
/// at least one ID must match and no shared provider may disagree.
pub fn has_trusted_provider_conflict(
    expected: &[(String, String)],
    actual_json: &serde_json::Value,
) -> bool {
    if expected.is_empty() {
        return false;
    }
    let actual = trusted_provider_pairs_from_json(actual_json);
    let mut matched = false;
    for (provider, expected_id) in expected {
        let Some((_, actual_id)) = actual
            .iter()
            .find(|(p, _)| p.eq_ignore_ascii_case(provider))
        else {
            continue;
        };
        if !expected_id.eq_ignore_ascii_case(actual_id) {
            return true;
        }
        matched = true;
    }
    !matched
}

/// Local identity observed during resolution, including evidence that the
/// source may lack (e.g. a direct Episode ID without a SeriesId).
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct MigrationTarget {
    pub version_id: i64,
    pub user_data_key: String,
    provider_ids: JsonValue,
    series_id: Option<i64>,
    series_key: Option<String>,
    series_provider_ids: Option<JsonValue>,
    parent_index_number: Option<i32>,
    index_number: Option<i32>,
}

const TARGET_COLUMNS: &str = "e.user_data_key, e.provider_ids, e.series_id,
    se.user_data_key AS series_key, se.provider_ids AS series_provider_ids,
    e.parent_index_number, e.index_number";

/// Capture local keys and TV hierarchy in one statement for the entire batch.
/// The snapshot is optimistic until both versions and entities are locked.
pub async fn migration_targets_for_versions(
    pool: &PgPool,
    version_ids: &[i64],
) -> AppResult<HashMap<i64, MigrationTarget>> {
    if version_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows = sqlx::query_as::<_, MigrationTarget>(trusted_sql!(
        r#"SELECT v.id AS version_id, {TARGET_COLUMNS}
             FROM media_versions v
             JOIN media_entities e ON e.id = v.entity_id
             LEFT JOIN media_versions sv ON sv.id = e.series_id
             LEFT JOIN media_entities se ON se.id = sv.entity_id
            WHERE v.id = ANY($1)"#
    ))
    .bind(version_ids)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(|row| (row.version_id, row)).collect())
}

impl MigrationTarget {
    fn matches_locked(
        &self,
        live: &LockedVersionEntity,
        series: Option<&LockedVersionEntity>,
    ) -> bool {
        if self.user_data_key != live.user_data_key
            || has_trusted_provider_conflict(
                &trusted_provider_pairs_from_json(&self.provider_ids),
                &live.provider_ids,
            )
        {
            return false;
        }
        if !matches!(live.media_type.as_str(), "Season" | "Episode") {
            return true;
        }
        if self.series_id != live.series_id
            || self.index_number != live.index_number
            || (live.media_type == "Episode"
                && self.parent_index_number != live.parent_index_number)
        {
            return false;
        }
        match (self.series_id, series) {
            (None, None) => true,
            (Some(_), Some(parent)) => {
                parent.media_type == "Series"
                    && self.series_key.as_ref() == Some(&parent.user_data_key)
                    && self.series_provider_ids.as_ref().is_some_and(|ids| {
                        !has_trusted_provider_conflict(
                            &trusted_provider_pairs_from_json(ids),
                            &parent.provider_ids,
                        )
                    })
            }
            _ => false,
        }
    }
}

/// Source identity and the selected local target are independently checked.
/// A source may know only an alias of the local canonical key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpectedMediaIdentity {
    pub media_type: String,
    pub trusted_providers: Vec<(String, String)>,
    pub series_providers: Vec<(String, String)>,
    pub parent_index_number: Option<i32>,
    pub index_number: Option<i32>,
    target: Option<Arc<MigrationTarget>>,
}

impl ExpectedMediaIdentity {
    fn matches_locked(
        &self,
        version_id: i64,
        live: &LockedVersionEntity,
        series: Option<&LockedVersionEntity>,
    ) -> bool {
        if !live.media_type.eq_ignore_ascii_case(&self.media_type)
            || has_trusted_provider_conflict(&self.trusted_providers, &live.provider_ids)
            || self.target.as_ref().is_some_and(|target| {
                target.version_id != version_id || !target.matches_locked(live, series)
            })
        {
            return false;
        }
        if !matches!(live.media_type.as_str(), "Season" | "Episode") {
            return true;
        }
        if self
            .index_number
            .is_some_and(|n| Some(n) != live.index_number)
            || (live.media_type == "Episode"
                && self
                    .parent_index_number
                    .is_some_and(|n| Some(n) != live.parent_index_number))
        {
            return false;
        }
        if self.series_providers.is_empty() {
            return true;
        }
        // Match key derivation: a trusted parent always supersedes a child's
        // possibly stale TmdbSeries tag.
        if let Some(parent) = series
            && !trusted_provider_pairs_from_json(&parent.provider_ids).is_empty()
        {
            return !has_trusted_provider_conflict(&self.series_providers, &parent.provider_ids);
        }
        let Some(tmdb) = normalized_provider_id(&live.provider_ids, "TmdbSeries") else {
            return false;
        };
        self.series_providers
            .iter()
            .any(|(p, id)| p.eq_ignore_ascii_case("tmdb") && id.eq_ignore_ascii_case(&tmdb))
    }
}

/// Live `user_data_key` returned by [`resolve_media_refs_locked`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedLockedKey {
    pub data_key: String,
    /// `true` only when a [`ResolvedMediaRef::DeferredProviderKey`] stayed
    /// deferred under lock (no live local entity existed yet).
    pub is_deferred: bool,
}

/// Content reference produced outside a database transaction by import/migration
/// resolvers and resolved strictly inside a transaction under the global lock
/// hierarchy (Tier 1d advisory -> Tier 2a versions -> Tier 2c entities).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedMediaRef {
    /// Migration references retain both source identity and the selected
    /// target. Plain local references resolve the live key without checks.
    LocalVersion {
        version_id: i64,
        expected: Option<ExpectedMediaIdentity>,
    },
    /// No local match was found before entering the transaction, but the source
    /// item carries a trusted external provider identity (never `entity:*`).
    /// Locked via Tier 1d advisory scope and re-checked inside the transaction
    /// against `media_entity_provider_ids` before falling back to `canonical_key`.
    DeferredProviderKey {
        canonical_key: String,
        media_type: String,
        /// `(provider_lower, external_id_lower)` for the item itself (`Movie`/`Series`)
        /// or parent `Series` (`Season`/`Episode`).
        lookup_providers: Vec<(String, String)>,
        /// Trusted providers for the item itself (used for child conflict checks
        /// on `Season`/`Episode` and direct checks on `Movie`/`Series`).
        item_providers: Vec<(String, String)>,
        parent_index_number: Option<i32>,
        index_number: Option<i32>,
    },
}

impl ResolvedMediaRef {
    pub fn local(version_id: i64) -> Self {
        Self::LocalVersion {
            version_id,
            expected: None,
        }
    }

    pub fn local_checked(
        version_id: i64,
        media_type: impl Into<String>,
        trusted_providers: Vec<(String, String)>,
    ) -> Self {
        Self::LocalVersion {
            version_id,
            expected: Some(ExpectedMediaIdentity {
                media_type: media_type.into(),
                trusted_providers,
                series_providers: Vec::new(),
                parent_index_number: None,
                index_number: None,
                target: None,
            }),
        }
    }

    /// Preserve the observed target through batching, including aliases that
    /// use a different source provider than the local canonical key.
    pub fn local_target(
        target: MigrationTarget,
        media_type: String,
        trusted_providers: Vec<(String, String)>,
        series_providers: Vec<(String, String)>,
        parent_index_number: Option<i32>,
        index_number: Option<i32>,
    ) -> Self {
        Self::LocalVersion {
            version_id: target.version_id,
            expected: Some(ExpectedMediaIdentity {
                media_type,
                trusted_providers,
                series_providers,
                parent_index_number,
                index_number,
                target: Some(Arc::new(target)),
            }),
        }
    }

    /// Stable deterministic grouping key so callers can keep source records
    /// targeting the same logical media in the same write batch.
    pub fn batch_group_key(&self) -> String {
        match self {
            Self::LocalVersion {
                version_id,
                expected,
            } => expected
                .as_ref()
                .and_then(|identity| identity.target.as_ref())
                .map(|target| format!("k:{}", target.user_data_key))
                .unwrap_or_else(|| format!("v:{version_id}")),
            Self::DeferredProviderKey { canonical_key, .. } => format!("k:{canonical_key}"),
        }
    }
}

/// Outcome of selecting a single unambiguous canonical work from filtered
/// local media candidates (shared across out-of-transaction resolution and
/// in-transaction Tier 1d re-checks).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CandidateSelection {
    Empty,
    Unique(i64),
    Ambiguous,
}

/// Selects a single version ID from already conflict-filtered candidates
/// `(version_id, library_id, user_data_key)`:
/// - Returns `Empty` when no candidate survived filtering.
/// - Returns `Ambiguous` when candidates span >1 distinct `user_data_key`.
/// - Otherwise returns `Unique(version_id)`, using `preferred_libraries`
///   strictly as a tie-breaker among candidates sharing the SAME canonical key.
pub fn select_unambiguous_candidate<'a, I>(
    candidates: I,
    preferred_libraries: Option<&HashSet<i64>>,
) -> CandidateSelection
where
    I: IntoIterator<Item = (i64, Option<i64>, &'a str)>,
{
    let mut distinct_udks: HashSet<&'a str> = HashSet::new();
    let mut first_ver: Option<i64> = None;
    let mut preferred_ver: Option<i64> = None;
    for (ver_id, lib_id, udk) in candidates {
        if first_ver.is_none() {
            first_ver = Some(ver_id);
        }
        if preferred_ver.is_none()
            && let (Some(pref), Some(lib)) = (preferred_libraries, lib_id)
            && pref.contains(&lib)
        {
            preferred_ver = Some(ver_id);
        }
        distinct_udks.insert(udk);
    }
    match preferred_ver.or(first_ver) {
        None => CandidateSelection::Empty,
        Some(id) if distinct_udks.len() == 1 => CandidateSelection::Unique(id),
        Some(_) => CandidateSelection::Ambiguous,
    }
}

async fn lock_deferred_scopes(
    tx: &mut Transaction<'_, Postgres>,
    refs: &[ResolvedMediaRef],
) -> AppResult<()> {
    let mut scopes = Vec::new();
    for r in refs {
        let ResolvedMediaRef::DeferredProviderKey {
            canonical_key,
            media_type,
            lookup_providers,
            item_providers,
            ..
        } = r
        else {
            continue;
        };
        if let Some(scope) = cross_library_key_lock_scope(canonical_key) {
            scopes.push(scope);
        }
        let scope_kind = if media_type == "Movie" {
            "movie"
        } else {
            "show"
        };
        let providers = if lookup_providers.is_empty() {
            item_providers
        } else {
            lookup_providers
        };
        for (provider, external_id) in providers {
            if !provider.is_empty() && !external_id.is_empty() {
                scopes.push(format!("udk:{scope_kind}:{provider}:{external_id}"));
            }
        }
    }
    if !scopes.is_empty() {
        lock_udk_scopes_advisory(tx, &scopes).await?;
    }
    Ok(())
}

/// Keep the original slot through both lookup routes. A hit that conflicts or
/// is ambiguous must never fall back to writing the deferred key.
#[derive(sqlx::FromRow)]
struct LandedCandidate {
    slot: i64,
    #[sqlx(flatten)]
    target: MigrationTarget,
}

async fn deferred_candidates(
    tx: &mut Transaction<'_, Postgres>,
    refs: &[ResolvedMediaRef],
) -> AppResult<HashMap<i64, Vec<MigrationTarget>>> {
    let mut slots = Vec::new();
    let mut types = Vec::new();
    let mut providers = Vec::new();
    let mut external_ids = Vec::new();
    let mut via_series = Vec::new();
    let mut parent_indices = Vec::new();
    let mut indices = Vec::new();
    for (slot, reference) in refs.iter().enumerate() {
        let ResolvedMediaRef::DeferredProviderKey {
            media_type,
            lookup_providers,
            item_providers,
            parent_index_number,
            index_number,
            ..
        } = reference
        else {
            continue;
        };
        let child = matches!(media_type.as_str(), "Season" | "Episode");
        let pairs = if child && lookup_providers.is_empty() {
            item_providers
        } else {
            lookup_providers
        };
        for (provider, id) in pairs {
            slots.push(slot as i64);
            types.push(media_type.clone());
            providers.push(provider.clone());
            external_ids.push(id.clone());
            via_series.push(child && !lookup_providers.is_empty());
            parent_indices.push(*parent_index_number);
            indices.push(*index_number);
        }
    }
    if slots.is_empty() {
        return Ok(HashMap::new());
    }

    let landed = sqlx::query_as::<_, LandedCandidate>(trusted_sql!(
        r#"WITH queries AS (
               SELECT * FROM UNNEST($1::bigint[], $2::text[], $3::text[], $4::text[],
                                    $5::boolean[], $6::integer[], $7::integer[])
                 AS q(slot, media_type, provider, external_id, via_series, parent_idx, idx)
           ), hits AS (
               SELECT q.slot, p.entity_id
                 FROM queries q
                 JOIN media_entity_provider_ids p
                   ON p.media_type = q.media_type
                  AND LOWER(p.provider) = q.provider
                  AND LOWER(p.external_id) = q.external_id
                WHERE NOT q.via_series
               UNION ALL
               SELECT q.slot, child.id
                 FROM queries q
                 JOIN media_entity_provider_ids p
                   ON p.media_type = 'Series'
                  AND LOWER(p.provider) = q.provider
                  AND LOWER(p.external_id) = q.external_id
                 JOIN media_versions parent ON parent.entity_id = p.entity_id
                 JOIN media_entities child
                   ON child.series_id = parent.id AND child.type = q.media_type
                  AND child.index_number IS NOT DISTINCT FROM q.idx
                  AND (q.media_type = 'Season'
                       OR child.parent_index_number IS NOT DISTINCT FROM q.parent_idx)
                WHERE q.via_series
           )
           SELECT hits.slot, e.primary_version_id AS version_id, {TARGET_COLUMNS}
             FROM hits
             JOIN media_entities e ON e.id = hits.entity_id
             LEFT JOIN media_versions sv ON sv.id = e.series_id
             LEFT JOIN media_entities se ON se.id = sv.entity_id
            WHERE e.primary_version_id IS NOT NULL
            ORDER BY hits.slot, e.date_created, e.id"#
    ))
    .bind(&slots)
    .bind(&types)
    .bind(&providers)
    .bind(&external_ids)
    .bind(&via_series)
    .bind(&parent_indices)
    .bind(&indices)
    .fetch_all(&mut **tx)
    .await?;

    let mut by_slot: HashMap<i64, Vec<MigrationTarget>> = HashMap::new();
    for row in landed {
        by_slot.entry(row.slot).or_default().push(row.target);
    }
    Ok(by_slot)
}

impl ResolvedMediaRef {
    fn promote_deferred(&self, hits: Option<&[MigrationTarget]>) -> Option<Cow<'_, Self>> {
        let Self::DeferredProviderKey {
            media_type,
            lookup_providers,
            item_providers,
            parent_index_number,
            index_number,
            ..
        } = self
        else {
            return Some(Cow::Borrowed(self));
        };
        let Some(hits) = hits else {
            return Some(Cow::Borrowed(self));
        };
        let series_providers = if matches!(media_type.as_str(), "Season" | "Episode") {
            lookup_providers.clone()
        } else {
            Vec::new()
        };
        let eligible = hits.iter().filter(|hit| {
            !has_trusted_provider_conflict(item_providers, &hit.provider_ids)
                && (series_providers.is_empty()
                    || hit
                        .series_provider_ids
                        .as_ref()
                        .is_some_and(|ids| !has_trusted_provider_conflict(&series_providers, ids)))
        });
        let candidates = eligible.map(|hit| (hit.version_id, None, hit.user_data_key.as_str()));
        let CandidateSelection::Unique(id) = select_unambiguous_candidate(candidates, None) else {
            return None;
        };
        let target = hits.iter().find(|hit| hit.version_id == id)?;
        Some(Cow::Owned(Self::local_target(
            target.clone(),
            media_type.clone(),
            item_providers.clone(),
            series_providers,
            *parent_index_number,
            *index_number,
        )))
    }

    fn lock_ids(&self) -> [Option<i64>; 2] {
        let Self::LocalVersion {
            version_id,
            expected,
        } = self
        else {
            return [None, None];
        };
        let parent = expected
            .as_ref()
            .and_then(|identity| identity.target.as_ref())
            .and_then(|target| target.series_id);
        [Some(*version_id), parent]
    }

    fn resolve_locked(
        &self,
        locked: &HashMap<i64, LockedVersionEntity>,
    ) -> Option<ResolvedLockedKey> {
        let (version_id, expected) = match self {
            Self::DeferredProviderKey { canonical_key, .. } => {
                return (!canonical_key.is_empty() && !is_entity_fallback_key(canonical_key)).then(
                    || ResolvedLockedKey {
                        data_key: canonical_key.clone(),
                        is_deferred: true,
                    },
                );
            }
            Self::LocalVersion {
                version_id,
                expected,
            } => (version_id, expected),
        };
        let live = locked.get(version_id)?;
        let series = live.series_id.and_then(|id| locked.get(&id));
        if let Some(identity) = expected
            && !identity.matches_locked(*version_id, live, series)
        {
            return None;
        }
        Some(ResolvedLockedKey {
            data_key: live.user_data_key.clone(),
            is_deferred: false,
        })
    }
}

/// Resolve all imports through the same verification path. Include observed
/// Series versions in the original sorted lock set so hierarchy verification
/// never acquires a version lock after an entity lock. A changed series_id
/// invalidates the snapshot even if its new parent was also in this batch.
pub async fn resolve_media_refs_locked(
    tx: &mut Transaction<'_, Postgres>,
    refs: &[ResolvedMediaRef],
) -> AppResult<Vec<Option<ResolvedLockedKey>>> {
    lock_deferred_scopes(tx, refs).await?;
    let landed = deferred_candidates(tx, refs).await?;
    let planned: Vec<_> = refs
        .iter()
        .enumerate()
        .map(|(slot, r)| r.promote_deferred(landed.get(&(slot as i64)).map(Vec::as_slice)))
        .collect();
    let version_ids: Vec<_> = planned
        .iter()
        .flatten()
        .flat_map(|r| r.lock_ids())
        .flatten()
        .collect();
    let locked = resolve_locked_version_entities(tx, &version_ids).await?;
    Ok(planned
        .into_iter()
        .map(|reference| reference.and_then(|r| r.resolve_locked(&locked)))
        .collect())
}

/// Merge `user_item_data`, `collection_items`, and `playlist_items` from `old_keys`
/// into `new_keys` inside an existing transaction (Tier 3 lock order: strictly after
/// `media_entities` have already been updated to their new `user_data_key`).
///
/// Only migrates source keys that:
/// 1. Have ZERO remaining live `media_entities` pointing to them (consistent
///    across all three tables; prevents cross-library alias resurrection), and
/// 2. Actually have rows in at least one state table (zero-lock fast path for
///    fresh scrapes).
pub async fn merge_content_keys_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    old_keys: &[String],
    new_keys: &[String],
) -> AppResult<()> {
    debug_assert_eq!(old_keys.len(), new_keys.len());
    if old_keys.is_empty() {
        return Ok(());
    }

    let mut filtered_old = Vec::with_capacity(old_keys.len());
    let mut filtered_new = Vec::with_capacity(new_keys.len());
    let mut seen = HashSet::with_capacity(old_keys.len());
    for (old_key, new_key) in old_keys.iter().zip(new_keys.iter()) {
        if !old_key.is_empty()
            && !new_key.is_empty()
            && old_key != new_key
            && seen.insert((old_key.as_str(), new_key.as_str()))
        {
            filtered_old.push(old_key.clone());
            filtered_new.push(new_key.clone());
        }
    }
    if filtered_old.is_empty() {
        return Ok(());
    }

    // Step 0: Filter once to inactive source keys that actually have stored rows.
    let active_pairs: Vec<(String, String)> = sqlx::query_as(
        r#"SELECT DISTINCT m.old_key, m.new_key
             FROM UNNEST($1::text[], $2::text[]) AS m(old_key, new_key)
            WHERE m.old_key <> m.new_key
              AND NOT EXISTS (
                  SELECT 1 FROM media_entities e WHERE e.user_data_key = m.old_key
              )
              AND (
                  EXISTS (SELECT 1 FROM user_item_data u WHERE u.data_key = m.old_key)
                  OR EXISTS (SELECT 1 FROM collection_items c WHERE c.data_key = m.old_key)
                  OR EXISTS (SELECT 1 FROM playlist_items p WHERE p.data_key = m.old_key)
              )
            ORDER BY m.old_key, m.new_key"#,
    )
    .bind(&filtered_old)
    .bind(&filtered_new)
    .fetch_all(&mut **tx)
    .await?;

    if active_pairs.is_empty() {
        return Ok(());
    }

    let active_old: Vec<String> = active_pairs.iter().map(|(o, _)| o.clone()).collect();
    let active_new: Vec<String> = active_pairs.iter().map(|(_, n)| n.clone()).collect();

    // 1a. Merge user_item_data rows strictly obeying Tier 3b ascending
    // `(user_id, data_key)` lock order:
    // - Lock ONLY inactive source rows (`data_key = ANY($1)`). Step 0 already
    //   proved zero live `media_entities` reference them, so concurrent normal
    //   playstate writes can never contend on these source keys.
    // - Do NOT pre-lock existing target rows before the UPSERT; instead let the
    //   ordered `INSERT ... ORDER BY user_id, new_key ON CONFLICT DO UPDATE`
    //   acquire and fuse target rows in strictly ascending `(user_id, data_key)`
    //   order (identical to `mark_played_many` / `mark_unplayed_many`),
    //   eliminating cross-library missing-target-key deadlocks.
    // - Keep `(played, playback_position_ticks, hide_from_resume, playback_position_updated_at)`
    //   together from the newest update so a newer rewatch is never swallowed by an old `played=true`.
    // Single source of truth for watch-state dominance & explicit manual-reset
    // protection during content-key merges (mirrors `playstate::merge_imported_user_data_batch`).
    let row_is_explicit_unplayed = |p: &str| {
        format!(
            "(NOT {p}played AND {p}playback_position_ticks = 0 AND {p}play_count = 0 AND {p}last_played_date IS NULL AND {p}playback_position_updated_at IS NOT NULL)"
        )
    };
    let agg_reset = row_is_explicit_unplayed("");
    let excluded_reset = row_is_explicit_unplayed("EXCLUDED.");
    let target_reset = row_is_explicit_unplayed("user_item_data.");
    let target_no_watch = "(user_item_data.playback_position_updated_at IS NULL AND user_item_data.last_played_date IS NULL AND NOT user_item_data.played AND user_item_data.playback_position_ticks = 0 AND user_item_data.play_count = 0)";
    let excluded_has_watch = "(EXCLUDED.played OR EXCLUDED.playback_position_ticks > 0 OR EXCLUDED.play_count > 0 OR EXCLUDED.last_played_date IS NOT NULL OR EXCLUDED.playback_position_updated_at IS NOT NULL)";
    let excluded_wins = format!(
        "((\
            COALESCE(EXCLUDED.playback_position_updated_at, EXCLUDED.last_played_date) IS NOT NULL \
            AND (\
                COALESCE(user_item_data.playback_position_updated_at, user_item_data.last_played_date) IS NULL \
                OR COALESCE(EXCLUDED.playback_position_updated_at, EXCLUDED.last_played_date) \
                   > COALESCE(user_item_data.playback_position_updated_at, user_item_data.last_played_date)\
            )\
        ) OR ({target_no_watch} AND {excluded_has_watch}))"
    );

    // Break timestamp ties using the source count, before MAX over siblings
    // replaces it with the aggregate. Newer resets still win by timestamp.
    let migrated_user_rows: Vec<(Uuid, String)> = sqlx::query_as(trusted_sql!(
        r#"WITH raw_mapping AS (
               SELECT old_key, new_key
                 FROM UNNEST($1::text[], $2::text[]) AS m(old_key, new_key)
           ),
           locked_sources AS (
               SELECT u.*, m.new_key
                 FROM user_item_data u
                 JOIN raw_mapping m ON m.old_key = u.data_key
                ORDER BY u.user_id, u.data_key COLLATE "C"
                  FOR UPDATE OF u
           ),
           aggregated AS (
               SELECT DISTINCT ON (user_id, new_key)
                      user_id,
                      new_key,
                      playback_position_ticks,
                      CASE WHEN {agg_reset} THEN 0 ELSE MAX(play_count) OVER siblings END AS play_count,
                      BOOL_OR(is_favorite) OVER siblings AS is_favorite,
                      played,
                      CASE WHEN {agg_reset} THEN NULL ELSE MAX(last_played_date) OVER siblings END AS last_played_date,
                      COALESCE(rating, MAX(rating) OVER siblings) AS rating,
                      hide_from_resume,
                      playback_position_updated_at
                 FROM locked_sources
               WINDOW siblings AS (PARTITION BY user_id, new_key)
                ORDER BY user_id, new_key,
                         COALESCE(playback_position_updated_at, last_played_date) DESC NULLS LAST,
                         (played OR playback_position_ticks > 0 OR play_count > 0) DESC,
                         played DESC, playback_position_ticks DESC,
                         locked_sources.play_count DESC, data_key COLLATE "C" ASC
           ),
           upserted AS (
               INSERT INTO user_item_data (
                   user_id, data_key, playback_position_ticks, play_count, is_favorite,
                   played, last_played_date, rating, hide_from_resume, playback_position_updated_at
               )
               SELECT user_id, new_key, playback_position_ticks, play_count, is_favorite,
                      played, last_played_date, rating, hide_from_resume, playback_position_updated_at
                 FROM aggregated
                ORDER BY user_id, new_key COLLATE "C"
               ON CONFLICT (user_id, data_key) DO UPDATE SET
                   playback_position_ticks = CASE WHEN {excluded_wins} THEN EXCLUDED.playback_position_ticks ELSE user_item_data.playback_position_ticks END,
                   played = CASE WHEN {excluded_wins} THEN EXCLUDED.played ELSE user_item_data.played END,
                   hide_from_resume = CASE WHEN {excluded_wins} THEN EXCLUDED.hide_from_resume ELSE user_item_data.hide_from_resume END,
                   playback_position_updated_at = GREATEST(
                       user_item_data.playback_position_updated_at,
                       EXCLUDED.playback_position_updated_at
                   ),
                   play_count = CASE
                       WHEN {excluded_wins} AND {excluded_reset} THEN 0
                       WHEN NOT {excluded_wins} AND {target_reset} THEN 0
                       ELSE GREATEST(user_item_data.play_count, EXCLUDED.play_count)
                   END,
                   is_favorite = user_item_data.is_favorite OR EXCLUDED.is_favorite,
                   last_played_date = CASE
                       WHEN {excluded_wins} AND {excluded_reset} THEN NULL
                       WHEN NOT {excluded_wins} AND {target_reset} THEN NULL
                       ELSE GREATEST(user_item_data.last_played_date, EXCLUDED.last_played_date)
                   END,
                   rating = COALESCE(user_item_data.rating, EXCLUDED.rating)
               RETURNING 1
           )
           SELECT DISTINCT src.user_id, src.data_key
             FROM locked_sources src
            WHERE EXISTS (SELECT 1 FROM upserted)"#
    ))
    .bind(&active_old)
    .bind(&active_new)
    .fetch_all(&mut **tx)
    .await?;

    // 1b. Delete ONLY the exact `(user_id, data_key)` source rows locked and
    // fused by Step 1a so no concurrent user write can ever be deleted without
    // first being merged.
    if !migrated_user_rows.is_empty() {
        let migrated_users: Vec<Uuid> = migrated_user_rows.iter().map(|(u, _)| *u).collect();
        let migrated_keys: Vec<String> = migrated_user_rows.into_iter().map(|(_, k)| k).collect();
        sqlx::query(
            r#"DELETE FROM user_item_data u
                USING UNNEST($1::uuid[], $2::text[]) AS migrated(user_id, data_key)
                WHERE u.user_id = migrated.user_id
                  AND u.data_key = migrated.data_key"#,
        )
        .bind(&migrated_users)
        .bind(&migrated_keys)
        .execute(&mut **tx)
        .await?;
    }

    // 2. Migrate collection_items obeying Tier 3a -> Tier 3b:
    // Lock affected parent `collections` rows in ascending `id` order FIRST
    // (aligning with `collections::add_items` and `collections::upsert_imported`,
    // which lock the parent collection before touching `collection_items`), then
    // re-read and migrate `collection_items` in ascending `(collection_id, data_key)` order.
    let touched_collections: Vec<i64> = sqlx::query_scalar(
        r#"SELECT id
             FROM collections
            WHERE id IN (
                SELECT DISTINCT collection_id
                  FROM collection_items
                 WHERE data_key = ANY($1)
            )
            ORDER BY id
              FOR SHARE"#,
    )
    .bind(&active_old)
    .fetch_all(&mut **tx)
    .await?;
    if !touched_collections.is_empty() {
        sqlx::query(
            r#"WITH raw_mapping AS (
                   SELECT old_key, new_key
                     FROM UNNEST($1::text[], $2::text[]) AS m(old_key, new_key)
               ),
               deduped AS (
                   SELECT DISTINCT ON (c.collection_id, m.new_key)
                          c.collection_id, m.new_key, c.sort_order, c.added_at
                     FROM collection_items c
                     JOIN raw_mapping m ON m.old_key = c.data_key
                    WHERE c.collection_id = ANY($3)
                    ORDER BY c.collection_id, m.new_key, c.sort_order, c.added_at
               )
               INSERT INTO collection_items (collection_id, data_key, sort_order, added_at)
               SELECT collection_id, new_key, sort_order, added_at
                 FROM deduped
                ORDER BY collection_id, new_key
               ON CONFLICT (collection_id, data_key) DO UPDATE SET
                   sort_order = EXCLUDED.sort_order,
                   added_at = EXCLUDED.added_at
               WHERE (EXCLUDED.sort_order, EXCLUDED.added_at)
                   < (collection_items.sort_order, collection_items.added_at)"#,
        )
        .bind(&active_old)
        .bind(&active_new)
        .bind(&touched_collections)
        .execute(&mut **tx)
        .await?;

        sqlx::query(
            "DELETE FROM collection_items WHERE collection_id = ANY($1) AND data_key = ANY($2)",
        )
        .bind(&touched_collections)
        .bind(&active_old)
        .execute(&mut **tx)
        .await?;
    }

    // 3. Repoint playlist_items obeying Tier 3a -> Tier 3b: lock affected parent
    // `playlists` rows in ascending `id` order before updating `playlist_items`.
    let touched_playlists: Vec<i64> = sqlx::query_scalar(
        r#"SELECT id
             FROM playlists
            WHERE id IN (
                SELECT DISTINCT playlist_id
                  FROM playlist_items
                 WHERE data_key = ANY($1)
            )
            ORDER BY id
              FOR SHARE"#,
    )
    .bind(&active_old)
    .fetch_all(&mut **tx)
    .await?;
    if !touched_playlists.is_empty() {
        sqlx::query(
            r#"WITH raw_mapping AS (
                   SELECT DISTINCT ON (old_key) old_key, new_key
                     FROM UNNEST($1::text[], $2::text[]) AS m(old_key, new_key)
                    ORDER BY old_key, new_key
               )
               UPDATE playlist_items p
                  SET data_key = m.new_key
                 FROM raw_mapping m
                WHERE p.playlist_id = ANY($3)
                  AND p.data_key = m.old_key"#,
        )
        .bind(&active_old)
        .bind(&active_new)
        .bind(&touched_playlists)
        .execute(&mut **tx)
        .await?;
    }

    Ok(())
}

/// Recompute and persist `media_entities.user_data_key` for an already-locked
/// batch of entity IDs, then safely merge eligible user/collection/playlist keys
/// according to `mode` and [`KeySyncExtra`].
///
/// Callers MUST have already locked all `entity_ids` in ascending UUID order
/// (Tier 2c) before invoking this function.
pub async fn sync_locked_entities_user_data_keys(
    tx: &mut Transaction<'_, Postgres>,
    entity_ids: &[i64],
    extra: &KeySyncExtra,
    mode: KeySyncMode,
) -> AppResult<()> {
    if entity_ids.is_empty() && extra.absorbed_source_keys.is_empty() {
        return Ok(());
    }

    #[derive(sqlx::FromRow)]
    struct EntityIdentityRow {
        id: i64,
        r#type: String,
        provider_ids: JsonValue,
        user_data_key: String,
        parent_index_number: Option<i32>,
        index_number: Option<i32>,
        series_provider_ids: Option<JsonValue>,
    }

    let mut all_query_ids = entity_ids.to_vec();
    for (_, target_id) in &extra.absorbed_source_keys {
        all_query_ids.push(*target_id);
    }
    all_query_ids.extend(extra.repointed_descendant_ids.iter().copied());
    all_query_ids.extend(extra.reidentify_entity_ids.iter().copied());
    all_query_ids.sort_unstable();
    all_query_ids.dedup();

    let repointed_set: HashSet<i64> = extra.repointed_descendant_ids.iter().copied().collect();
    let reidentify_set: HashSet<i64> = extra.reidentify_entity_ids.iter().copied().collect();
    let forbidden_set: HashSet<&str> = extra
        .forbidden_source_keys
        .iter()
        .map(String::as_str)
        .collect();

    let rows: Vec<EntityIdentityRow> = sqlx::query_as(
        r#"SELECT entity.id,
                  entity.type AS "type",
                  entity.provider_ids,
                  entity.user_data_key,
                  entity.parent_index_number,
                  entity.index_number,
                  series_entity.provider_ids AS series_provider_ids
             FROM media_entities entity
             LEFT JOIN media_versions series_version ON series_version.id = entity.series_id
             LEFT JOIN media_entities series_entity ON series_entity.id = series_version.entity_id
            WHERE entity.id = ANY($1)
            ORDER BY entity.id"#,
    )
    .bind(&all_query_ids)
    .fetch_all(&mut **tx)
    .await?;

    let mut update_ids = Vec::new();
    let mut update_keys = Vec::new();
    let mut merge_old_keys = Vec::new();
    let mut merge_new_keys = Vec::new();
    let mut final_key_by_entity: HashMap<i64, String> = HashMap::with_capacity(rows.len());

    for row in rows {
        let derived = derive_entity_user_data_keys(
            row.id,
            &row.r#type,
            &row.provider_ids,
            row.series_provider_ids.as_ref(),
            row.parent_index_number,
            row.index_number,
        );
        final_key_by_entity.insert(row.id, derived.canonical_key.clone());
        if derived.canonical_key != row.user_data_key {
            update_ids.push(row.id);
            update_keys.push(derived.canonical_key.clone());
            let effective_mode = if reidentify_set.contains(&row.id) {
                KeySyncMode::Reidentify
            } else {
                mode
            };
            let mut sources = collect_safe_merge_source_keys(
                row.id,
                &row.user_data_key,
                &derived,
                effective_mode,
            );
            if effective_mode == KeySyncMode::Enrich
                && repointed_set.contains(&row.id)
                && !is_entity_fallback_key(&derived.canonical_key)
                && !sources.iter().any(|k| k == &row.user_data_key)
            {
                sources.push(row.user_data_key.clone());
            }
            for source_key in sources {
                if !forbidden_set.contains(source_key.as_str()) {
                    merge_old_keys.push(source_key);
                    merge_new_keys.push(derived.canonical_key.clone());
                }
            }
        }
    }

    if mode == KeySyncMode::Enrich {
        for (source_key, target_entity_id) in &extra.absorbed_source_keys {
            if forbidden_set.contains(source_key.as_str()) {
                continue;
            }
            if let Some(target_key) = final_key_by_entity.get(target_entity_id)
                && source_key != target_key
                && (!is_entity_fallback_key(target_key) || is_entity_fallback_key(source_key))
            {
                merge_old_keys.push(source_key.clone());
                merge_new_keys.push(target_key.clone());
            }
        }
    }

    if !update_ids.is_empty() {
        sqlx::query(
            r#"UPDATE media_entities entity
                  SET user_data_key = updated.new_key
                 FROM UNNEST($1::bigint[], $2::text[]) AS updated(id, new_key)
                WHERE entity.id = updated.id
                  AND entity.user_data_key IS DISTINCT FROM updated.new_key"#,
        )
        .bind(&update_ids)
        .bind(&update_keys)
        .execute(&mut **tx)
        .await?;
    }

    if !merge_old_keys.is_empty() {
        merge_content_keys_in_tx(tx, &merge_old_keys, &merge_new_keys).await?;
    }

    Ok(())
}

/// Migrate absorbed provisional keys from deleted secondary entities into
/// `target_entity_id`'s `user_data_key` (used by manual version merge AFTER the
/// unused secondary entities have been deleted).
pub async fn merge_absorbed_entity_keys_into_target(
    tx: &mut Transaction<'_, Postgres>,
    source_keys: &[String],
    target_entity_id: i64,
) -> AppResult<()> {
    if source_keys.is_empty() {
        return Ok(());
    }
    let Some(target_key) =
        sqlx::query_scalar::<_, String>("SELECT user_data_key FROM media_entities WHERE id = $1")
            .bind(target_entity_id)
            .fetch_optional(&mut **tx)
            .await?
    else {
        return Ok(());
    };
    let old_keys: Vec<String> = source_keys
        .iter()
        .filter(|key| *key != &target_key)
        .cloned()
        .collect();
    if old_keys.is_empty() {
        return Ok(());
    }
    let new_keys = vec![target_key; old_keys.len()];
    merge_content_keys_in_tx(tx, &old_keys, &new_keys).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn trusted_identity_requires_overlap_without_contradictions() {
        let ids = trusted_provider_pairs_from_json(&json!({"Tmdb": "100", "Imdb": "TT7"}));
        for actual in [
            json!({}),
            json!({"Tvdb": "100"}),
            json!({"Tmdb": "100", "Imdb": "tt999"}),
        ] {
            assert!(has_trusted_provider_conflict(&ids, &actual));
        }
        let enriched = json!({"IMDB": " tt7 ", "Tvdb": "200"});
        assert!(!has_trusted_provider_conflict(&ids, &enriched));
        assert!(!has_trusted_provider_conflict(&[], &enriched));
    }

    #[test]
    fn episode_requires_source_coordinates_and_the_live_series() {
        let expected = ExpectedMediaIdentity {
            media_type: "Episode".into(),
            trusted_providers: Vec::new(),
            series_providers: vec![("tmdb".into(), "100".into())],
            parent_index_number: Some(0),
            index_number: Some(1),
            target: None,
        };
        let mut episode = LockedVersionEntity {
            id: 22,
            user_data_key: "episode:tmdb:100:s0:e1".into(),
            media_type: "Episode".into(),
            provider_ids: json!({"TmdbSeries": "100"}),
            series_id: Some(11),
            parent_index_number: Some(0),
            index_number: Some(1),
        };
        let mut series = LockedVersionEntity {
            id: 10,
            user_data_key: "series:tmdb:100".into(),
            media_type: "Series".into(),
            provider_ids: json!({"Tmdb": "100"}),
            series_id: None,
            parent_index_number: None,
            index_number: None,
        };
        assert!(expected.matches_locked(23, &episode, Some(&series)));
        episode.parent_index_number = Some(1);
        assert!(!expected.matches_locked(23, &episode, Some(&series)));
        episode.parent_index_number = Some(0);
        episode.index_number = None;
        assert!(!expected.matches_locked(23, &episode, Some(&series)));
        episode.index_number = Some(1);
        series.provider_ids = json!({"Imdb": "tt999"});
        assert!(!expected.matches_locked(23, &episode, Some(&series)));
    }

    #[test]
    fn movie_derives_tmdb_over_imdb_over_tvdb_with_aliases() {
        let id = 42_i64;
        let keys = derive_entity_user_data_keys(
            id,
            "Movie",
            &json!({ "Imdb": "TT1375666 ", "Tmdb": " 27205 ", "Tvdb": "999" }),
            None,
            None,
            None,
        );
        assert_eq!(keys.canonical_key, "movie:tmdb:27205");
        assert_eq!(
            keys.alias_keys,
            vec!["movie:imdb:tt1375666", "movie:tvdb:999"]
        );
        assert_eq!(
            cross_library_key_lock_scope(&keys.canonical_key).as_deref(),
            Some("udk:movie:tmdb:27205")
        );
        assert_eq!(
            cross_library_key_lock_scope("episode:imdb:tt0903747:s1:e1").as_deref(),
            Some("udk:show:imdb:tt0903747")
        );
        assert_eq!(
            cross_library_key_lock_scope("episode:tmdb_id:900").as_deref(),
            Some("udk:show:tmdb:900")
        );
        assert_eq!(
            cross_library_key_lock_scope("season:tvdb_id:777").as_deref(),
            Some("udk:show:tvdb:777")
        );
        assert_eq!(
            cross_library_scopes_for_provider_ids(
                "Episode",
                &json!({ "Tmdb": "900", "TmdbSeries": "200" })
            ),
            vec![
                "udk:show:tmdb:200".to_string(),
                "udk:show:tmdb:900".to_string()
            ]
        );
        assert_eq!(cross_library_key_lock_scope(&entity_fallback_key(id)), None);
    }

    #[test]
    fn movie_without_tmdb_falls_back_to_imdb_then_tvdb_then_entity() {
        let id = 42_i64;
        let imdb = derive_entity_user_data_keys(
            id,
            "Movie",
            &json!({ "Imdb": "tt0133093", "Tvdb": "111" }),
            None,
            None,
            None,
        );
        assert_eq!(imdb.canonical_key, "movie:imdb:tt0133093");
        assert_eq!(imdb.alias_keys, vec!["movie:tvdb:111"]);

        let unscraped = derive_entity_user_data_keys(id, "Movie", &json!({}), None, None, None);
        assert_eq!(unscraped.canonical_key, format!("entity:{id}"));
        assert!(unscraped.alias_keys.is_empty());
    }

    #[test]
    fn series_derives_tmdb_over_tvdb_over_imdb() {
        let id = 42_i64;
        let keys = derive_entity_user_data_keys(
            id,
            "Series",
            &json!({ "Imdb": "tt0903747", "Tvdb": "81189", "Tmdb": "1396" }),
            None,
            None,
            None,
        );
        assert_eq!(keys.canonical_key, "series:tmdb:1396");
        assert_eq!(
            keys.alias_keys,
            vec!["series:tvdb:81189", "series:imdb:tt0903747"]
        );
    }

    #[test]
    fn season_prefers_parent_series_provider_and_ignores_stale_tmdb_series() {
        let id = 42_i64;
        let new_series_ids = json!({ "Tmdb": "222" });
        let stale_season_ids = json!({ "Tmdb": "3572", "TmdbSeries": "111" });
        let keys = derive_entity_user_data_keys(
            id,
            "Season",
            &stale_season_ids,
            Some(&new_series_ids),
            None,
            Some(1),
        );
        assert_eq!(keys.canonical_key, "season:tmdb:222:s1");
        assert!(
            !keys.alias_keys.contains(&"season:tmdb:111:s1".to_string()),
            "Stale child TmdbSeries must NEVER become an alias when parent Series has trusted IDs"
        );
        assert_eq!(keys.alias_keys, vec!["season:tmdb_id:3572"]);
    }

    #[test]
    fn episode_prefers_parent_series_provider_and_ignores_stale_tmdb_series() {
        let id = 42_i64;
        let new_series_ids = json!({ "Tmdb": "222", "Tvdb": "888" });
        let stale_ep_ids = json!({
            "Tmdb": "62085",
            "TmdbSeries": "111",
            "Tvdb": "349232",
            "Imdb": "tt0959621"
        });
        let keys = derive_entity_user_data_keys(
            id,
            "Episode",
            &stale_ep_ids,
            Some(&new_series_ids),
            Some(1),
            Some(1),
        );
        assert_eq!(keys.canonical_key, "episode:tmdb:222:s1:e1");
        assert!(
            !keys
                .alias_keys
                .contains(&"episode:tmdb:111:s1:e1".to_string()),
            "Stale child TmdbSeries from old show must NOT appear in alias_keys"
        );
        assert_eq!(
            keys.alias_keys,
            vec![
                "episode:tvdb:888:s1:e1",
                "episode:tmdb_id:62085",
                "episode:tvdb_id:349232",
                "episode:imdb_id:tt0959621",
            ]
        );
    }

    #[test]
    fn episode_uses_tmdb_series_fallback_only_when_parent_series_ids_absent() {
        let id = 42_i64;
        let ep_ids = json!({ "Tmdb": "62085", "TmdbSeries": "1396" });
        let keys = derive_entity_user_data_keys(id, "Episode", &ep_ids, None, Some(1), Some(2));
        assert_eq!(keys.canonical_key, "episode:tmdb:1396:s1:e2");
        assert_eq!(keys.alias_keys, vec!["episode:tmdb_id:62085"]);
    }

    #[test]
    fn safe_merge_respects_mode_unchanged_key_and_reidentify_isolation() {
        let id = 42_i64;
        let fallback = entity_fallback_key(id);
        let movie_b = EntityUserDataKeys {
            canonical_key: "movie:tmdb:222".into(),
            alias_keys: vec!["movie:imdb:tt0000222".into()],
        };

        // Provisional -> identified under Enrich: merges fallback + alias recovery.
        assert_eq!(
            collect_safe_merge_source_keys(id, &fallback, &movie_b, KeySyncMode::Enrich),
            vec![fallback.clone(), "movie:imdb:tt0000222".to_string()]
        );

        // Unchanged canonical key: MUST NOT submit aliases again (prevents #9 & #22).
        assert!(
            collect_safe_merge_source_keys(id, "movie:tmdb:222", &movie_b, KeySyncMode::Enrich)
                .is_empty()
        );

        // IMDb-only -> TMDB+IMDb enrichment: merges old IMDb key into TMDB key.
        assert_eq!(
            collect_safe_merge_source_keys(
                id,
                "movie:imdb:tt0000222",
                &movie_b,
                KeySyncMode::Enrich
            ),
            vec!["movie:imdb:tt0000222".to_string()]
        );

        // Re-identify mode: NEVER merges ANY old key or alias!
        assert!(
            collect_safe_merge_source_keys(id, "movie:tmdb:111", &movie_b, KeySyncMode::Reidentify)
                .is_empty()
        );

        // Metadata reset (tmdb:111 -> entity:id): NEVER migrates back to fallback!
        let reset_keys = EntityUserDataKeys {
            canonical_key: fallback.clone(),
            alias_keys: Vec::new(),
        };
        assert!(
            collect_safe_merge_source_keys(id, "movie:tmdb:111", &reset_keys, KeySyncMode::Enrich)
                .is_empty()
        );
    }

    #[test]
    fn bangumi_keys_generate_stable_identity_and_yield_to_tmdb() {
        let id = 42_i64;

        let bgm_movie = derive_entity_user_data_keys(
            id,
            "Movie",
            &json!({ "Bangumi": " 400603 " }),
            None,
            None,
            None,
        );
        assert_eq!(bgm_movie.canonical_key, "movie:bangumi:400603");
        assert!(bgm_movie.alias_keys.is_empty());

        let bgm_series = derive_entity_user_data_keys(
            id,
            "Series",
            &json!({ "Bangumi": "400602" }),
            None,
            None,
            None,
        );
        assert_eq!(bgm_series.canonical_key, "series:bangumi:400602");
        assert!(bgm_series.alias_keys.is_empty());

        let bgm_episode = derive_entity_user_data_keys(
            id,
            "Episode",
            &json!({ "Bangumi": "900101" }),
            Some(&json!({ "Bangumi": "400602" })),
            Some(1),
            Some(1),
        );
        assert_eq!(bgm_episode.canonical_key, "episode:bangumi:400602:s1:e1");
        assert_eq!(bgm_episode.alias_keys, vec!["episode:bangumi_id:900101"]);

        // Dual TMDB + Bangumi items keep TMDB as canonical key and Bangumi as lowest-priority alias.
        let dual_movie = derive_entity_user_data_keys(
            id,
            "Movie",
            &json!({ "Bangumi": "400603", "Tmdb": "27205" }),
            None,
            None,
            None,
        );
        assert_eq!(dual_movie.canonical_key, "movie:tmdb:27205");
        assert_eq!(dual_movie.alias_keys, vec!["movie:bangumi:400603"]);

        let dual_series = derive_entity_user_data_keys(
            id,
            "Series",
            &json!({
                "Bangumi": "400602",
                "Imdb": "tt22248376",
                "Tvdb": "424536",
                "Tmdb": "209867"
            }),
            None,
            None,
            None,
        );
        assert_eq!(dual_series.canonical_key, "series:tmdb:209867");
        assert_eq!(
            dual_series.alias_keys,
            vec![
                "series:tvdb:424536",
                "series:imdb:tt22248376",
                "series:bangumi:400602",
            ]
        );
        assert_eq!(
            trusted_provider_pairs_from_json(&json!({ "Bangumi": "400602", "Tmdb": "209867" })),
            vec![
                ("tmdb".to_string(), "209867".to_string()),
                ("bangumi".to_string(), "400602".to_string()),
            ]
        );
    }
}
