use super::*;

pub(in crate::routes::items) fn is_root_items_request(query: &ItemsQuery, recursive: bool) -> bool {
    !recursive
        && query.ids.is_none()
        && query
            .search_term
            .as_deref()
            .is_none_or(|value| value.trim().is_empty())
        && query.person_ids.is_none()
        && query.persons.is_none()
        && query.is_played.is_none()
        && query.is_favorite.is_none()
        && query.is_hd.is_none()
        && query.is_locked.is_none()
        && query.any_provider_id_equals.is_none()
        && query.years.is_none()
        && query.has_tmdb_id.is_none()
        && query.has_tvdb_id.is_none()
        && query.has_imdb_id.is_none()
        && query.has_overview.is_none()
        && query.has_official_rating.is_none()
        && query.has_parental_rating.is_none()
        && query.is_special_season.is_none()
        && query.is_unaired.is_none()
        && query.has_subtitles.is_none()
        && query.min_premiere_date.is_none()
        && query.max_premiere_date.is_none()
        && query.name_less_than.is_none()
        && query.parent_index_number.is_none()
        && query.audio_codecs.is_none()
        && query.subtitle_codecs.is_none()
}

/// A user-scoped non-recursive request is a browse of the user's library
/// roots. Emby ignores regular item filters in this shape; only an explicit
/// child scope or `Ids` item selection turns it into an item query.
pub(in crate::routes::items) fn is_user_root_items_request(
    query: &ItemsQuery,
    recursive: bool,
) -> bool {
    !recursive && query.ids.is_none()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::routes::items) enum RootBrowseMode {
    /// Preserve the caller's normal global-vs-user root projection.
    Default,
    /// Emby's virtual `AggregateFolder` (public ID 1), whose children are
    /// plain `Folder` DTOs even for a user-scoped query.
    AggregateFolder,
    /// Emby's virtual `UserRootFolder` (public ID 2), whose children are
    /// `CollectionFolder` DTOs even on the unscoped `/Items` route.
    UserRootFolder,
}

/// The unscoped `/Items` root is made of `Folder` entries. `IncludeItemTypes`
/// and `IsFolder` are evaluated against those synthetic roots after they have
/// been built; an explicit include list takes precedence over excludes.
pub(in crate::routes::items) fn filter_global_root_items(
    items: &mut Vec<Value>,
    query: &ItemsQuery,
) {
    let include_types = csv_values(query.include_item_types.as_deref());
    if !include_types.is_empty() {
        items.retain(|item| {
            item.get("Type")
                .and_then(Value::as_str)
                .is_some_and(|item_type| {
                    include_types
                        .iter()
                        .any(|include_type| item_type.eq_ignore_ascii_case(include_type))
                })
        });
        return;
    }

    if query.is_folder == Some(false) {
        items.clear();
        return;
    }

    let exclude_types = csv_values(query.exclude_item_types.as_deref());
    if exclude_types
        .iter()
        .any(|item_type| item_type.eq_ignore_ascii_case("Folder"))
    {
        // The only remaining reference item is the Live TV view. Linlang does
        // not support that explicitly excluded subsystem, so the video-only
        // root is empty.
        items.clear();
    }
}

pub(in crate::routes::items) fn root_folder_total(total: i32, query: &ItemsQuery) -> i32 {
    let mut representative_items = vec![json!({ "Type": "Folder" })];
    filter_global_root_items(&mut representative_items, query);
    if representative_items.is_empty() {
        0
    } else {
        total
    }
}

/// Projects the minimal DTO that Emby returns when a virtual root is selected
/// through the unscoped `Ids` query. It is intentionally not the richer
/// user-root detail DTO used by `/Users/{UserId}/Items/{Id}`.
pub(in crate::routes::items) fn selected_system_root_items(
    state: &ApiState,
    requested_ids: &[RequestedItemId],
    query: &ItemsQuery,
) -> Vec<Value> {
    let requested_fields = requested_fields(query.fields.as_deref());
    let mut seen = HashSet::new();
    let mut items = requested_ids
        .iter()
        .filter_map(|requested| match requested {
            RequestedItemId::SystemRoot(root)
                if seen.insert(root.id()) && system_root_matches_items_query(*root, query) =>
            {
                let mut item = Map::new();
                item.insert("Name".into(), json!(root.name()));
                item.insert("ServerId".into(), json!(state.config.server_id));
                item.insert("Id".into(), json!(root.id()));
                item.insert("IsFolder".into(), json!(true));
                item.insert("Type".into(), json!(root.item_type()));
                if requested_fields.contains("candownload") {
                    item.insert("CanDownload".into(), json!(false));
                }
                item.insert("ImageTags".into(), json!({}));
                item.insert("BackdropImageTags".into(), json!([]));
                Some(Value::Object(item))
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    apply_image_options_to_values(
        &mut items,
        query.enable_images,
        query.enable_image_types.as_deref(),
        query.image_type_limit,
    );
    items
}

pub(in crate::routes::items) fn system_root_matches_items_query(
    root: SystemRootItem,
    query: &ItemsQuery,
) -> bool {
    if query
        .search_term
        .as_deref()
        .is_some_and(|value| !value.trim().is_empty())
        || requested_is_folder(query) == Some(false)
    {
        return false;
    }

    let include_types = csv_values(query.include_item_types.as_deref());
    if !include_types.is_empty()
        && !include_types
            .iter()
            .any(|item_type| item_type.eq_ignore_ascii_case(root.item_type()))
    {
        return false;
    }

    !csv_values(query.exclude_item_types.as_deref())
        .iter()
        .any(|item_type| item_type.eq_ignore_ascii_case(root.item_type()))
}

pub(in crate::routes::items) async fn root_items_response(
    state: &ApiState,
    visibility_user_id: Uuid,
    requested_user_context: bool,
    root_mode: RootBrowseMode,
    q: &ItemsQuery,
) -> AppResult<Json<Value>> {
    let is_user_context = match root_mode {
        RootBrowseMode::Default => requested_user_context,
        RootBrowseMode::AggregateFolder => false,
        RootBrowseMode::UserRootFolder => true,
    };
    let include_user_data = requested_user_context && q.enable_user_data != Some(false);
    let (mut items, total) = root_folder_items(
        state,
        visibility_user_id,
        is_user_context,
        include_user_data,
        q.start_index.unwrap_or(0),
        q.limit,
        q.fields.as_deref(),
        q.enable_images,
        q.enable_image_types.as_deref(),
        q.image_type_limit,
    )
    .await?;
    let total = if is_user_context {
        total
    } else {
        filter_global_root_items(&mut items, q);
        root_folder_total(total, q)
    };
    let total = root_total_record_count(q, total, items.len(), is_user_context);
    Ok(Json(json!({
        "Items": items,
        "TotalRecordCount": total,
    })))
}

#[allow(clippy::too_many_arguments)]
pub(in crate::routes::items) async fn root_folder_items(
    state: &ApiState,
    visibility_user_id: Uuid,
    is_user_context: bool,
    include_user_data: bool,
    start_index: i64,
    limit: Option<i64>,
    fields: Option<&str>,
    enable_images: Option<bool>,
    enable_image_types: Option<&str>,
    image_type_limit: Option<i32>,
) -> AppResult<(Vec<Value>, i32)> {
    let requested_fields = requested_fields(fields);
    let libraries = load_visible_libraries(state, visibility_user_id).await?;
    let total = libraries.len();
    let start = start_index.max(0) as usize;
    let take = limit
        .unwrap_or_else(|| total.saturating_sub(start) as i64)
        .max(0) as usize;
    let page_libraries: Vec<_> = libraries.into_iter().skip(start).take(take).collect();
    let primary_image_tags = if enable_images != Some(false) {
        library_primary_image_tags(
            state,
            &page_libraries
                .iter()
                .map(|library| library.id)
                .collect::<Vec<_>>(),
        )
        .await?
    } else {
        HashMap::new()
    };
    let root_child_counts = if requested_fields.contains("childcount") {
        library_root_child_counts(state, visibility_user_id, &page_libraries).await?
    } else {
        HashMap::new()
    };

    let mut items = Vec::with_capacity(page_libraries.len());
    for library in page_libraries {
        let mut item = Map::new();
        item.insert("Name".into(), json!(library.name));
        item.insert("ServerId".into(), json!(state.config.server_id));
        item.insert("Id".into(), json!(library.id.to_string()));
        item.insert("IsFolder".into(), json!(true));
        item.insert(
            "Type".into(),
            json!(if is_user_context {
                "CollectionFolder"
            } else {
                "Folder"
            }),
        );
        // The generic root path still presents libraries as folders, but
        // Emby includes their stable library identity and collection type in
        // both generic and user-scoped responses.
        item.insert("Guid".into(), json!(library.id.to_string()));
        if !library.r#type.is_empty() && library.r#type != "mixed" {
            item.insert("CollectionType".into(), json!(library.r#type));
        }
        if requested_fields.contains("candownload") {
            item.insert("CanDownload".into(), json!(false));
        }
        if requested_fields.contains("childcount") {
            item.insert(
                "ChildCount".into(),
                json!(root_child_counts.get(&library.id).copied().unwrap_or(0)),
            );
        }
        if include_user_data {
            let user_data = if is_user_context {
                json!({
                    "PlaybackPositionTicks": 0,
                    "IsFavorite": false,
                    "Played": false,
                })
            } else {
                json!({
                    "PlaybackPositionTicks": 0,
                    "PlayCount": 0,
                    "IsFavorite": false,
                    "Played": false,
                })
            };
            item.insert("UserData".into(), user_data);
        }
        if enable_images != Some(false) {
            let image_tags = primary_image_tags
                .get(&library.id)
                .map(|tag| json!({ "Primary": tag }))
                .unwrap_or_else(|| json!({}));
            item.insert("ImageTags".into(), image_tags);
            item.insert("BackdropImageTags".into(), json!([]));
        }
        items.push(Value::Object(item));
    }
    apply_image_options_to_values(
        &mut items,
        enable_images,
        enable_image_types,
        image_type_limit,
    );
    Ok((items, total as i32))
}

async fn count_virtual_library_children(
    state: &ApiState,
    visibility_user_id: Uuid,
    access: &crate::routes::access::UserAccessContext,
    library: &emby_db::models::LibraryRow,
    config: &emby_core::virtual_library::VirtualLibraryConfig,
) -> AppResult<i64> {
    if config.mode == emby_core::virtual_library::VirtualLibraryMode::ExternalList {
        return crate::routes::external_lists::external_list_visible_count_for_library(
            state,
            library.id,
            config.external_list_id,
            access,
        )
        .await;
    }
    let mut query = ItemQuery {
        user_id: Some(visibility_user_id),
        limit: Some(0),
        skip_total_count: false,
        collapse_media_versions: true,
        ..Default::default()
    };
    access.apply_to_item_query(&mut query);
    crate::routes::virtual_libraries::apply_virtual_library_to_item_query(
        state,
        library,
        config,
        access,
        Some(visibility_user_id),
        &mut query,
        false,
    )
    .await?;
    Ok(emby_db::repo::items::query_items(&state.db, &query)
        .await?
        .total_count)
}

pub(in crate::routes::items) async fn library_root_child_counts(
    state: &ApiState,
    visibility_user_id: Uuid,
    libraries: &[emby_db::models::LibraryRow],
) -> AppResult<HashMap<i64, i64>> {
    if libraries.is_empty() {
        return Ok(HashMap::new());
    }
    let access = crate::routes::access::UserAccessContext::load(state, visibility_user_id).await?;
    let mut physical_libraries = Vec::new();
    let mut virtual_libraries = Vec::new();
    let mut boxsets_libraries = Vec::new();
    for library in libraries {
        if emby_db::repo::libraries::is_boxsets_library(library) {
            boxsets_libraries.push(library);
        } else if let Some(config) = library.virtual_library_config() {
            virtual_libraries.push((library, config));
        } else {
            physical_libraries.push(library);
        }
    }

    let mut result = if physical_libraries.is_empty() {
        HashMap::new()
    } else {
        let policy = access.visibility_policy();
        let library_ids: Vec<_> = physical_libraries
            .iter()
            .map(|library| library.id)
            .collect();
        let cache_key = || {
            let mut cache_tags = policy.blocked_tags.unwrap_or_default().to_vec();
            cache_tags.sort();
            format!(
                "library-root-child-counts:{}:rating={:?}:tags={}:inc={}",
                crate::state::hash_sorted_id_list(&library_ids),
                policy.parental_rating_limit,
                cache_tags.join(","),
                policy.tag_blocking_mode_inclusive,
            )
        };
        let cached = state
            .get_or_compute_media_read_json(cache_key, Duration::from_secs(60), || async {
                let counts = emby_db::repo::items::get_library_root_entity_counts(
                    &state.db,
                    &library_ids,
                    policy,
                )
                .await?;
                Ok(Value::Object(
                    physical_libraries
                        .iter()
                        .map(|library| {
                            let (movies, series, roots) =
                                counts.get(&library.id).copied().unwrap_or_default();
                            let count = match library.r#type.as_str() {
                                "movies" => movies,
                                "tvshows" => series,
                                _ => roots,
                            };
                            (library.id.to_string(), json!(count))
                        })
                        .collect(),
                ))
            })
            .await?;
        cached
            .as_object()
            .map(|object| {
                object
                    .iter()
                    .filter_map(|(id, count)| Some((id.parse::<i64>().ok()?, count.as_i64()?)))
                    .collect()
            })
            .unwrap_or_default()
    };

    for (library, config) in virtual_libraries {
        let count =
            count_virtual_library_children(state, visibility_user_id, &access, library, &config)
                .await?;
        result.insert(library.id, count);
    }
    if !boxsets_libraries.is_empty() {
        let count =
            i64::from(visible_collection_count(state, visibility_user_id, false, None, &[]).await?);
        for library in boxsets_libraries {
            result.insert(library.id, count);
        }
    }
    Ok(result)
}

// ── 用户根目录 ────────────────────────────────────────────────

pub(in crate::routes::items) async fn get_user_root(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(user_id_str): Path<String>,
) -> AppResult<impl IntoResponse> {
    let user_id = authorized_item_path_user_id(&auth, &user_id_str)?;

    Ok(Json(user_root_item_value(&state, user_id).await?))
}

pub(in crate::routes::items) async fn root_library_summary(
    state: &ApiState,
    user_id: Uuid,
) -> AppResult<(usize, String)> {
    let libs = load_visible_libraries(state, user_id).await?;
    let date_created = libs
        .iter()
        .map(|lib| lib.created_at)
        .min()
        .unwrap_or_else(chrono::Utc::now)
        .format("%Y-%m-%dT%H:%M:%S.0000000Z")
        .to_string();

    Ok((libs.len(), date_created))
}

async fn system_root_item_value(
    state: &ApiState,
    user_id: Uuid,
    id: &str,
    name: &str,
    item_type: &str,
    presentation_seed: &str,
    display_seed: &str,
) -> AppResult<Value> {
    let (child_count, date_created) = root_library_summary(state, user_id).await?;

    Ok(json!({
        "Name": name,
        "ServerId": state.config.server_id,
        "Id": id,
        "Etag": stable_tag("root:etag"),
        "DateCreated": date_created,
        "DateModified": "0001-01-01T00:00:00.0000000Z",
        "CanDelete": false,
        "CanDownload": false,
        "PresentationUniqueKey": stable_tag(presentation_seed),
        "SortName": name,
        "ForcedSortName": name,
        "ExternalUrls": [],
        "Taglines": [],
        "RemoteTrailers": [],
        "ProviderIds": {},
        "IsFolder": true,
        "Type": item_type,
        "UserData": {
            "PlaybackPositionTicks": 0,
            "IsFavorite": false,
            "Played": false,
        },
        "ChildCount": child_count,
        "DisplayPreferencesId": stable_tag(display_seed),
        "ImageTags": {},
        "BackdropImageTags": [],
        "LockedFields": [],
        "LockData": false,
    }))
}

pub(in crate::routes::items) async fn user_root_item_value(
    state: &ApiState,
    user_id: Uuid,
) -> AppResult<Value> {
    system_root_item_value(
        state,
        user_id,
        "2",
        "Media Folders",
        "UserRootFolder",
        "root:presentation",
        "root:display",
    )
    .await
}

pub(in crate::routes::items) async fn aggregate_root_item_value(
    state: &ApiState,
    user_id: Uuid,
) -> AppResult<Value> {
    system_root_item_value(
        state,
        user_id,
        "1",
        "root",
        "AggregateFolder",
        "aggregate-root:presentation",
        "aggregate-root:display",
    )
    .await
}
