use super::*;

/// Extra filter options for BoxSet browsing (`IsFolder`, `ExcludeItemIds`,
/// alphabetical range filters, and optional library-parent scoping).
#[derive(Default)]
pub(in crate::routes::items) struct BoxSetBrowseFilters<'a> {
    pub is_folder: Option<bool>,
    pub exclude_tokens: &'a [String],
    pub name_starts_with: Option<&'a str>,
    pub name_starts_with_or_greater: Option<&'a str>,
    pub name_less_than: Option<&'a str>,
    pub scope_library_ids: Option<&'a [i64]>,
    pub scope_entity_ids: Option<&'a [i64]>,
}

pub(in crate::routes::items) enum BoxSetParentScope {
    AllVisible,
    Libraries(Vec<i64>),
    VirtualLibrary {
        library_ids: Vec<i64>,
        entity_ids: Vec<i64>,
    },
    Empty,
}

/// Count through the same visibility and favorite filters as BoxSet browsing.
/// A zero limit skips sorting, artwork and DTO projection.
pub(in crate::routes::items) async fn visible_collection_count(
    state: &ApiState,
    viewer_user_id: Uuid,
    is_admin: bool,
    is_favorite: Option<bool>,
    collection_ids: &[i64],
) -> AppResult<i32> {
    let (_, total) = collection_box_sets_with_projection(
        state,
        viewer_user_id,
        is_admin,
        false,
        is_favorite,
        0,
        Some(0),
        &[],
        collection_ids,
        &BoxSetBrowseFilters::default(),
        None,
        None,
        None,
        ItemProjection::Browse,
        None,
        None,
        None,
        None,
    )
    .await?;
    Ok(total)
}

pub(in crate::routes::items) async fn collection_detail_item(
    state: &ApiState,
    viewer_user_id: Uuid,
    is_admin: bool,
    collection_id: i64,
) -> AppResult<Option<Value>> {
    let (collections, _) = collection_box_sets_with_projection(
        state,
        viewer_user_id,
        is_admin,
        true,
        None,
        0,
        None,
        &[],
        &[collection_id],
        &BoxSetBrowseFilters::default(),
        None,
        None,
        None,
        ItemProjection::Detail,
        None,
        None,
        None,
        None,
    )
    .await?;
    Ok(collections.into_iter().next())
}

pub(in crate::routes::items) async fn playlist_detail_item(
    state: &ApiState,
    viewer_user_id: Uuid,
    is_admin: bool,
    playlist_id: i64,
) -> AppResult<Option<Value>> {
    let Some(playlist) = emby_db::repo::playlists::get_by_id(&state.db, playlist_id).await? else {
        return Ok(None);
    };
    if !is_admin && playlist.user_id != viewer_user_id {
        return Ok(None);
    }
    let access = crate::routes::access::UserAccessContext::load(state, viewer_user_id).await?;
    let child_count = emby_db::repo::playlists::get_visible_item_count(
        &state.db,
        playlist.id,
        &access.visible_library_ids,
        access.parental_rating_limit,
        access.policy_tags(),
        access.policy_inclusive(),
    )
    .await?;
    let dto = BaseItemDto {
        id: Some(playlist.id.to_string()),
        name: Some(playlist.name.clone()),
        server_id: Some(state.config.server_id.clone()),
        etag: Some(stable_tag(&format!(
            "playlist:{}:{}:{}",
            playlist.id, playlist.created_at, playlist.name
        ))),
        date_created: Some(emby_date(playlist.created_at)),
        date_modified: Some(emby_date(playlist.created_at)),
        sort_name: Some(playlist.name.clone()),
        forced_sort_name: Some(playlist.name),
        media_type: playlist.media_type.or_else(|| Some("Video".into())),
        child_count: Some(child_count as i32),
        can_delete: Some(true),
        can_download: Some(false),
        supports_sync: Some(true),
        display_preferences_id: Some(playlist.id.to_string()),
        presentation_unique_key: Some(playlist.id.to_string()),
        item_type: Some("Playlist".into()),
        is_folder: Some(true),
        user_data: Some(default_user_data_with_favorite(false)),
        ..Default::default()
    };
    Ok(Some(project_item_dto_with_image_options(
        dto,
        ItemProjection::Detail,
        None,
        None,
        None,
        None,
    )))
}

pub(in crate::routes::items) async fn library_detail_item(
    state: &ApiState,
    viewer_user_id: Uuid,
    library_id: i64,
) -> AppResult<Option<Value>> {
    let visible = visible_library_ids(state, viewer_user_id).await?;
    if !visible.contains(&library_id) {
        return Ok(None);
    }
    let Some(library) = emby_db::repo::libraries::get_by_id(&state.db, library_id).await? else {
        return Ok(None);
    };
    let primary_tag = library_primary_image_tags(state, &[library.id])
        .await?
        .remove(&library.id);
    let child_count =
        library_root_child_counts(state, viewer_user_id, std::slice::from_ref(&library))
            .await?
            .remove(&library.id)
            .unwrap_or(0);
    let mut item = crate::routes::library::collection_folder_base_item(
        &state.config.server_id,
        &library,
        primary_tag,
        true,
    );
    if let Some(object) = item.as_object_mut() {
        object.insert("ChildCount".into(), json!(child_count));
    }
    Ok(Some(item))
}

#[allow(clippy::too_many_arguments)]
pub(in crate::routes::items) async fn collection_box_sets_with_projection(
    state: &ApiState,
    viewer_user_id: Uuid,
    is_admin: bool,
    include_user_data: bool,
    is_favorite: Option<bool>,
    start_index: i64,
    limit: Option<i64>,
    list_item_ids: &[i64],
    collection_ids: &[i64],
    extra: &BoxSetBrowseFilters<'_>,
    search_term: Option<&str>,
    sort_by: Option<&str>,
    sort_order: Option<&str>,
    projection: ItemProjection,
    fields: Option<&str>,
    enable_images: Option<bool>,
    enable_image_types: Option<&str>,
    image_type_limit: Option<i32>,
) -> AppResult<(Vec<Value>, i32)> {
    use emby_db::repo::collections::{CollectionBrowseQuery, browse_page_in_scope};

    if extra.is_folder == Some(false) {
        return Ok((Vec::new(), 0));
    }

    let SearchSortFlags {
        enable_chinese_search,
        enable_pinyin_sort,
    } = state.search_sort_flags().await;
    let access = crate::routes::access::UserAccessContext::load(state, viewer_user_id).await?;
    let page = browse_page_in_scope(
        &state.db,
        &CollectionBrowseQuery {
            viewer_user_id,
            is_admin,
            visible_library_ids: &access.visible_library_ids,
            policy: access.visibility_policy(),
            collection_ids,
            requested_item_ids: list_item_ids,
            exclude_tokens: extra.exclude_tokens,
            include_user_data,
            is_favorite,
            search_term,
            enable_chinese_search,
            enable_pinyin_sort,
            name_starts_with: extra.name_starts_with,
            name_starts_with_or_greater: extra.name_starts_with_or_greater,
            name_less_than: extra.name_less_than,
            sort_by,
            sort_order,
            start_index,
            limit,
        },
        extra.scope_library_ids,
        extra.scope_entity_ids,
    )
    .await?;
    let total = i32::try_from(page.total_count).unwrap_or(i32::MAX);
    if page.items.is_empty() {
        return Ok((Vec::new(), total));
    }
    let row_ids: Vec<i64> = page.items.iter().map(|row| row.collection.id).collect();
    let image_tags = collection_image_tags_for_ids(state, &row_ids).await?;
    let child_count_requested = requested_fields(fields).contains("childcount");
    let mut items = Vec::with_capacity(page.items.len());
    for row in page.items {
        let collection = row.collection;
        let (image_tags, backdrop_tags) = image_tags
            .get(&collection.id)
            .cloned()
            .unwrap_or_else(|| (Value::Object(Map::new()), Value::Array(Vec::new())));
        let collection_name = collection.name.clone();
        let collection_etag = collection_etag(&collection);
        let provider_ids = normalize_collection_provider_ids(&collection.provider_ids);
        let external_urls = collection_external_urls_from_providers(&provider_ids);
        let overview = collection
            .overview
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        let image_tags: HashMap<String, String> =
            serde_json::from_value(image_tags).unwrap_or_default();
        let backdrop_image_tags: Vec<String> =
            serde_json::from_value(backdrop_tags).unwrap_or_default();
        let has_primary_image = image_tags.contains_key("Primary");
        let mut item = BaseItemDto {
            id: Some(collection.id.to_string()),
            name: Some(collection_name.clone()),
            server_id: Some(state.config.server_id.clone()),
            etag: Some(collection_etag),
            date_created: Some(emby_date(collection.created_at)),
            date_modified: Some(emby_date(collection.date_modified)),
            can_delete: Some(is_admin || collection.user_id == Some(viewer_user_id)),
            linlang_is_private_collection: Some(collection.user_id.is_some()),
            can_download: Some(false),
            supports_sync: Some(true),
            display_order: Some("PremiereDate".into()),
            display_preferences_id: Some(viewer_user_id.to_string()),
            forced_sort_name: Some(collection_name.clone()),
            sort_name: Some(collection_name),
            overview,
            child_count: Some(row.visible_child_count.try_into().unwrap_or(i32::MAX)),
            lock_data: Some(collection.is_locked),
            presentation_unique_key: Some(collection.id.to_string()),
            provider_ids: Some(provider_ids),
            image_tags,
            backdrop_image_tags,
            primary_image_aspect_ratio: has_primary_image.then_some(2.0 / 3.0),
            external_urls: serde_json::from_value(Value::Array(external_urls)).unwrap_or_default(),
            item_type: Some("BoxSet".into()),
            is_folder: Some(true),
            ..Default::default()
        };
        if include_user_data {
            item.user_data = Some(default_user_data_with_favorite(row.is_favorite));
        }
        let mut item = project_item_dto_with_image_options(
            item,
            projection,
            fields,
            enable_images,
            enable_image_types,
            image_type_limit,
        );
        if matches!(projection, ItemProjection::Browse)
            && let Some(object) = item.as_object_mut()
        {
            // Box sets omit the generic folder count in Emby's default browse
            // projection unless explicitly requested via `Fields=ChildCount`,
            // and an unlocked collection omits LockData.
            if !child_count_requested {
                object.remove("ChildCount");
            }
            if !collection.is_locked {
                object.remove("LockData");
            }
        }
        items.push(item);
    }
    Ok((items, total))
}

pub(in crate::routes::items) async fn collection_image_tags_for_ids(
    state: &ApiState,
    collection_ids: &[i64],
) -> AppResult<HashMap<i64, (Value, Value)>> {
    let rows =
        emby_db::repo::images::list_owner_image_tags(&state.db, "Collection", collection_ids)
            .await?;
    let mut tags: HashMap<i64, (Map<String, Value>, Vec<Value>)> = HashMap::new();
    for (collection_id, image_type, tag) in rows {
        let (image_tags, backdrop_tags) = tags.entry(collection_id).or_default();
        if image_type.eq_ignore_ascii_case("Backdrop") {
            backdrop_tags.push(Value::String(tag));
        } else {
            image_tags.entry(image_type).or_insert(Value::String(tag));
        }
    }
    Ok(tags
        .into_iter()
        .map(|(id, (image_tags, backdrop_tags))| {
            (id, (Value::Object(image_tags), Value::Array(backdrop_tags)))
        })
        .collect())
}

pub(in crate::routes::items) fn collection_etag(
    collection: &emby_db::models::CollectionRow,
) -> String {
    stable_tag(&format!(
        "{}:{}:{}:{}",
        collection.id, collection.date_modified, collection.name, collection.provider_ids
    ))
}

pub(in crate::routes::items) fn normalize_collection_provider_ids(
    raw: &Value,
) -> HashMap<String, String> {
    let Some(obj) = raw.as_object() else {
        return HashMap::new();
    };
    let mut out = HashMap::with_capacity(obj.len());
    for (key, value) in obj {
        let trimmed_key = key.trim();
        if trimmed_key.is_empty() {
            continue;
        }
        let val = match value {
            Value::String(s) => {
                let trimmed = s.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_owned())
            }
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        };
        if let Some(val) = val {
            let canonical_key = if trimmed_key.eq_ignore_ascii_case("tmdb") {
                "Tmdb".to_owned()
            } else if trimmed_key.eq_ignore_ascii_case("imdb") {
                "Imdb".to_owned()
            } else if trimmed_key.eq_ignore_ascii_case("tvdb") {
                "Tvdb".to_owned()
            } else {
                trimmed_key.to_owned()
            };
            if canonical_key == trimmed_key || !out.contains_key(&canonical_key) {
                out.insert(canonical_key, val);
            }
        }
    }
    out
}

fn collection_external_urls_from_providers(providers: &HashMap<String, String>) -> Vec<Value> {
    providers
        .get("Tmdb")
        .filter(|id| !id.is_empty())
        .map(|id| {
            vec![json!({
                "Name": "TheMovieDb",
                "Url": format!("https://www.themoviedb.org/collection/{id}"),
            })]
        })
        .unwrap_or_default()
}

pub(in crate::routes::items) async fn collection_child_items(
    state: &ApiState,
    collection: &emby_db::models::CollectionRow,
    access: &UserAccessContext,
    viewer_user_id: Uuid,
    is_admin: bool,
    q: &ItemsQuery,
    mut query: ItemQuery,
) -> AppResult<(Vec<Value>, i32)> {
    let options = ItemListOptions {
        projection: ItemProjection::Browse,
        fields: q.fields.as_deref(),
        enable_images: q.enable_images,
        enable_image_types: q.enable_image_types.as_deref(),
        image_type_limit: q.image_type_limit,
        enable_user_data: q.enable_user_data,
        include_tv_counts: true,
    };
    let collection_id = collection.id;
    if !is_admin && collection.user_id.is_some() && collection.user_id != Some(viewer_user_id) {
        return Err(AppError::NotFound(format!(
            "Item {collection_id} not found"
        )));
    }
    if let Some(ext_list) =
        emby_db::repo::external_lists::get_by_target_collection_id(&state.db, collection_id).await?
    {
        let Some(visible) = crate::routes::external_lists::external_collection_scope(
            state,
            viewer_user_id,
            is_admin,
            collection,
            &ext_list.source_library_ids,
            access,
        )
        .await?
        else {
            return Err(AppError::NotFound(format!(
                "Item {collection_id} not found"
            )));
        };
        if ext_list.uses_dynamic_projection() {
            if query.force_empty {
                return Ok((Vec::new(), 0));
            }
            let (filters, force_empty) = external_list_filters_from_items_query(q, &query)?;
            if force_empty {
                return Ok((Vec::new(), 0));
            }
            return crate::routes::external_lists::evaluate_external_list_page(
                state,
                &ext_list,
                access,
                viewer_user_id,
                &filters,
                options,
                &visible,
            )
            .await;
        }
    }
    query.collection_id = Some(collection_id);
    query.user_id = Some(viewer_user_id);
    query.lite_projection = options.can_use_lite_projection();
    let result = emby_db::repo::items::query_items(&state.db, &query).await?;
    let items = options
        .finalize_rows(state, result.items, viewer_user_id, None, access, None)
        .await?;
    Ok((items, result.total_count as i32))
}
