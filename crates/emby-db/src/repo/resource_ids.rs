//! Resource kind resolution for Emby's unified numeric resource IDs.

use emby_core::{error::AppResult, state::MediaResourceKind};
use sqlx::PgPool;

fn parse_resource_kind(raw: &str) -> Option<MediaResourceKind> {
    match raw {
        "media_version" => Some(MediaResourceKind::MediaVersion),
        "library" => Some(MediaResourceKind::Library),
        "playlist" => Some(MediaResourceKind::Playlist),
        "collection" => Some(MediaResourceKind::Collection),
        "person" => Some(MediaResourceKind::Person),
        "genre" => Some(MediaResourceKind::Genre),
        _ => None,
    }
}

/// Resolves which backing table owns a numeric resource ID allocated from
/// `emby_public_media_id_seq`. Because all six tables share one monotonic
/// sequence, at most one row can match.
pub async fn resolve_resource_kind(pool: &PgPool, id: i64) -> AppResult<Option<MediaResourceKind>> {
    let kind: Option<String> = sqlx::query_scalar(
        r#"
        SELECT 'media_version' AS kind FROM media_versions WHERE id = $1
        UNION ALL
        SELECT 'library' AS kind FROM libraries WHERE id = $1
        UNION ALL
        SELECT 'playlist' AS kind FROM playlists WHERE id = $1
        UNION ALL
        SELECT 'collection' AS kind FROM collections WHERE id = $1
        UNION ALL
        SELECT 'person' AS kind FROM people WHERE id = $1
        UNION ALL
        SELECT 'genre' AS kind FROM taxonomy_items WHERE id = $1
        LIMIT 1
        "#,
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(kind.as_deref().and_then(parse_resource_kind))
}
