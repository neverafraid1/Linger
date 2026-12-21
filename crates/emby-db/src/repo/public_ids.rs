//! Resolution of Emby's externally visible numeric media identifiers.

use emby_core::{
    error::AppResult,
    state::{MediaResourceKind, MediaResourceRef},
};
use sqlx::PgPool;
use std::collections::HashMap;
use uuid::Uuid;

fn parse_resource_kind(raw: &str) -> Option<MediaResourceKind> {
    match raw {
        "media_version" => Some(MediaResourceKind::MediaVersion),
        "library" => Some(MediaResourceKind::Library),
        "playlist" => Some(MediaResourceKind::Playlist),
        "collection" => Some(MediaResourceKind::Collection),
        _ => None,
    }
}

/// Looks up a public media identifier across every externally addressable
/// media resource and returns both its internal UUID and owning table kind.
/// `public_media_id_seq` allocates all four tables from one sequence, so at
/// most one row can match.
pub async fn resolve_resource(
    pool: &PgPool,
    public_id: i64,
) -> AppResult<Option<MediaResourceRef>> {
    let row: Option<(Uuid, String)> = sqlx::query_as(
        r#"
        SELECT id, 'media_version' AS kind FROM media_versions WHERE public_id = $1
        UNION ALL
        SELECT id, 'library' AS kind FROM libraries WHERE public_id = $1
        UNION ALL
        SELECT id, 'playlist' AS kind FROM playlists WHERE public_id = $1
        UNION ALL
        SELECT id, 'collection' AS kind FROM collections WHERE public_id = $1
        LIMIT 1
        "#,
    )
    .bind(public_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.and_then(|(id, kind)| {
        parse_resource_kind(&kind).map(|kind| MediaResourceRef { kind, id })
    }))
}

/// Resolves which backing table owns a legacy internal resource UUID.
pub async fn resolve_resource_by_uuid(
    pool: &PgPool,
    id: Uuid,
) -> AppResult<Option<MediaResourceRef>> {
    let kind: Option<String> = sqlx::query_scalar(
        r#"
        SELECT 'media_version' AS kind FROM media_versions WHERE id = $1
        UNION ALL
        SELECT 'library' AS kind FROM libraries WHERE id = $1
        UNION ALL
        SELECT 'playlist' AS kind FROM playlists WHERE id = $1
        UNION ALL
        SELECT 'collection' AS kind FROM collections WHERE id = $1
        LIMIT 1
        "#,
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(kind
        .as_deref()
        .and_then(parse_resource_kind)
        .map(|kind| MediaResourceRef { kind, id }))
}

/// Resolves a request batch of public resource IDs across every externally
/// addressable namespace. Public IDs are allocated from one sequence, so the
/// union cannot yield conflicting mappings.
pub async fn resolve_many_resources(
    pool: &PgPool,
    public_ids: &[i64],
) -> AppResult<HashMap<i64, MediaResourceRef>> {
    if public_ids.is_empty() {
        return Ok(HashMap::new());
    }

    let rows: Vec<(i64, Uuid, String)> = sqlx::query_as(
        r#"
        SELECT public_id, id, 'media_version' AS kind FROM media_versions WHERE public_id = ANY($1)
        UNION ALL
        SELECT public_id, id, 'library' AS kind FROM libraries WHERE public_id = ANY($1)
        UNION ALL
        SELECT public_id, id, 'playlist' AS kind FROM playlists WHERE public_id = ANY($1)
        UNION ALL
        SELECT public_id, id, 'collection' AS kind FROM collections WHERE public_id = ANY($1)
        "#,
    )
    .bind(public_ids)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(|(public_id, id, kind)| {
            parse_resource_kind(&kind).map(|kind| (public_id, MediaResourceRef { kind, id }))
        })
        .collect())
}

/// Resolves a page of media-version public IDs without also probing library,
/// playlist, and collection namespaces.
pub async fn resolve_media_versions(
    pool: &PgPool,
    public_ids: &[i64],
) -> AppResult<HashMap<i64, Uuid>> {
    if public_ids.is_empty() {
        return Ok(HashMap::new());
    }

    let rows: Vec<(i64, Uuid)> =
        sqlx::query_as("SELECT public_id, id FROM media_versions WHERE public_id = ANY($1)")
            .bind(public_ids)
            .fetch_all(pool)
            .await?;
    Ok(rows.into_iter().collect())
}

/// Returns client-visible IDs for media-version UUIDs while preserving the
/// caller's order. Missing or concurrently deleted versions are omitted.
pub async fn media_version_public_ids(pool: &PgPool, ids: &[Uuid]) -> AppResult<Vec<i64>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }

    let rows: Vec<(Uuid, i64)> =
        sqlx::query_as("SELECT id, public_id FROM media_versions WHERE id = ANY($1)")
            .bind(ids)
            .fetch_all(pool)
            .await?;
    let by_id: HashMap<Uuid, i64> = rows.into_iter().collect();
    Ok(ids.iter().filter_map(|id| by_id.get(id).copied()).collect())
}
