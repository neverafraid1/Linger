//! Media entity/version insertion, metadata & media-info updates, and deletion.

mod insertion;
pub use insertion::*;
mod migration;
pub use migration::*;
mod metadata;
pub use metadata::*;
mod streams;
pub use streams::*;
mod chapters;
pub use chapters::*;
mod paths;
pub use paths::*;
mod hierarchy;
pub use hierarchy::*;
mod deletion;
pub use deletion::*;

use std::collections::{HashMap, HashSet};
use std::path::Path;

use emby_core::error::{AppError, AppResult};
use serde_json::Value as JsonValue;
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

use super::versions::{
    CanonicalResolution, CanonicalResolveOptions, CanonicalVersion, LockedReset, LockedVersion,
    begin_version_change, canonical_entity_for_version_with_options,
    clear_entity_provider_identity_tx, create_provisional_entity, lock_entities_ordered,
    lock_presentations_ordered, lock_provider_identities, lock_reset_source, lock_source_group,
    lock_version_families, lock_version_scope_advisory, lock_versions_ordered_mixed,
    migrate_version_references, move_presentation_to_entity, required_entity_id_for_version_tx,
    split_version_into_singleton_presentation, version_membership_locked,
};
use crate::repo::user_data_key::{
    self, EntityUserDataKeys, KeySyncExtra, KeySyncMode, merge_content_keys_in_tx,
    sync_locked_entities_user_data_keys,
};

pub(super) fn normalized_community_rating(value: Option<f32>) -> Option<f32> {
    value.filter(|value| value.is_finite() && (0.0..=10.0).contains(value))
}

const STRIPPED_ENTITY_EXTRA_KEYS: [&str; 17] = [
    "LockData",
    "TmdbCollectionId",
    "TmdbCollectionName",
    "StrmTarget",
    "IntroStartTicks",
    "IntroEndTicks",
    "CreditsStartTicks",
    "SeriesPrimaryImageItemId",
    "SeriesPrimaryImageTag",
    "ParentPrimaryImageItemId",
    "ParentPrimaryImageTag",
    "ParentThumbItemId",
    "ParentThumbImageTag",
    "ParentLogoItemId",
    "ParentLogoImageTag",
    "ParentBackdropItemId",
    "ParentBackdropImageTags",
];

struct ExtractedInsertFields {
    entity_extra_data: JsonValue,
    version_extra_data: JsonValue,
    is_locked: bool,
    tmdb_collection_id: Option<String>,
    tmdb_collection_name: Option<String>,
    strm_target: Option<String>,
    intro_start_ticks: Option<i64>,
    intro_end_ticks: Option<i64>,
    credits_start_ticks: Option<i64>,
}

fn non_empty_trimmed(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn extract_insert_fields(row: &MediaItemInsert) -> ExtractedInsertFields {
    let mut entity_extra_data = if row.extra_data.is_object() {
        row.extra_data.clone()
    } else {
        serde_json::json!({})
    };
    let mut is_locked = row.is_locked;
    let mut tmdb_collection_id = non_empty_trimmed(row.tmdb_collection_id.as_deref());
    let mut tmdb_collection_name = non_empty_trimmed(row.tmdb_collection_name.as_deref());
    let mut strm_target = non_empty_trimmed(row.strm_target.as_deref());

    if let Some(obj) = entity_extra_data.as_object_mut() {
        if let Some(v) = obj.remove("LockData").and_then(|v| v.as_bool()) {
            is_locked = is_locked || v;
        }
        if let Some(v) = obj
            .remove("TmdbCollectionId")
            .and_then(|v| v.as_str().map(str::to_string))
            && tmdb_collection_id.is_none()
        {
            tmdb_collection_id = non_empty_trimmed(Some(&v));
        }
        if let Some(v) = obj
            .remove("TmdbCollectionName")
            .and_then(|v| v.as_str().map(str::to_string))
            && tmdb_collection_name.is_none()
        {
            tmdb_collection_name = non_empty_trimmed(Some(&v));
        }
        if let Some(v) = obj
            .remove("StrmTarget")
            .and_then(|v| v.as_str().map(str::to_string))
            && strm_target.is_none()
        {
            strm_target = non_empty_trimmed(Some(&v));
        }
        for key in STRIPPED_ENTITY_EXTRA_KEYS {
            obj.remove(key);
        }
    }

    let (intro_start_ticks, intro_end_ticks, credits_start_ticks) =
        extract_skip_marker_ticks(&row.chapters);

    ExtractedInsertFields {
        entity_extra_data,
        version_extra_data: serde_json::json!({}),
        is_locked,
        tmdb_collection_id,
        tmdb_collection_name,
        strm_target,
        intro_start_ticks,
        intro_end_ticks,
        credits_start_ticks,
    }
}

async fn sync_canonical_keys_in_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    canonical: &CanonicalVersion,
    replace_provider_ids: bool,
) -> AppResult<()> {
    let mut entities_to_sync = vec![canonical.entity_id];
    entities_to_sync.extend(canonical.locked_descendant_entity_ids.iter().copied());
    entities_to_sync.sort_unstable();
    entities_to_sync.dedup();
    // Separate surviving-target key upgrades from source re-identification:
    // - When redirecting onto an existing target B, `key_sync_extra` isolates any
    //   re-identified/conflicted source keys & children while target B's own
    //   enrichment (e.g. IMDb -> TMDB) uses `Enrich`.
    // - When staying on the source entity itself, manual re-identification or a
    //   conflicting NFO identity uses `Reidentify` so old work history never leaks.
    let sync_mode = if canonical.redirected_to_existing_entity {
        KeySyncMode::Enrich
    } else if replace_provider_ids || canonical.source_conflicted {
        KeySyncMode::Reidentify
    } else {
        KeySyncMode::Enrich
    };
    sync_locked_entities_user_data_keys(
        transaction,
        &entities_to_sync,
        &canonical.key_sync_extra,
        sync_mode,
    )
    .await
}

impl super::lookup::MigrationSeasonTarget {
    /// A later episode may be the first source of a number. Upgrade the
    /// season and its still-unnumbered children together, including children
    /// imported on previous pages, and migrate their fallback keys once.
    pub async fn supply_number(
        self,
        pool: &PgPool,
        series_id: i64,
        number: i32,
    ) -> AppResult<Self> {
        let mut tx = pool.begin().await?;
        let rows: Vec<(i64, String)> = sqlx::query_as(
            r#"SELECT v.id, e.user_data_key
               FROM media_versions v JOIN media_entities e ON e.id = v.entity_id
               WHERE v.id IN ($1, $2)
               UNION ALL
               SELECT v.id, e.user_data_key
               FROM media_entities e JOIN media_versions v ON v.entity_id = e.id
               WHERE e.type = 'Episode' AND e.season_id = $1 AND e.series_id = $2
                 AND e.parent_index_number IS NULL AND NOT e.is_locked"#,
        )
        .bind(self.id)
        .bind(series_id)
        .fetch_all(&mut *tx)
        .await?;
        let scopes: Vec<_> = rows
            .iter()
            .filter_map(|(_, key)| user_data_key::cross_library_key_lock_scope(key))
            .collect();
        user_data_key::lock_udk_scopes_advisory(&mut tx, &scopes).await?;
        let ids: Vec<_> = rows.into_iter().map(|(id, _)| id).collect();
        let versions = lock_version_families(&mut tx, &ids, &[]).await?;
        let entities: Vec<_> = versions.iter().map(|v| v.entity_id).collect();
        let locked: Vec<_> = versions.iter().map(|v| v.id).collect();
        lock_entities_ordered(&mut tx, &entities).await?;
        if !version_membership_locked(&mut tx, &entities, &locked).await? {
            return Err(AppError::Conflict(
                "Season membership changed during number reconciliation".into(),
            ));
        }

        let season = sqlx::query_scalar::<_, i64>(
            r#"UPDATE media_entities e SET index_number = $3
               FROM media_versions v
               WHERE v.id = $1 AND v.is_synthetic AND e.id = v.entity_id
                 AND e.type = 'Season' AND e.series_id = $2
                 AND e.index_number IS NULL AND NOT e.is_locked
               RETURNING e.id"#,
        )
        .bind(self.id)
        .bind(series_id)
        .bind(number)
        .fetch_optional(&mut *tx)
        .await?;
        let effective_number = if let Some(season) = season {
            let mut changed: Vec<i64> = sqlx::query_scalar(
                r#"UPDATE media_entities SET parent_index_number = $3
                   WHERE id = ANY($4) AND type = 'Episode' AND season_id = $1 AND series_id = $2
                     AND parent_index_number IS NULL AND NOT is_locked
                   RETURNING id"#,
            )
            .bind(self.id)
            .bind(series_id)
            .bind(number)
            .bind(&entities)
            .fetch_all(&mut *tx)
            .await?;
            changed.push(season);
            sync_locked_entities_user_data_keys(
                &mut tx,
                &changed,
                &KeySyncExtra::default(),
                KeySyncMode::Enrich,
            )
            .await?;
            number
        } else {
            // A locked parent retains its catalog. A concurrently assigned
            // number wins over the incoming hint.
            sqlx::query_scalar::<_, i32>(
                r#"SELECT COALESCE(e.index_number, $3)
                   FROM media_versions v JOIN media_entities e ON e.id = v.entity_id
                   WHERE v.id = $1 AND v.is_synthetic AND e.type = 'Season' AND e.series_id = $2"#,
            )
            .bind(self.id)
            .bind(series_id)
            .bind(number)
            .fetch_one(&mut *tx)
            .await?
        };
        tx.commit().await?;
        Ok(Self {
            id: self.id,
            index_number: Some(effective_number),
        })
    }
}

fn merge_entity_extra_data(
    existing: &JsonValue,
    patch: Option<&JsonValue>,
    strip_keys: &[&str],
) -> JsonValue {
    let mut obj = existing.as_object().cloned().unwrap_or_default();
    for key in strip_keys {
        obj.remove(*key);
    }
    if let Some(patch_obj) = patch.and_then(JsonValue::as_object) {
        for (key, value) in patch_obj {
            obj.insert(key.clone(), value.clone());
        }
    }
    JsonValue::Object(obj)
}

/// Update the scanner-derived display name without touching scraped metadata.
///
/// This is used when a pre-existing `.strm` filename was URL-escaped before
/// Linlang learned to decode it during library discovery.
pub async fn update_scanned_display_name(pool: &PgPool, id: i64, name: &str) -> AppResult<()> {
    let mut tx = pool.begin().await?;
    let current: Option<(i64, Option<String>, JsonValue)> = sqlx::query_as(
        r#"SELECT entity.id, entity.original_title, entity.extra_data
           FROM media_versions version
           JOIN media_entities entity ON entity.id = version.entity_id
           WHERE version.id = $1
           FOR NO KEY UPDATE OF entity"#,
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some((entity_id, original_title, extra_data)) = current {
        let sort_name = name.to_lowercase();
        let (search_text, pinyin_sort_name) =
            crate::repo::search_index::entity_search_and_sort_keys(
                name,
                original_title.as_deref(),
                Some(&sort_name),
                &extra_data,
            );
        sqlx::query(
            r#"UPDATE media_entities SET
                   name = $2,
                   sort_name = $3,
                   search_text = $4,
                   pinyin_sort_name = $5,
                   date_modified = NOW()
               WHERE id = $1"#,
        )
        .bind(entity_id)
        .bind(name)
        .bind(&sort_name)
        .bind(&search_text)
        .bind(&pinyin_sort_name)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Trim the current JSON in one statement so a concurrent probe or subtitle
/// edit cannot be undone by a stale copy of the primary media source.
pub async fn remove_alternate_media_sources(pool: &PgPool, id: i64) -> AppResult<bool> {
    let result = sqlx::query(
        r#"UPDATE media_versions
           SET media_sources = jsonb_build_array(media_sources->0), date_modified = NOW()
           WHERE id = $1 AND jsonb_typeof(media_sources) = 'array'
             AND media_sources->1 IS NOT NULL"#,
    )
    .bind(id)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// Reset scraped metadata columns across all entities referenced by `item_ids`,
/// clearing `media_entity_provider_ids` in the same transaction so reset items
/// do not retain phantom provider identities or block future scrapes.
pub async fn reset_metadata_fields_for_versions(pool: &PgPool, item_ids: &[i64]) -> AppResult<()> {
    if item_ids.is_empty() {
        return Ok(());
    }
    let mut tx = pool.begin().await?;
    let targets: Vec<(i64, i64, i64)> = sqlx::query_as(
        r#"SELECT id, presentation_id, entity_id
           FROM media_versions
           WHERE id = ANY($1)
           ORDER BY id
           FOR UPDATE"#,
    )
    .bind(item_ids)
    .fetch_all(&mut *tx)
    .await?;
    if targets.is_empty() {
        tx.commit().await?;
        return Ok(());
    }
    let presentation_ids: Vec<i64> = targets.iter().map(|(_, p, _)| *p).collect();
    lock_presentations_ordered(&mut tx, &presentation_ids).await?;
    let version_ids: Vec<i64> = targets.iter().map(|(v, _, _)| *v).collect();
    let mut entity_ids: Vec<i64> = targets.iter().map(|(_, _, e)| *e).collect();
    entity_ids.sort_unstable();
    entity_ids.dedup();
    let descendant_ids: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM media_entities WHERE series_id = ANY($1) AND type IN ('Season', 'Episode')",
    )
    .bind(&version_ids)
    .fetch_all(&mut *tx)
    .await?;
    let mut all_locked_entities = entity_ids.clone();
    all_locked_entities.extend(descendant_ids);
    all_locked_entities.sort_unstable();
    all_locked_entities.dedup();
    lock_entities_ordered(&mut tx, &all_locked_entities).await?;

    sqlx::query("DELETE FROM media_entity_provider_ids WHERE entity_id = ANY($1)")
        .bind(&entity_ids)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        r#"UPDATE media_entities SET
               overview = NULL,
               tagline = NULL,
               community_rating = NULL,
               official_rating = NULL,
               provider_ids = '{}'::jsonb,
               tmdb_collection_id = NULL,
               tmdb_collection_name = NULL,
               people = '[]'::jsonb,
               genres = '[]'::jsonb,
               studios = '[]'::jsonb,
               tags = '[]'::jsonb,
               external_urls = '[]'::jsonb,
               remote_trailers = '[]'::jsonb,
               locked_fields = '[]'::jsonb,
               is_locked = FALSE,
               date_modified = NOW()
           WHERE id = ANY($1)"#,
    )
    .bind(&entity_ids)
    .execute(&mut *tx)
    .await?;
    sync_locked_entities_user_data_keys(
        &mut tx,
        &all_locked_entities,
        &KeySyncExtra::default(),
        KeySyncMode::Reidentify,
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

pub async fn set_item_public(pool: &PgPool, version_id: i64, is_public: bool) -> AppResult<()> {
    sqlx::query(
        r#"UPDATE media_entities entity
           SET extra_data = jsonb_set(
                   CASE
                       WHEN jsonb_typeof(COALESCE(extra_data, '{}'::jsonb)) = 'object'
                       THEN COALESCE(extra_data, '{}'::jsonb)
                       ELSE '{}'::jsonb
                   END,
                   '{IsPublic}',
                   to_jsonb($2::boolean),
                   true
               ),
               date_modified = NOW()
           WHERE entity.id = (SELECT entity_id FROM media_versions WHERE id = $1)"#,
    )
    .bind(version_id)
    .bind(is_public)
    .execute(pool)
    .await?;
    Ok(())
}

/// Run the edit against the current version row, under the same lock as probes.
pub async fn edit_media_streams<T>(
    pool: &PgPool,
    version_id: i64,
    edit: impl FnOnce(&mut Vec<JsonValue>) -> AppResult<T>,
) -> AppResult<T> {
    let mut tx = pool.begin().await?;
    let (mut sources, streams): (JsonValue, JsonValue) = sqlx::query_as(
        "SELECT media_sources, media_streams FROM media_versions WHERE id = $1 FOR UPDATE",
    )
    .bind(version_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| AppError::NotFound(format!("Item {version_id} not found")))?;
    let mut streams = match streams {
        JsonValue::Array(streams) => streams,
        _ => Vec::new(),
    };
    let result = edit(&mut streams)?;
    let streams = JsonValue::Array(streams);
    sync_source_streams(&mut sources, &streams);
    sqlx::query(
        "UPDATE media_versions SET media_sources = $2, media_streams = $3, date_modified = NOW() WHERE id = $1",
    )
    .bind(version_id)
    .bind(&sources)
    .bind(&streams)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(result)
}

pub async fn add_entity_tags_for_version(
    pool: &PgPool,
    version_id: i64,
    new_tags: &[String],
) -> AppResult<()> {
    let trimmed: Vec<String> = new_tags
        .iter()
        .map(|tag| tag.trim().to_string())
        .filter(|tag| !tag.is_empty())
        .collect();
    if trimmed.is_empty() {
        return Ok(());
    }
    sqlx::query(
        r#"UPDATE media_entities entity SET
               tags = (
                   SELECT COALESCE(
                       jsonb_agg(deduped.display_tag ORDER BY deduped.source_priority, deduped.ord),
                       '[]'::jsonb
                   )
                   FROM (
                       SELECT DISTINCT ON (LOWER(BTRIM(raw.t)))
                              BTRIM(raw.t) AS display_tag,
                              raw.source_priority,
                              raw.ord
                         FROM (
                             SELECT existing.t, 0 AS source_priority, existing.ord
                               FROM jsonb_array_elements_text(
                                   CASE WHEN jsonb_typeof(entity.tags) = 'array' THEN entity.tags ELSE '[]'::jsonb END
                               ) WITH ORDINALITY AS existing(t, ord)
                             UNION ALL
                             SELECT incoming.t, 1 AS source_priority, incoming.ord
                               FROM UNNEST($2::text[]) WITH ORDINALITY AS incoming(t, ord)
                         ) raw
                        WHERE BTRIM(raw.t) <> ''
                        ORDER BY LOWER(BTRIM(raw.t)), raw.source_priority ASC, raw.ord ASC
                   ) deduped
               ),
               date_modified = NOW()
           WHERE entity.id = (SELECT entity_id FROM media_versions WHERE id = $1)"#,
    )
    .bind(version_id)
    .bind(&trimmed)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn remove_entity_tags_for_version(
    pool: &PgPool,
    version_id: i64,
    del_tags: &[String],
) -> AppResult<()> {
    let normalized: Vec<String> = del_tags
        .iter()
        .map(|tag| tag.trim().to_lowercase())
        .filter(|tag| !tag.is_empty())
        .collect();
    if normalized.is_empty() {
        return Ok(());
    }
    sqlx::query(
        r#"UPDATE media_entities entity SET
               tags = (
                   SELECT COALESCE(jsonb_agg(existing.t ORDER BY existing.ord), '[]'::jsonb)
                   FROM jsonb_array_elements_text(
                       CASE WHEN jsonb_typeof(entity.tags) = 'array' THEN entity.tags ELSE '[]'::jsonb END
                   ) WITH ORDINALITY AS existing(t, ord)
                   WHERE BTRIM(existing.t) <> ''
                     AND NOT (LOWER(BTRIM(existing.t)) = ANY($2::text[]))
               ),
               date_modified = NOW()
           WHERE entity.id = (SELECT entity_id FROM media_versions WHERE id = $1)"#,
    )
    .bind(version_id)
    .bind(&normalized)
    .execute(pool)
    .await?;
    Ok(())
}

// Parameter structs
// ============================================================

#[derive(Debug, Default)]
pub struct MediaItemInsert {
    pub name: String,
    pub original_title: Option<String>,
    pub sort_name: Option<String>,
    pub item_type: String,
    pub parent_id: Option<i64>,
    pub series_id: Option<i64>,
    pub season_id: Option<i64>,
    pub index_number: Option<i32>,
    pub parent_index_number: Option<i32>,
    pub production_year: Option<i32>,
    pub community_rating: Option<f32>,
    pub official_rating: Option<String>,
    pub date_created: chrono::DateTime<chrono::Utc>,
    pub date_modified: Option<chrono::DateTime<chrono::Utc>>,
    pub premiere_date: Option<chrono::DateTime<chrono::Utc>>,
    pub end_date: Option<chrono::DateTime<chrono::Utc>>,
    pub run_time_ticks: Option<i64>,
    pub is_folder: bool,
    /// Non-playable Series/Season container that still has an Emby item ID.
    pub is_synthetic: bool,
    pub path: Option<String>,
    /// Scanner-only package key for local movie folders. This is kept on the
    /// physical version and is never treated as a metadata-provider identity.
    pub source_group: Option<String>,
    pub library_id: i64,
    pub overview: Option<String>,
    pub tagline: Option<String>,
    pub video_codec: Option<String>,
    pub audio_codec: Option<String>,
    pub width: Option<i32>,
    pub height: Option<i32>,
    pub average_frame_rate: Option<f32>,
    pub container: Option<String>,
    pub size: Option<i64>,
    pub media_sources: JsonValue,
    pub media_streams: JsonValue,
    pub provider_ids: JsonValue,
    pub image_tags: JsonValue,
    pub backdrop_image_tags: JsonValue,
    pub people: JsonValue,
    pub genres: JsonValue,
    pub studios: JsonValue,
    pub tags: JsonValue,
    pub chapters: JsonValue,
    pub external_urls: JsonValue,
    pub remote_trailers: JsonValue,
    pub locked_fields: JsonValue,
    pub extra_data: JsonValue,
    pub is_locked: bool,
    pub tmdb_collection_id: Option<String>,
    pub tmdb_collection_name: Option<String>,
    pub strm_target: Option<String>,
}

impl MediaItemInsert {
    /// Initialize all JSON lists (including media sources and streams) as empty
    /// arrays and the provider and image maps as empty objects. Other fields
    /// retain their defaults, including JSON null for `extra_data`.
    pub fn empty_json_defaults() -> Self {
        Self {
            media_sources: serde_json::json!([]),
            media_streams: serde_json::json!([]),
            provider_ids: serde_json::json!({}),
            image_tags: serde_json::json!({}),
            backdrop_image_tags: serde_json::json!([]),
            people: serde_json::json!([]),
            genres: serde_json::json!([]),
            studios: serde_json::json!([]),
            tags: serde_json::json!([]),
            chapters: serde_json::json!([]),
            external_urls: serde_json::json!([]),
            remote_trailers: serde_json::json!([]),
            locked_fields: serde_json::json!([]),
            ..Self::default()
        }
    }
}

#[derive(Debug, Default)]
pub struct MediaItemUpdate {
    pub name: Option<String>,
    pub original_title: Option<String>,
    pub sort_name: Option<String>,
    pub overview: Option<String>,
    pub tagline: Option<String>,
    pub production_year: Option<i32>,
    pub clear_production_year: bool,
    pub community_rating: Option<f32>,
    pub clear_community_rating: bool,
    pub official_rating: Option<String>,
    pub premiere_date: Option<chrono::DateTime<chrono::Utc>>,
    pub end_date: Option<chrono::DateTime<chrono::Utc>>,
    pub run_time_ticks: Option<i64>,
    pub index_number: Option<i32>,
    pub parent_index_number: Option<i32>,
    pub provider_ids: Option<JsonValue>,
    /// Manual edits replace the object. Provider refreshes merge by default.
    pub replace_provider_ids: bool,
    pub image_tags: Option<JsonValue>,
    pub backdrop_image_tags: Option<JsonValue>,
    pub people: Option<JsonValue>,
    pub genres: Option<JsonValue>,
    pub studios: Option<JsonValue>,
    pub tags: Option<JsonValue>,
    pub external_urls: Option<JsonValue>,
    pub remote_trailers: Option<JsonValue>,
    pub locked_fields: Option<JsonValue>,
    pub extra_data: Option<JsonValue>,
    pub is_locked: Option<bool>,
    pub tmdb_collection_id: Option<String>,
    pub tmdb_collection_name: Option<String>,
}

#[cfg(test)]
mod rename_and_subtitle_tests {
    use serde_json::json;

    use super::{reconcile_external_subtitle_streams, rewrite_directory_child_path};

    #[test]
    fn rewrite_directory_child_path_respects_directory_boundary() {
        assert_eq!(
            rewrite_directory_child_path(
                "/media/TV/ShowA/Season 01/S01E01.mkv",
                "/media/TV/ShowA",
                "/media/TV/ShowA (2020)"
            ),
            Some("/media/TV/ShowA (2020)/Season 01/S01E01.mkv".into())
        );
        assert_eq!(
            rewrite_directory_child_path("/media/TV/ShowA", "/media/TV/ShowA", "/media/TV/ShowB"),
            Some("/media/TV/ShowB".into())
        );
        assert_eq!(
            rewrite_directory_child_path(
                "/media/TV/ShowA2/S01E01.mkv",
                "/media/TV/ShowA",
                "/media/TV/ShowB"
            ),
            None
        );
    }

    #[test]
    fn scanner_owns_only_explicit_external_siblings_and_reserves_managed_indices() {
        let root = Some(std::path::Path::new("/data/subtitles"));
        let external = |path: &str, index: i64| json!({"Type": "Subtitle", "IsExternal": true, "Path": path, "Index": index});
        let mut tagged = external("/old-data/imported.srt", 4);
        tagged["LinlangManaged"] = json!(true);
        let kept = vec![
            json!({"Type": "Subtitle", "IsExternal": false, "Path": "/m/movie.mkv", "Index": 0}),
            external("/data/subtitles/42/legacy.srt", 1),
            tagged,
        ];
        assert!(reconcile_external_subtitle_streams(&kept, &[], root).is_none());

        let mut existing = kept.clone();
        existing.push(external("/m/movie.fr.srt", 4));
        let unchanged_paths = [external("/m/movie.fr.srt", 0)];
        let repaired =
            reconcile_external_subtitle_streams(&existing, &unchanged_paths, root).unwrap();
        assert!(repaired.starts_with(&kept));
        assert_eq!(repaired[3]["Index"], 5);

        existing.push(external("/data/subtitles-other/stale.srt", 5));
        let desired = vec![
            external("/m/movie.en.srt", 0),
            external("/m/movie.fr.srt", 1),
            external("/m/movie.en.srt", 2),
        ];
        let result = reconcile_external_subtitle_streams(&existing, &desired, root).unwrap();
        assert!(result.starts_with(&kept));
        assert_eq!(result.len(), 5);
        assert_eq!(result[3], external("/m/movie.en.srt", 5));
        assert_eq!(result[4], external("/m/movie.fr.srt", 6));
        assert!(reconcile_external_subtitle_streams(&result, &desired, root).is_none());
    }

    #[test]
    fn reconcile_external_subtitles_keeps_embedded_preserves_indices_and_drops_deleted() {
        let existing = vec![
            json!({"Index": 0, "Type": "Video", "Codec": "hevc"}),
            json!({"Index": 1, "Type": "Audio", "Codec": "aac"}),
            json!({"Index": 2, "Type": "Subtitle", "IsExternal": true, "Path": "/m/a.zh.srt"}),
            json!({"Index": 3, "Type": "Subtitle", "IsExternal": true, "Path": "/m/a.old.srt"}),
        ];

        // Identical external subtitles -> None (no DB write needed)
        let same = vec![
            json!({"Index": 0, "Type": "Subtitle", "IsExternal": true, "Path": "/m/a.zh.srt"}),
            json!({"Index": 1, "Type": "Subtitle", "IsExternal": true, "Path": "/m/a.old.srt"}),
        ];
        assert!(reconcile_external_subtitle_streams(&existing, &same, None).is_none());

        // Drop a.old.srt and add a.en.ass -> keeps embedded 0 & 1, preserves zh at 2, assigns 3 to en
        let next = vec![
            json!({"Index": 0, "Type": "Subtitle", "IsExternal": true, "Path": "/m/a.zh.srt"}),
            json!({"Index": 1, "Type": "Subtitle", "IsExternal": true, "Path": "/m/a.en.ass"}),
        ];
        let reconciled = reconcile_external_subtitle_streams(&existing, &next, None).unwrap();
        assert_eq!(reconciled.len(), 4);
        assert_eq!(reconciled[0]["Type"], "Video");
        assert_eq!(reconciled[1]["Type"], "Audio");
        assert_eq!(reconciled[2]["Path"], "/m/a.zh.srt");
        assert_eq!(reconciled[2]["Index"], 2);
        assert_eq!(reconciled[3]["Path"], "/m/a.en.ass");
        assert_eq!(reconciled[3]["Index"], 3);
    }

    #[test]
    fn merge_entity_extra_data_strips_managed_keys_and_handles_non_objects() {
        use super::merge_entity_extra_data;

        assert_eq!(
            merge_entity_extra_data(
                &json!({"ParsedName": "Show", "SeriesName": "Old", "SeasonName": "S1"}),
                Some(&json!({"SeriesName": "New"})),
                &["SeriesName", "SeasonName"],
            ),
            json!({"ParsedName": "Show", "SeriesName": "New"})
        );
        assert_eq!(
            merge_entity_extra_data(&json!(null), Some(&json!({"IsPublic": true})), &[]),
            json!({"IsPublic": true})
        );
    }

    #[test]
    fn strip_chapter_image_fields_clears_thumbnail_refs_while_preserving_skip_markers() {
        use super::strip_chapter_image_fields;

        let chapters = json!([
            {
                "StartPositionTicks": 0,
                "Name": "Chapter 1",
                "MarkerType": "Chapter",
                "ChapterIndex": 0,
                "ImageTag": "stale-tag-0",
                "ImagePath": "/cache/chapters/42/chapter_0000.jpg"
            },
            {
                "StartPositionTicks": 900_000_000_i64,
                "Name": "IntroStart",
                "MarkerType": "IntroStart",
                "ChapterIndex": 1
            },
            {
                "StartPositionTicks": 1_800_000_000_i64,
                "Name": "IntroEnd",
                "MarkerType": "IntroEnd",
                "ChapterIndex": 2
            },
            {
                "StartPositionTicks": 3_600_000_000_i64,
                "Name": "Chapter 2",
                "ChapterIndex": 3,
                "ImageTag": "stale-tag-1",
                "ImagePath": "/cache/chapters/42/chapter_0001.jpg"
            },
            {
                "StartPositionTicks": 25_000_000_000_i64,
                "Name": "CreditsStart",
                "MarkerType": "CreditsStart",
                "ChapterIndex": 4
            }
        ]);

        let cleaned = strip_chapter_image_fields(chapters);
        let arr = cleaned.as_array().unwrap();
        assert_eq!(arr.len(), 5);
        assert!(arr[0].get("ImageTag").is_none());
        assert!(arr[0].get("ImagePath").is_none());
        assert_eq!(arr[0]["Name"], "Chapter 1");
        assert_eq!(arr[1]["MarkerType"], "IntroStart");
        assert_eq!(arr[1]["StartPositionTicks"], 900_000_000_i64);
        assert_eq!(arr[2]["MarkerType"], "IntroEnd");
        assert!(arr[3].get("ImageTag").is_none());
        assert!(arr[3].get("ImagePath").is_none());
        assert_eq!(arr[3]["Name"], "Chapter 2");
        assert_eq!(arr[4]["MarkerType"], "CreditsStart");
        assert_eq!(arr[4]["StartPositionTicks"], 25_000_000_000_i64);
    }
}
