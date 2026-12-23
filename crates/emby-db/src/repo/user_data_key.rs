//! Content-addressed `user_data_key` derivation, locked version-to-key resolution,
//! and transactional state migration.
//!
//! Aligns with Emby's `UserDataKey` model so watch progress, play counts,
//! favorites, ratings, collections, and playlists bind to logical content
//! identity rather than volatile `media_versions(id)` rows.

use emby_core::error::AppResult;
use serde_json::Value as JsonValue;
use sqlx::{Postgres, Transaction};
use std::collections::{HashMap, HashSet};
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
        "Movie" => {
            for provider in ["Tmdb", "Imdb", "Tvdb"] {
                if let Some(id) = normalized_provider_id(provider_ids, provider) {
                    push_unique(
                        &mut candidates,
                        &mut seen,
                        format!("movie:{}:{id}", provider.to_ascii_lowercase()),
                    );
                }
            }
        }
        "Series" => {
            for provider in ["Tmdb", "Tvdb", "Imdb"] {
                if let Some(id) = normalized_provider_id(provider_ids, provider) {
                    push_unique(
                        &mut candidates,
                        &mut seen,
                        format!("series:{}:{id}", provider.to_ascii_lowercase()),
                    );
                }
            }
        }
        "Season" => {
            if let Some(season_number) = index_number {
                let mut from_parent = false;
                if let Some(series_ids) = series_provider_ids {
                    for provider in ["Tmdb", "Tvdb", "Imdb"] {
                        if let Some(series_id) = normalized_provider_id(series_ids, provider) {
                            from_parent = true;
                            push_unique(
                                &mut candidates,
                                &mut seen,
                                format!(
                                    "season:{}:{series_id}:s{season_number}",
                                    provider.to_ascii_lowercase()
                                ),
                            );
                        }
                    }
                }
                if !from_parent
                    && let Some(series_tmdb) = normalized_provider_id(provider_ids, "TmdbSeries")
                {
                    push_unique(
                        &mut candidates,
                        &mut seen,
                        format!("season:tmdb:{series_tmdb}:s{season_number}"),
                    );
                }
            }
            for provider in ["Tmdb", "Tvdb", "Imdb"] {
                if let Some(id) = normalized_provider_id(provider_ids, provider) {
                    push_unique(
                        &mut candidates,
                        &mut seen,
                        format!("season:{}_id:{id}", provider.to_ascii_lowercase()),
                    );
                }
            }
        }
        "Episode" => {
            if let (Some(season_number), Some(episode_number)) = (parent_index_number, index_number)
            {
                let mut from_parent = false;
                if let Some(series_ids) = series_provider_ids {
                    for provider in ["Tmdb", "Tvdb", "Imdb"] {
                        if let Some(series_id) = normalized_provider_id(series_ids, provider) {
                            from_parent = true;
                            push_unique(
                                &mut candidates,
                                &mut seen,
                                format!(
                                    "episode:{}:{series_id}:s{season_number}:e{episode_number}",
                                    provider.to_ascii_lowercase()
                                ),
                            );
                        }
                    }
                }
                if !from_parent
                    && let Some(series_tmdb) = normalized_provider_id(provider_ids, "TmdbSeries")
                {
                    push_unique(
                        &mut candidates,
                        &mut seen,
                        format!("episode:tmdb:{series_tmdb}:s{season_number}:e{episode_number}"),
                    );
                }
            }
            for provider in ["Tmdb", "Tvdb", "Imdb"] {
                if let Some(id) = normalized_provider_id(provider_ids, provider) {
                    push_unique(
                        &mut candidates,
                        &mut seen,
                        format!("episode:{}_id:{id}", provider.to_ascii_lowercase()),
                    );
                }
            }
        }
        other => {
            let prefix = other.trim().to_ascii_lowercase();
            if !prefix.is_empty() {
                for provider in ["Tmdb", "Imdb", "Tvdb"] {
                    if let Some(id) = normalized_provider_id(provider_ids, provider) {
                        push_unique(
                            &mut candidates,
                            &mut seen,
                            format!("{prefix}:{}:{id}", provider.to_ascii_lowercase()),
                        );
                    }
                }
            }
        }
    }

    if candidates.is_empty() {
        return EntityUserDataKeys {
            canonical_key: entity_fallback_key(entity_id),
            alias_keys: Vec::new(),
        };
    }

    let mut iter = candidates.into_iter();
    let canonical_key = iter.next().expect("non-empty candidates");
    let alias_keys = iter.collect();
    EntityUserDataKeys {
        canonical_key,
        alias_keys,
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
/// (covering `Tmdb`/`Tvdb`/`Imdb` AND standalone `TmdbSeries` on Season/Episode).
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
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(scope)
            .execute(&mut **tx)
            .await?;
    }
    Ok(())
}

/// Live locked snapshot of a `media_versions` row and its canonical `media_entities` row
/// acquired under Tier 2a (`media_versions FOR SHARE`) -> Tier 2c (`media_entities FOR SHARE`).
#[derive(Debug, Clone)]
struct LockedVersionEntity {
    user_data_key: String,
    media_type: String,
    provider_ids: serde_json::Value,
}

async fn resolve_locked_version_entities(
    tx: &mut Transaction<'_, Postgres>,
    version_ids: &[i64],
) -> AppResult<HashMap<i64, LockedVersionEntity>> {
    if version_ids.is_empty() {
        return Ok(HashMap::new());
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

    if version_entities.is_empty() {
        return Ok(HashMap::new());
    }

    let mut entity_ids: Vec<i64> = version_entities.iter().map(|(_, e)| *e).collect();
    entity_ids.sort_unstable();
    entity_ids.dedup();

    // Tier 2c: lock live entities in ascending ID order.
    let entity_rows: HashMap<i64, LockedVersionEntity> =
        sqlx::query_as::<_, (i64, String, String, serde_json::Value)>(
            r#"SELECT id, user_data_key, type, provider_ids
                 FROM media_entities
                WHERE id = ANY($1)
                ORDER BY id
                  FOR SHARE"#,
        )
        .bind(&entity_ids)
        .fetch_all(&mut **tx)
        .await?
        .into_iter()
        .map(|(id, user_data_key, media_type, provider_ids)| {
            (
                id,
                LockedVersionEntity {
                    user_data_key,
                    media_type,
                    provider_ids,
                },
            )
        })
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
    let locked = resolve_locked_version_entities(tx, version_ids).await?;
    Ok(locked
        .into_iter()
        .map(|(version_id, info)| (version_id, info.user_data_key))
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
/// external providers (`Tmdb`, `Tvdb`, `Imdb`) from a `provider_ids` JSON object.
pub fn trusted_provider_pairs_from_json(value: &serde_json::Value) -> Vec<(String, String)> {
    let Some(obj) = value.as_object() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for canonical in ["tmdb", "tvdb", "imdb"] {
        if let Some(raw) = obj.iter().find_map(|(k, v)| {
            k.eq_ignore_ascii_case(canonical)
                .then(|| v.as_str().map(str::trim).filter(|s| !s.is_empty()))
                .flatten()
        }) {
            out.push((canonical.to_owned(), raw.to_ascii_lowercase()));
        }
    }
    out
}

/// Returns `true` when `expected` trusted provider pairs conflict with any
/// shared trusted provider present on `actual_json`.
pub fn has_trusted_provider_conflict(
    expected: &[(String, String)],
    actual_json: &serde_json::Value,
) -> bool {
    if expected.is_empty() {
        return false;
    }
    let actual = trusted_provider_pairs_from_json(actual_json);
    for (prov, exp_val) in expected {
        if let Some((_, act_val)) = actual.iter().find(|(p, _)| p.eq_ignore_ascii_case(prov))
            && !exp_val.eq_ignore_ascii_case(act_val)
        {
            return true;
        }
    }
    false
}

/// Expected logical media identity verified after Tier 2c `media_entities FOR SHARE`
/// so a concurrent manual re-identify cannot redirect an imported state onto a
/// different work.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpectedMediaIdentity {
    pub media_type: String,
    pub trusted_providers: Vec<(String, String)>,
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
    /// Local `media_versions.id` resolved under `resolve_version_data_keys_locked`,
    /// optionally verifying `media_type` & trusted `provider_ids` under Tier 2c lock.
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
            }),
        }
    }

    /// Stable deterministic grouping key so callers can keep source records
    /// targeting the same logical media in the same write batch.
    pub fn batch_group_key(&self) -> String {
        match self {
            Self::LocalVersion { version_id, .. } => format!("v:{version_id}"),
            Self::DeferredProviderKey { canonical_key, .. } => format!("d:{canonical_key}"),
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
    match distinct_udks.len() {
        0 => CandidateSelection::Empty,
        1 => CandidateSelection::Unique(preferred_ver.or(first_ver).expect("non-empty")),
        _ => CandidateSelection::Ambiguous,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RefSlotState {
    Local(i64),
    DeferredPending,
    DeferredPromoted(i64),
    DeferredAmbiguous,
}

async fn lock_deferred_scopes(
    tx: &mut Transaction<'_, Postgres>,
    refs: &[ResolvedMediaRef],
) -> AppResult<()> {
    let mut scopes = Vec::new();
    for r in refs {
        if let ResolvedMediaRef::DeferredProviderKey {
            canonical_key,
            media_type,
            lookup_providers,
            item_providers,
            ..
        } = r
        {
            if let Some(scope) = cross_library_key_lock_scope(canonical_key) {
                scopes.push(scope);
            }
            let scope_kind = if media_type == "Movie" {
                "movie"
            } else {
                "show"
            };
            let providers = if !lookup_providers.is_empty() {
                lookup_providers
            } else {
                item_providers
            };
            for (provider, external_id) in providers {
                if !provider.is_empty() && !external_id.is_empty() {
                    scopes.push(format!("udk:{scope_kind}:{provider}:{external_id}"));
                }
            }
        }
    }
    if !scopes.is_empty() {
        lock_udk_scopes_advisory(tx, &scopes).await?;
    }
    Ok(())
}

/// Re-checks deferred refs addressable directly in `media_entity_provider_ids`
/// (Movie/Series, plus Season/Episode carrying direct provider IDs without parent Series IDs).
async fn recheck_deferred_direct_providers(
    tx: &mut Transaction<'_, Postgres>,
    refs: &[ResolvedMediaRef],
    slot_states: &mut [RefSlotState],
) -> AppResult<()> {
    let mut queries: Vec<(String, String, String)> = Vec::new();
    for (idx, r) in refs.iter().enumerate() {
        if slot_states[idx] != RefSlotState::DeferredPending {
            continue;
        }
        if let ResolvedMediaRef::DeferredProviderKey {
            media_type,
            lookup_providers,
            item_providers,
            ..
        } = r
        {
            let direct_pairs = if matches!(media_type.as_str(), "Movie" | "Series") {
                lookup_providers
            } else if matches!(media_type.as_str(), "Season" | "Episode")
                && lookup_providers.is_empty()
            {
                item_providers
            } else {
                continue;
            };
            for (provider, ext_id) in direct_pairs {
                queries.push((media_type.clone(), provider.clone(), ext_id.clone()));
            }
        }
    }
    if queries.is_empty() {
        return Ok(());
    }
    queries.sort();
    queries.dedup();
    let types: Vec<String> = queries.iter().map(|(t, _, _)| t.clone()).collect();
    let providers: Vec<String> = queries.iter().map(|(_, p, _)| p.clone()).collect();
    let ext_ids: Vec<String> = queries.iter().map(|(_, _, e)| e.clone()).collect();

    let landed: Vec<(String, String, String, i64, String, serde_json::Value)> = sqlx::query_as(
        r#"SELECT p.media_type, LOWER(p.provider), LOWER(p.external_id),
                  e.primary_version_id, e.user_data_key, e.provider_ids
             FROM UNNEST($1::text[], $2::text[], $3::text[]) AS q(media_type, provider, external_id)
             JOIN media_entity_provider_ids p
               ON p.media_type = q.media_type
              AND LOWER(p.provider) = q.provider
              AND LOWER(p.external_id) = q.external_id
             JOIN media_entities e ON e.id = p.entity_id
            WHERE e.primary_version_id IS NOT NULL
            ORDER BY e.date_created ASC, e.id ASC"#,
    )
    .bind(&types)
    .bind(&providers)
    .bind(&ext_ids)
    .fetch_all(&mut **tx)
    .await?;

    type LandedEntity = (i64, String, serde_json::Value);
    let mut by_key: HashMap<(String, String, String), Vec<LandedEntity>> = HashMap::new();
    for (mt, prov, ext, ver_id, udk, pids) in landed {
        by_key
            .entry((mt, prov, ext))
            .or_default()
            .push((ver_id, udk, pids));
    }

    for (idx, r) in refs.iter().enumerate() {
        if slot_states[idx] != RefSlotState::DeferredPending {
            continue;
        }
        if let ResolvedMediaRef::DeferredProviderKey {
            media_type,
            lookup_providers,
            item_providers,
            ..
        } = r
        {
            let direct_pairs = if matches!(media_type.as_str(), "Movie" | "Series") {
                lookup_providers
            } else if matches!(media_type.as_str(), "Season" | "Episode")
                && lookup_providers.is_empty()
            {
                item_providers
            } else {
                continue;
            };
            let mut saw_any = false;
            let mut non_conflicting = Vec::new();
            for (prov, ext) in direct_pairs {
                if let Some(hits) = by_key.get(&(media_type.clone(), prov.clone(), ext.clone())) {
                    for (ver_id, udk, pids) in hits {
                        saw_any = true;
                        if !has_trusted_provider_conflict(item_providers, pids) {
                            non_conflicting.push((*ver_id, None, udk.as_str()));
                        }
                    }
                }
            }
            if saw_any {
                slot_states[idx] = match select_unambiguous_candidate(non_conflicting, None) {
                    CandidateSelection::Unique(ver_id) => RefSlotState::DeferredPromoted(ver_id),
                    CandidateSelection::Empty | CandidateSelection::Ambiguous => {
                        RefSlotState::DeferredAmbiguous
                    }
                };
            }
        }
    }
    Ok(())
}

/// Re-checks deferred Season/Episode refs addressable via parent Series providers
/// and `(type, parent_index_number, index_number)` coordinates.
async fn recheck_deferred_tv_children(
    tx: &mut Transaction<'_, Postgres>,
    refs: &[ResolvedMediaRef],
    slot_states: &mut [RefSlotState],
) -> AppResult<()> {
    type TvChildLookup = (String, String, String, Option<i32>, Option<i32>);
    let mut queries: Vec<TvChildLookup> = Vec::new();
    for (idx, r) in refs.iter().enumerate() {
        if slot_states[idx] != RefSlotState::DeferredPending {
            continue;
        }
        if let ResolvedMediaRef::DeferredProviderKey {
            media_type,
            lookup_providers,
            parent_index_number,
            index_number,
            ..
        } = r
            && matches!(media_type.as_str(), "Season" | "Episode")
            && !lookup_providers.is_empty()
        {
            let p_idx = if media_type == "Season" {
                None
            } else {
                *parent_index_number
            };
            for (provider, ext_id) in lookup_providers {
                queries.push((
                    provider.clone(),
                    ext_id.clone(),
                    media_type.clone(),
                    p_idx,
                    *index_number,
                ));
            }
        }
    }
    if queries.is_empty() {
        return Ok(());
    }
    queries.sort();
    queries.dedup();
    let providers: Vec<String> = queries.iter().map(|(p, _, _, _, _)| p.clone()).collect();
    let ext_ids: Vec<String> = queries.iter().map(|(_, e, _, _, _)| e.clone()).collect();
    let media_types: Vec<String> = queries.iter().map(|(_, _, t, _, _)| t.clone()).collect();
    let parent_indices: Vec<Option<i32>> = queries.iter().map(|(_, _, _, p, _)| *p).collect();
    let child_indices: Vec<Option<i32>> = queries.iter().map(|(_, _, _, _, i)| *i).collect();

    type LandedChildRow = (
        String,
        String,
        String,
        Option<i32>,
        Option<i32>,
        i64,
        String,
        serde_json::Value,
        serde_json::Value,
    );
    let landed_children: Vec<LandedChildRow> = sqlx::query_as(
        r#"SELECT LOWER(sp.provider), LOWER(sp.external_id),
                  child.type, child.parent_index_number, child.index_number,
                  child.primary_version_id, child.user_data_key,
                  se.provider_ids, child.provider_ids
             FROM UNNEST($1::text[], $2::text[], $3::text[], $4::integer[], $5::integer[])
                  AS q(provider, external_id, media_type, parent_index_number, index_number)
             JOIN media_entity_provider_ids sp
               ON sp.media_type = 'Series'
              AND LOWER(sp.provider) = q.provider
              AND LOWER(sp.external_id) = q.external_id
             JOIN media_entities se ON se.id = sp.entity_id
             JOIN media_versions sv ON sv.entity_id = se.id
             JOIN media_entities child
               ON child.series_id = sv.id
              AND child.type = q.media_type
              AND child.index_number IS NOT DISTINCT FROM q.index_number
              AND (
                  q.media_type = 'Season'
                  OR child.parent_index_number IS NOT DISTINCT FROM q.parent_index_number
              )
            WHERE child.primary_version_id IS NOT NULL
            ORDER BY child.date_created ASC, child.id ASC"#,
    )
    .bind(&providers)
    .bind(&ext_ids)
    .bind(&media_types)
    .bind(&parent_indices)
    .bind(&child_indices)
    .fetch_all(&mut **tx)
    .await?;

    type LandedChild = (i64, String, serde_json::Value, serde_json::Value);
    let mut by_child: HashMap<TvChildLookup, Vec<LandedChild>> = HashMap::new();
    for (prov, ext, ctype, p_idx, idx_num, ver_id, udk, series_pids, child_pids) in landed_children
    {
        let key = if ctype == "Season" {
            (prov, ext, ctype, None, idx_num)
        } else {
            (prov, ext, ctype, p_idx, idx_num)
        };
        by_child
            .entry(key)
            .or_default()
            .push((ver_id, udk, series_pids, child_pids));
    }

    for (idx, r) in refs.iter().enumerate() {
        if slot_states[idx] != RefSlotState::DeferredPending {
            continue;
        }
        if let ResolvedMediaRef::DeferredProviderKey {
            media_type,
            lookup_providers,
            item_providers,
            parent_index_number,
            index_number,
            ..
        } = r
            && matches!(media_type.as_str(), "Season" | "Episode")
            && !lookup_providers.is_empty()
        {
            let p_idx = if media_type == "Season" {
                None
            } else {
                *parent_index_number
            };
            let mut saw_any = false;
            let mut non_conflicting = Vec::new();
            for (prov, ext) in lookup_providers {
                let key = (
                    prov.clone(),
                    ext.clone(),
                    media_type.clone(),
                    p_idx,
                    *index_number,
                );
                if let Some(hits) = by_child.get(&key) {
                    for (ver_id, udk, series_pids, child_pids) in hits {
                        saw_any = true;
                        if !has_trusted_provider_conflict(lookup_providers, series_pids)
                            && !has_trusted_provider_conflict(item_providers, child_pids)
                        {
                            non_conflicting.push((*ver_id, None, udk.as_str()));
                        }
                    }
                }
            }
            if saw_any {
                slot_states[idx] = match select_unambiguous_candidate(non_conflicting, None) {
                    CandidateSelection::Unique(ver_id) => RefSlotState::DeferredPromoted(ver_id),
                    CandidateSelection::Empty | CandidateSelection::Ambiguous => {
                        RefSlotState::DeferredAmbiguous
                    }
                };
            }
        }
    }
    Ok(())
}

/// Resolves a slice of [`ResolvedMediaRef`] into live [`ResolvedLockedKey`]s
/// inside an active transaction, preserving input order and strictly enforcing
/// Tier 1d -> Tier 2a -> Tier 2c lock ordering.
pub async fn resolve_media_refs_locked(
    tx: &mut Transaction<'_, Postgres>,
    refs: &[ResolvedMediaRef],
) -> AppResult<Vec<Option<ResolvedLockedKey>>> {
    if refs.is_empty() {
        return Ok(Vec::new());
    }

    // Tier 1d: cross-library advisory locks for deferred external keys.
    lock_deferred_scopes(tx, refs).await?;

    let mut slot_states: Vec<RefSlotState> = refs
        .iter()
        .map(|r| match r {
            ResolvedMediaRef::LocalVersion { version_id, .. } => RefSlotState::Local(*version_id),
            ResolvedMediaRef::DeferredProviderKey { .. } => RefSlotState::DeferredPending,
        })
        .collect();

    // Re-check deferred external refs under Tier 1d lock before touching Tier 2.
    recheck_deferred_direct_providers(tx, refs, &mut slot_states).await?;
    recheck_deferred_tv_children(tx, refs, &mut slot_states).await?;

    // Tier 2a -> Tier 2c: lock all local and promoted versions under `FOR SHARE`.
    let version_ids: Vec<i64> = slot_states
        .iter()
        .filter_map(|s| match s {
            RefSlotState::Local(id) | RefSlotState::DeferredPromoted(id) => Some(*id),
            RefSlotState::DeferredPending | RefSlotState::DeferredAmbiguous => None,
        })
        .collect();
    let locked_entities = resolve_locked_version_entities(tx, &version_ids).await?;

    let mut out = Vec::with_capacity(refs.len());
    for (idx, r) in refs.iter().enumerate() {
        match slot_states[idx] {
            RefSlotState::Local(ver_id) | RefSlotState::DeferredPromoted(ver_id) => {
                let Some(live) = locked_entities.get(&ver_id) else {
                    out.push(None);
                    continue;
                };
                let identity_ok = match r {
                    ResolvedMediaRef::LocalVersion {
                        expected: Some(exp),
                        ..
                    } => {
                        live.media_type.eq_ignore_ascii_case(&exp.media_type)
                            && !has_trusted_provider_conflict(
                                &exp.trusted_providers,
                                &live.provider_ids,
                            )
                    }
                    ResolvedMediaRef::DeferredProviderKey {
                        media_type,
                        item_providers,
                        ..
                    } => {
                        live.media_type.eq_ignore_ascii_case(media_type)
                            && !has_trusted_provider_conflict(item_providers, &live.provider_ids)
                    }
                    ResolvedMediaRef::LocalVersion { expected: None, .. } => true,
                };
                out.push(identity_ok.then(|| ResolvedLockedKey {
                    data_key: live.user_data_key.clone(),
                    is_deferred: false,
                }));
            }
            RefSlotState::DeferredAmbiguous => out.push(None),
            RefSlotState::DeferredPending => {
                if let ResolvedMediaRef::DeferredProviderKey { canonical_key, .. } = r
                    && !canonical_key.is_empty()
                    && !is_entity_fallback_key(canonical_key)
                {
                    out.push(Some(ResolvedLockedKey {
                        data_key: canonical_key.clone(),
                        is_deferred: true,
                    }));
                } else {
                    out.push(None);
                }
            }
        }
    }
    Ok(out)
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
                         data_key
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
}
