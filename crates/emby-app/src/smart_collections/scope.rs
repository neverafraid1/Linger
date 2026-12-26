use std::collections::HashSet;

use emby_core::error::AppResult;

use crate::access::UserAccessContext;

fn physical_library_matches_collection_type(lib_type: &str, collection_type: &str) -> bool {
    let normalized_lib = lib_type.trim().to_ascii_lowercase();
    if matches!(normalized_lib.as_str(), "music" | "playlists" | "boxsets") {
        return false;
    }
    match collection_type.trim().to_ascii_lowercase().as_str() {
        "movies" => normalized_lib != "tvshows",
        "tvshows" => normalized_lib != "movies",
        _ => true,
    }
}

/// Explicit sources override automatic collection-type selection, but never
/// expose virtual libraries or libraries outside a viewer's grants.
pub(crate) async fn physical_library_ids(
    state: &emby_core::state::AppState,
    source_ids: &[i64],
    access: Option<&UserAccessContext>,
    automatic_type: Option<&str>,
) -> AppResult<Vec<i64>> {
    let visible = access.map(|ctx| {
        ctx.visible_library_ids
            .iter()
            .copied()
            .collect::<HashSet<_>>()
    });
    if visible.as_ref().is_some_and(HashSet::is_empty) {
        return Ok(Vec::new());
    }
    let requested: HashSet<_> = source_ids.iter().copied().collect();
    let mut ids: Vec<_> = emby_db::repo::libraries::get_all(&state.db)
        .await?
        .into_iter()
        .filter(|lib| visible.as_ref().is_none_or(|ids| ids.contains(&lib.id)))
        .filter(|lib| {
            if requested.is_empty() {
                automatic_type
                    .is_none_or(|kind| physical_library_matches_collection_type(&lib.r#type, kind))
            } else {
                requested.contains(&lib.id)
            }
        })
        .filter(|lib| !lib.is_virtual())
        .map(|lib| lib.id)
        .collect();
    ids.sort_unstable();
    Ok(ids)
}

pub async fn visible_physical_library_ids(
    state: &emby_core::state::AppState,
    source_ids: &[i64],
    access: &UserAccessContext,
) -> AppResult<Vec<i64>> {
    physical_library_ids(state, source_ids, Some(access), None).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn physical_library_type_matching_respects_collection_type() {
        assert!(physical_library_matches_collection_type("movies", "movies"));
        assert!(physical_library_matches_collection_type("mixed", "movies"));
        assert!(!physical_library_matches_collection_type(
            "tvshows", "movies"
        ));
        assert!(!physical_library_matches_collection_type("music", "movies"));

        assert!(physical_library_matches_collection_type(
            "tvshows", "tvshows"
        ));
        assert!(physical_library_matches_collection_type("mixed", "tvshows"));
        assert!(!physical_library_matches_collection_type(
            "movies", "tvshows"
        ));

        assert!(physical_library_matches_collection_type("movies", "mixed"));
        assert!(physical_library_matches_collection_type("tvshows", "mixed"));
        assert!(physical_library_matches_collection_type("mixed", "mixed"));
        assert!(!physical_library_matches_collection_type(
            "playlists",
            "mixed"
        ));
    }
}
