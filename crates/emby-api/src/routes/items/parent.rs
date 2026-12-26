//! Request-scoped parent dispatch and browse scope.

use emby_core::{
    error::{AppError, AppResult},
    state::MediaResourceKind,
    virtual_library::VirtualLibraryConfig,
};
use emby_db::{
    models::{CollectionRow, LibraryRow},
    repo::items::ItemQuery,
};
use tokio::sync::OnceCell;
use uuid::Uuid;

use super::hierarchy::{BoxSetParentScope, RootBrowseMode, apply_library_item_type};
use crate::{
    resource_ids::{
        NONEXISTENT_MEDIA_ID, parse_optional_parent_id, resolve_media_resource_kind_cached,
    },
    routes::access::{emby_guid_format_error, visible_library_ids},
    state::ApiState,
};

/// Keep the resource kind and library lookup (including confirmed misses)
/// stable across cache admission, BoxSets dispatch and the item query.
pub(crate) struct ResolvedParent<'a> {
    raw: Option<&'a str>,
    kind: OnceCell<Option<MediaResourceKind>>,
    library: OnceCell<Option<(LibraryRow, Option<VirtualLibraryConfig>)>>,
}

impl<'a> ResolvedParent<'a> {
    pub(crate) fn new(raw: Option<&'a str>) -> Self {
        Self {
            raw,
            kind: OnceCell::new(),
            library: OnceCell::new(),
        }
    }

    fn cached_kind(&self, state: &ApiState, id: i64) -> Option<MediaResourceKind> {
        self.kind
            .get()
            .copied()
            .unwrap_or_else(|| state.media_resource_kinds.get(&id).map(|kind| *kind))
    }

    async fn kind(&self, state: &ApiState, id: i64) -> AppResult<Option<MediaResourceKind>> {
        let kind = self
            .kind
            .get_or_try_init(|| resolve_media_resource_kind_cached(&state.inner, id))
            .await?;
        Ok(*kind)
    }

    pub(super) async fn library(
        &self,
        state: &ApiState,
    ) -> AppResult<Option<&(LibraryRow, Option<VirtualLibraryConfig>)>> {
        let value = self
            .library
            .get_or_try_init(|| async {
                let Some(id) = parse_optional_parent_id(self.raw)? else {
                    return Ok::<_, AppError>(None);
                };
                if id == NONEXISTENT_MEDIA_ID
                    || self
                        .cached_kind(state, id)
                        .is_some_and(|kind| kind != MediaResourceKind::Library)
                {
                    return Ok(None);
                }
                let Some(lib) = emby_db::repo::libraries::get_by_id(&state.db, id).await? else {
                    return Ok(None);
                };
                state.cache_media_resource_kind(id, MediaResourceKind::Library);
                let config = lib.virtual_library_config();
                Ok(Some((lib, config)))
            })
            .await?;
        Ok(value.as_ref())
    }

    pub(super) async fn collection(&self, state: &ApiState) -> AppResult<Option<CollectionRow>> {
        let Some(id) = parse_optional_parent_id(self.raw)? else {
            return Ok(None);
        };
        if id == NONEXISTENT_MEDIA_ID
            || self.kind(state, id).await? != Some(MediaResourceKind::Collection)
        {
            return Ok(None);
        }
        emby_db::repo::collections::get_by_id(&state.db, id).await
    }
}

pub(crate) async fn apply_parent_or_library_filter_detailed<'a>(
    state: &ApiState,
    query: &mut ItemQuery,
    parent: &'a ResolvedParent<'_>,
    recursive: bool,
) -> AppResult<Option<(&'a LibraryRow, Option<&'a VirtualLibraryConfig>)>> {
    let Some(parsed) = parse_optional_parent_id(parent.raw)? else {
        return Ok(None);
    };
    if let Some((lib, config)) = parent.library(state).await? {
        if config.is_none() {
            query.library_id = Some(parsed);
            apply_library_item_type(query, &lib.r#type, recursive);
        }
        return Ok(Some((lib, config.as_ref())));
    }
    let cached_kind = parent.cached_kind(state, parsed);
    if !matches!(
        cached_kind,
        Some(
            MediaResourceKind::Library
                | MediaResourceKind::Collection
                | MediaResourceKind::Playlist
                | MediaResourceKind::Person
                | MediaResourceKind::Genre
        )
    ) && let Some(parent) = emby_db::repo::items::get_by_id(&state.db, parsed).await?
    {
        state
            .inner
            .cache_media_resource_kind(parsed, MediaResourceKind::MediaVersion);
        if recursive {
            match parent.r#type.as_str() {
                "Series" => {
                    query.series_id = Some(parsed);
                    if query
                        .sort_by
                        .as_deref()
                        .map(str::trim)
                        .unwrap_or_default()
                        .is_empty()
                    {
                        query.sort_by = Some("SeriesPresentation".into());
                    }
                    return Ok(None);
                }
                "Season" => {
                    query.season_id = Some(parsed);
                    return Ok(None);
                }
                _ => {}
            }
        }
        query.parent_id = Some(parsed);
        return Ok(None);
    }

    query.parent_id = Some(parsed);
    Ok(None)
}

pub async fn apply_parent_or_library_filter(
    state: &ApiState,
    query: &mut ItemQuery,
    id: &str,
    recursive: bool,
) -> AppResult<Option<String>> {
    let parent = ResolvedParent::new(Some(id));
    Ok(
        apply_parent_or_library_filter_detailed(state, query, &parent, recursive)
            .await?
            .map(|(lib, _)| lib.r#type.clone()),
    )
}

/// Resolves the root-browse behavior of a non-recursive `ParentId` without
/// confusing Emby's virtual root IDs with a persisted media ID. An unknown
/// numeric or UUID parent is a root browse on Emby; a non-resource token is a
/// GUID parse failure. Existing persisted parents remain normal child scopes.
pub(super) async fn root_browse_mode(
    state: &ApiState,
    parent: &ResolvedParent<'_>,
) -> AppResult<Option<RootBrowseMode>> {
    let Some(raw_parent_id) = parent.raw else {
        return Ok(Some(RootBrowseMode::Default));
    };
    let parent_id = raw_parent_id.trim();
    if parent_id.is_empty() || parent_id == "0" {
        return Ok(Some(RootBrowseMode::Default));
    }
    match parent_id {
        "1" => return Ok(Some(RootBrowseMode::AggregateFolder)),
        "2" => return Ok(Some(RootBrowseMode::UserRootFolder)),
        // Live TV's virtual view is intentionally outside Linlang's video
        // scope. Let its dedicated unsupported path retain normal handling.
        "3" => return Ok(None),
        _ => {}
    }
    let parsed = parent_id
        .parse::<i64>()
        .map_err(|_| emby_guid_format_error())?;
    if parsed <= 0 {
        return Ok(Some(RootBrowseMode::Default));
    }
    let exists = matches!(
        parent.kind(state, parsed).await?,
        Some(
            MediaResourceKind::Library
                | MediaResourceKind::MediaVersion
                | MediaResourceKind::Collection
                | MediaResourceKind::Playlist
        )
    );
    Ok((!exists).then_some(RootBrowseMode::Default))
}

/// Checks whether `raw_parent_id` resolves to a `CollectionType: "boxsets"`
/// library. Returns `Ok(Some(accessible))` when it IS a `boxsets` library, or
/// `Ok(None)` otherwise.
pub(super) async fn resolve_boxsets_library_parent(
    state: &ApiState,
    parent: &ResolvedParent<'_>,
    viewer_user_id: Uuid,
) -> AppResult<Option<bool>> {
    let Some((lib, _)) = parent.library(state).await? else {
        return Ok(None);
    };
    if !emby_db::repo::libraries::is_boxsets_library(lib) {
        return Ok(None);
    }
    let visible = visible_library_ids(state, viewer_user_id).await?;
    Ok(Some(visible.contains(&lib.id)))
}

/// Resolves an optional `ParentId` for `IncludeItemTypes=BoxSet` requests so
/// browsing the Collections tab inside a specific media library returns only
/// collections that contain at least one visible item from that library.
pub(super) async fn resolve_box_set_parent_scope(
    state: &ApiState,
    parent: &ResolvedParent<'_>,
    viewer_user_id: Uuid,
) -> AppResult<BoxSetParentScope> {
    let Some(raw) = parent.raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(BoxSetParentScope::AllVisible);
    };
    if matches!(raw, "0" | "1" | "2") {
        return Ok(BoxSetParentScope::AllVisible);
    }
    if raw == "3" {
        return Ok(BoxSetParentScope::Empty);
    }
    let Some(parent_id) = parse_optional_parent_id(Some(raw))? else {
        return Ok(BoxSetParentScope::AllVisible);
    };
    if parent_id == crate::resource_ids::NONEXISTENT_MEDIA_ID {
        return Ok(BoxSetParentScope::Empty);
    }
    let Some((lib, config)) = parent.library(state).await? else {
        return Ok(BoxSetParentScope::Empty);
    };
    let visible = visible_library_ids(state, viewer_user_id).await?;
    if !visible.contains(&lib.id) {
        return Ok(BoxSetParentScope::Empty);
    }
    if emby_db::repo::libraries::is_boxsets_library(lib) {
        return Ok(BoxSetParentScope::AllVisible);
    }
    if let Some(config) = config {
        let access = crate::routes::access::UserAccessContext::load(state, viewer_user_id).await?;
        let Some(vscope) = crate::routes::virtual_libraries::matched_scope_for_library(
            state,
            lib,
            config,
            &access,
            viewer_user_id,
            None,
        )
        .await?
        else {
            return Ok(BoxSetParentScope::Empty);
        };
        if vscope.effective_library_ids.is_empty() || vscope.matched_entity_ids.is_empty() {
            return Ok(BoxSetParentScope::Empty);
        }
        return Ok(BoxSetParentScope::VirtualLibrary {
            library_ids: vscope.effective_library_ids,
            entity_ids: vscope.matched_entity_ids,
        });
    }
    Ok(BoxSetParentScope::Libraries(vec![lib.id]))
}
