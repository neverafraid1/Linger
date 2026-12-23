use super::*;

pub(super) fn value_items(value: &Value) -> &[Value] {
    value
        .as_array()
        .or_else(|| value.get("Items").and_then(Value::as_array))
        .map(Vec::as_slice)
        .unwrap_or_default()
}

/// Strict variant for migration pagination endpoints: requires either a JSON
/// array or an object containing an `"Items"` array so malformed/error payloads
/// are never silently treated as empty lists.
pub(super) fn strict_value_items<'a>(value: &'a Value, operation: &str) -> AppResult<&'a [Value]> {
    value
        .as_array()
        .or_else(|| value.get("Items").and_then(Value::as_array))
        .map(Vec::as_slice)
        .ok_or_else(|| {
            AppError::InternalError(format!(
                "Source Emby {operation} response is missing an Items array"
            ))
        })
}

pub(super) fn string_field(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

pub(super) fn usize_field(value: &Value, key: &str) -> Option<usize> {
    value
        .get(key)
        .and_then(|value| value.as_u64().or_else(|| value.as_str()?.parse().ok()))
        .and_then(|value| usize::try_from(value).ok())
}

pub(super) fn source_library(value: &Value) -> Option<SourceLibrary> {
    let id = string_field(value, "Id")?;
    let item_id = string_field(value, "ItemId").unwrap_or_else(|| id.clone());
    let collection_type = string_field(value, "CollectionType")
        .unwrap_or_else(|| "mixed".into())
        .to_ascii_lowercase();
    Some(SourceLibrary {
        id,
        guid: string_field(value, "Guid"),
        item_id,
        primary_image_item_id: string_field(value, "PrimaryImageItemId"),
        primary_image_tag: string_field(value, "PrimaryImageTag").or_else(|| {
            value
                .get("ImageTags")
                .and_then(|tags| string_field(tags, "Primary"))
        }),
        primary_image_data_url: None,
        name: string_field(value, "Name").unwrap_or_else(|| "Emby 媒体库".into()),
        collection_type: collection_type.clone(),
        locations: value
            .get("Locations")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
        library_options: value
            .get("LibraryOptions")
            .cloned()
            .unwrap_or_else(|| json!({})),
        supported: matches!(collection_type.as_str(), "movies" | "tvshows" | "boxsets"),
    })
}

pub(super) fn source_user(value: &Value) -> Option<SourceUser> {
    Some(SourceUser {
        id: string_field(value, "Id")?,
        name: string_field(value, "Name")?,
        has_password: value
            .get("HasPassword")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        primary_image_tag: string_field(value, "PrimaryImageTag").or_else(|| {
            value
                .get("ImageTags")
                .and_then(|tags| string_field(tags, "Primary"))
        }),
        policy: value.get("Policy").cloned().unwrap_or_else(|| json!({})),
        configuration: value
            .get("Configuration")
            .cloned()
            .unwrap_or_else(|| json!({})),
    })
}

pub(super) fn select_libraries<'a>(
    preview: &'a MigrationPreview,
    request: &MigrationRequest,
) -> Vec<&'a SourceLibrary> {
    let selected: HashSet<&str> = request.library_ids.iter().map(String::as_str).collect();
    preview
        .libraries
        .iter()
        .filter(|library| {
            library.supported
                && (request.import_all_libraries || selected.contains(library.id.as_str()))
        })
        .collect()
}

pub(super) fn select_users<'a>(
    preview: &'a MigrationPreview,
    request: &MigrationRequest,
) -> Vec<&'a SourceUser> {
    let selected: HashSet<&str> = request.user_ids.iter().map(String::as_str).collect();
    preview
        .users
        .iter()
        .filter(|user| request.import_all_users || selected.contains(user.id.as_str()))
        .collect()
}

pub(super) fn validate_selection(
    preview: &MigrationPreview,
    request: &MigrationRequest,
    libraries: &[&SourceLibrary],
    users: &[&SourceUser],
) -> AppResult<()> {
    if !request.import_all_libraries {
        let known: HashSet<&str> = preview
            .libraries
            .iter()
            .map(|item| item.id.as_str())
            .collect();
        if request
            .library_ids
            .iter()
            .any(|id| !known.contains(id.as_str()))
        {
            return Err(AppError::ValidationError(
                "A selected source library no longer exists".into(),
            ));
        }
        if request.library_ids.iter().any(|id| {
            preview
                .libraries
                .iter()
                .find(|item| item.id == *id)
                .is_some_and(|item| !item.supported)
        }) {
            return Err(AppError::ValidationError(
                "Only movie, TV, and collection libraries are currently supported".into(),
            ));
        }
    }
    if !request.import_all_users {
        let known: HashSet<&str> = preview.users.iter().map(|item| item.id.as_str()).collect();
        if request
            .user_ids
            .iter()
            .any(|id| !known.contains(id.as_str()))
        {
            return Err(AppError::ValidationError(
                "A selected source user no longer exists".into(),
            ));
        }
    }
    if libraries.is_empty() && users.is_empty() {
        return Err(AppError::ValidationError(
            "No supported library or user was selected".into(),
        ));
    }
    Ok(())
}

pub(super) fn validate_path_mappings(
    mut mappings: Vec<PathMapping>,
) -> AppResult<Vec<PathMapping>> {
    for mapping in &mut mappings {
        let from = mapping.from.trim();
        mapping.from = if matches!(from, "/" | "\\") {
            from.to_owned()
        } else {
            from.trim_end_matches(['/', '\\']).to_owned()
        };
        let to = mapping.to.trim();
        mapping.to = if to == "/" {
            to.to_owned()
        } else {
            to.trim_end_matches('/').to_owned()
        };
        if mapping.from.is_empty() || mapping.to.is_empty() {
            return Err(AppError::ValidationError(
                "PathMappings values must not be empty".into(),
            ));
        }
        if !Path::new(&mapping.to).is_absolute() {
            return Err(AppError::ValidationError(
                "PathMappings.To must be an absolute Linlang path".into(),
            ));
        }
    }
    let mut seen_from: HashMap<String, String> = HashMap::new();
    for mapping in &mappings {
        let key = mapping.from.to_ascii_lowercase();
        if let Some(prev_to) = seen_from.get(&key)
            && prev_to != &mapping.to
        {
            return Err(AppError::ValidationError(format!(
                "Conflicting PathMappings for source prefix '{}': '{}' vs '{}'",
                mapping.from, prev_to, mapping.to
            )));
        }
        seen_from.insert(key, mapping.to.clone());
    }
    mappings.sort_by_key(|mapping| std::cmp::Reverse(mapping.from.len()));
    Ok(mappings)
}

pub(super) fn remap_path(source: &str, mappings: &[PathMapping]) -> String {
    for mapping in mappings {
        if let Some(remainder) = path_mapping_remainder(source, &mapping.from) {
            if remainder.is_empty() {
                return mapping.to.clone();
            }
            return format!(
                "{}/{}",
                mapping.to.trim_end_matches('/'),
                remainder.trim_start_matches(['/', '\\']).replace('\\', "/")
            );
        }
    }
    source.to_owned()
}

pub(super) fn path_mapping_remainder<'a>(source: &'a str, prefix: &str) -> Option<&'a str> {
    let prefix_len = prefix.len();
    if source.len() < prefix_len
        || !source
            .get(..prefix_len)
            .is_some_and(|candidate| candidate.eq_ignore_ascii_case(prefix))
    {
        return None;
    }
    let remainder = source.get(prefix_len..)?;
    (remainder.is_empty() || prefix.ends_with(['/', '\\']) || remainder.starts_with(['/', '\\']))
        .then_some(remainder)
}

pub(super) fn imported_library_options(
    source: &SourceLibrary,
    paths: &[String],
    server_id: &str,
) -> Value {
    let supported = system::default_library_options(&source.collection_type);
    let mut filtered = Map::new();
    if let (Some(source_options), Some(supported_options)) =
        (source.library_options.as_object(), supported.as_object())
    {
        for (key, value) in source_options {
            if supported_options.contains_key(key) {
                filtered.insert(key.clone(), value.clone());
            }
        }
    }
    let mut options =
        library::updated_library_options(&Value::Object(filtered), &source.collection_type);
    let path_infos = paths
        .iter()
        .map(|path| library::stored_path_info(path, None))
        .collect();
    options = library::options_with_path_infos(&options, path_infos);
    if let Some(options) = options.as_object_mut() {
        options.insert(
            "LinlangEmbyImport".into(),
            json!({
                "ServerId": server_id,
                "LibraryId": source.id,
                "LibraryGuid": source.guid,
                "ItemId": source.item_id,
            }),
        );
    }
    options
}

pub(super) async fn upsert_imported_library(
    state: &ApiState,
    source: &SourceLibrary,
    paths: &[String],
    options: &Value,
    server_id: &str,
) -> AppResult<(Uuid, emby_core::state::LibraryImportGuard)> {
    let libraries = emby_db::repo::libraries::get_all(&state.db).await?;
    let path_value = json!(paths);
    let existing = libraries.iter().find(|library| {
        let marker = library.options.get("LinlangEmbyImport");
        let marker_matches = marker
            .and_then(|value| value.get("ServerId"))
            .and_then(Value::as_str)
            == Some(server_id)
            && marker
                .and_then(|value| value.get("LibraryId"))
                .and_then(Value::as_str)
                == Some(source.id.as_str());
        marker_matches || (library.r#type == source.collection_type && library.paths == path_value)
    });
    let id = if let Some(existing) = existing {
        emby_db::repo::libraries::update(
            &state.db,
            existing.id,
            Some(&source.name),
            Some(&path_value),
            Some(options),
        )
        .await?;
        existing.id
    } else {
        emby_db::repo::libraries::insert(
            &state.db,
            &source.name,
            &source.collection_type,
            &path_value,
            options,
        )
        .await?
    };
    // Install the guard before the next await. The row is now visible to the
    // watcher, so this closes the creation-to-registration race.
    let import_guard = state.inner.begin_library_import(id);
    state.invalidate_all_visible_library_ids().await;
    state.notify_library_watchers();
    Ok((id, import_guard))
}

pub(super) fn normalize_source_library_key(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Ok(uuid) = Uuid::parse_str(trimmed) {
        uuid.simple().to_string()
    } else {
        trimmed.to_owned()
    }
}

pub(super) fn register_source_library_target(
    mappings: &mut HashMap<String, Uuid>,
    source_id: &str,
    library_id: Uuid,
) {
    let trimmed = source_id.trim();
    if trimmed.is_empty() {
        return;
    }
    mappings.insert(trimmed.to_owned(), library_id);
    let normalized = normalize_source_library_key(trimmed);
    if normalized != trimmed {
        mappings.insert(normalized, library_id);
    }
}

pub(super) fn lookup_source_library_target(
    mappings: &HashMap<String, Uuid>,
    source_id: &str,
) -> Option<Uuid> {
    let trimmed = source_id.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(&id) = mappings.get(trimmed) {
        return Some(id);
    }
    let normalized = normalize_source_library_key(trimmed);
    if let Some(&id) = mappings.get(&normalized) {
        return Some(id);
    }
    if let Ok(uuid) = Uuid::parse_str(trimmed) {
        for (key, &target) in mappings {
            if Uuid::parse_str(key.trim()).is_ok_and(|k| k == uuid) {
                return Some(target);
            }
        }
    }
    None
}

pub(super) async fn imported_library_id_map(
    state: &ApiState,
    server_id: &str,
) -> AppResult<HashMap<String, Uuid>> {
    let mut result = HashMap::new();
    for library in emby_db::repo::libraries::get_all(&state.db).await? {
        let Some(marker) = library.options.get("LinlangEmbyImport") else {
            continue;
        };
        if marker.get("ServerId").and_then(Value::as_str) != Some(server_id) {
            continue;
        }
        for key in ["LibraryId", "LibraryGuid", "ItemId"] {
            if let Some(source_id) = marker.get(key).and_then(Value::as_str) {
                register_source_library_target(&mut result, source_id, library.id);
            }
        }
    }
    Ok(result)
}

pub(super) async fn physical_target(
    state: &ApiState,
    library_id: Uuid,
    source_item: &Value,
    mappings: &[PathMapping],
    context: &mut LibraryImportContext,
) -> AppResult<Option<Uuid>> {
    let Some(source_path) = string_field(source_item, "Path") else {
        return Ok(None);
    };
    let target_path = remap_path(&source_path, mappings);
    let Some(target) = items::get_by_path_in_library(&state.db, library_id, &target_path).await?
    else {
        return Ok(None);
    };
    if target.r#type == "Episode" {
        if let (Some(source_series_id), Some(target_series_id)) =
            (string_field(source_item, "SeriesId"), target.series_id)
        {
            context
                .source_series_targets
                .insert(source_series_id.clone(), target_series_id);
            if let Some(target_season_id) = target.season_id {
                context.source_series_season_targets.insert(
                    (
                        source_series_id,
                        i32_field(source_item, "ParentIndexNumber"),
                    ),
                    target_season_id,
                );
            }
        }
        if let (Some(source_parent_id), Some(target_season_id)) =
            (string_field(source_item, "ParentId"), target.season_id)
            && string_field(source_item, "SeriesId").as_deref() != Some(source_parent_id.as_str())
        {
            context
                .source_season_targets
                .insert(source_parent_id, target_season_id);
        }
    }
    Ok(Some(target.id))
}

pub(super) fn hierarchy_target(
    source_item: &Value,
    context: &LibraryImportContext,
) -> Option<Uuid> {
    let id = string_field(source_item, "Id")?;
    match string_field(source_item, "Type").as_deref() {
        Some("Series") => context.source_series_targets.get(&id).copied(),
        Some("Season") => context.source_season_targets.get(&id).copied().or_else(|| {
            let source_series_id = string_field(source_item, "SeriesId")?;
            context
                .source_series_season_targets
                .get(&(source_series_id, i32_field(source_item, "IndexNumber")))
                .copied()
        }),
        _ => None,
    }
}

pub(super) async fn import_source_item(
    state: &ApiState,
    source_item: &Value,
    target_id: Uuid,
    mappings: &[PathMapping],
    source_server_id: &str,
    people_cache: &PersonImportCache,
) -> AppResult<Uuid> {
    let people = normalized_people(source_item, source_server_id, people_cache);
    let mut extra_data = Map::new();
    if let Some(series_name) = string_field(source_item, "SeriesName") {
        extra_data.insert("SeriesName".into(), json!(series_name));
    }
    if let Some(season_name) = string_field(source_item, "SeasonName") {
        extra_data.insert("SeasonName".into(), json!(season_name));
    }
    if let Some(forced_sort_name) = string_field(source_item, "ForcedSortName") {
        extra_data.insert("ForcedSortName".into(), json!(forced_sort_name));
    }
    if let Some(locations) = source_item
        .get("ProductionLocations")
        .filter(|value| value.as_array().is_some_and(|items| !items.is_empty()))
    {
        extra_data.insert("ProductionLocations".into(), locations.clone());
    }
    if let Some(critic_rating) = f32_field(source_item, "CriticRating") {
        extra_data.insert("CriticRating".into(), json!(critic_rating));
    }
    if let Some(status) = string_field(source_item, "Status") {
        extra_data.insert("Status".into(), json!(status));
    }
    if let Some(air_days) = source_item
        .get("AirDays")
        .filter(|value| value.as_array().is_some_and(|items| !items.is_empty()))
    {
        extra_data.insert("AirDays".into(), air_days.clone());
    }
    if let Some(air_time) = string_field(source_item, "AirTime") {
        extra_data.insert("AirTime".into(), json!(air_time));
    }
    extra_data.insert(
        "LinlangEmbyImport".into(),
        json!({
            "ServerId": source_server_id,
            "ItemId": string_field(source_item, "Id"),
        }),
    );
    let update = MediaItemUpdate {
        name: string_field(source_item, "Name"),
        original_title: string_field(source_item, "OriginalTitle"),
        sort_name: string_field(source_item, "SortName"),
        overview: string_field(source_item, "Overview"),
        tagline: source_item
            .get("Taglines")
            .and_then(Value::as_array)
            .and_then(|values| values.first())
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| string_field(source_item, "Tagline")),
        production_year: i32_field(source_item, "ProductionYear"),
        community_rating: f32_field(source_item, "CommunityRating"),
        official_rating: string_field(source_item, "OfficialRating"),
        premiere_date: date_field(source_item, "PremiereDate"),
        end_date: date_field(source_item, "EndDate"),
        run_time_ticks: i64_field(source_item, "RunTimeTicks"),
        index_number: i32_field(source_item, "IndexNumber"),
        parent_index_number: i32_field(source_item, "ParentIndexNumber"),
        provider_ids: source_item.get("ProviderIds").cloned(),
        people: Some(people),
        genres: source_item.get("Genres").cloned(),
        studios: source_item.get("Studios").cloned(),
        tags: source_item.get("Tags").cloned(),
        external_urls: source_item.get("ExternalUrls").cloned(),
        remote_trailers: source_item.get("RemoteTrailers").cloned(),
        locked_fields: source_item.get("LockedFields").cloned(),
        extra_data: Some(Value::Object(extra_data)),
        ..Default::default()
    };
    let target_id = items::update_metadata(&state.db, target_id, &update).await?;
    people::cache_item_person_projection(&state.db, target_id).await?;

    if matches!(
        string_field(source_item, "Type").as_deref(),
        Some("Movie" | "Episode" | "Video")
    ) {
        import_media_info(state, source_item, target_id, mappings).await?;
    }
    if let Some(chapters) = source_item.get("Chapters").filter(|value| value.is_array()) {
        let mut chapters = chapters.clone();
        // An Emby ImagePath points into the source server's private cache.
        // Chapter artwork is copied through the image API below, so never
        // persist that inaccessible filesystem path in Linlang.
        if let Some(chapters) = chapters.as_array_mut() {
            for chapter in chapters {
                if let Some(chapter) = chapter.as_object_mut() {
                    chapter.remove("ImagePath");
                }
            }
        }
        items::update_chapters(&state.db, target_id, &chapters).await?;
    }
    Ok(target_id)
}

pub(super) async fn import_media_info(
    state: &ApiState,
    source_item: &Value,
    target_id: Uuid,
    mappings: &[PathMapping],
) -> AppResult<()> {
    let target = items::get_by_id(&state.db, target_id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("Item {target_id} not found")))?;
    let mut media_sources = source_item
        .get("MediaSources")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if imported_media_info_is_incomplete(source_item, &media_sources) {
        tracing::debug!(
            item_id = %target.public_id,
            item_name = %target.name,
            "Skipping incomplete Emby media info"
        );
        return Ok(());
    }
    for (index, media_source) in media_sources.iter_mut().enumerate() {
        let Some(object) = media_source.as_object_mut() else {
            continue;
        };
        if let Some(path) = object.get("Path").and_then(Value::as_str) {
            object.insert("Path".into(), json!(remap_path(path, mappings)));
        }
        object.insert(
            "Id".into(),
            json!(if index == 0 {
                format!("mediasource_{}", target.public_id)
            } else {
                format!("mediasource_{}_{}", target.public_id, index)
            }),
        );
        object.insert("ItemId".into(), json!(target.public_id.to_string()));
        object.remove("DirectStreamUrl");
        object.remove("TranscodingUrl");
        if let Some(streams) = object.get_mut("MediaStreams") {
            remap_media_stream_paths(streams, mappings);
        }
    }
    let top_level_streams = source_item
        .get("MediaStreams")
        .filter(|value| value.is_array());
    let source_streams = media_sources
        .iter()
        .filter_map(|source| source.get("MediaStreams"))
        .find(|streams| streams_have_audio_or_video(streams));
    let mut streams = top_level_streams
        .filter(|streams| streams_have_audio_or_video(streams))
        .or(source_streams)
        .or(top_level_streams)
        .cloned()
        .unwrap_or_else(|| json!([]));
    remap_media_stream_paths(&mut streams, mappings);
    let sources = Value::Array(media_sources);
    let video_stream = streams.as_array().and_then(|streams| {
        streams.iter().find(|stream| {
            string_field(stream, "Type").is_some_and(|value| value.eq_ignore_ascii_case("Video"))
        })
    });
    let audio_stream = streams.as_array().and_then(|streams| {
        streams.iter().find(|stream| {
            string_field(stream, "Type").is_some_and(|value| value.eq_ignore_ascii_case("Audio"))
        })
    });
    let first_source = sources.as_array().and_then(|values| values.first());
    items::update_media_info(
        &state.db,
        target_id,
        &sources,
        &streams,
        video_stream
            .and_then(|value| value.get("Codec"))
            .and_then(Value::as_str),
        audio_stream
            .and_then(|value| value.get("Codec"))
            .and_then(Value::as_str),
        video_stream
            .and_then(|value| i32_field(value, "Width"))
            .or_else(|| i32_field(source_item, "Width")),
        video_stream
            .and_then(|value| i32_field(value, "Height"))
            .or_else(|| i32_field(source_item, "Height")),
        video_stream.and_then(|value| f32_field(value, "AverageFrameRate")),
        first_source
            .and_then(|value| value.get("Container"))
            .and_then(Value::as_str)
            .or_else(|| source_item.get("Container").and_then(Value::as_str)),
        first_source
            .and_then(|value| i64_field(value, "Size"))
            .or_else(|| i64_field(source_item, "Size")),
        first_source
            .and_then(|value| i64_field(value, "RunTimeTicks"))
            .or_else(|| i64_field(source_item, "RunTimeTicks")),
    )
    .await
}

/// Emby can return a structurally non-empty `MediaSources` array before it has
/// probed the file. Persisting that placeholder prevents a later scan from
/// distinguishing it from real media information.
pub(super) fn imported_media_info_is_incomplete(
    source_item: &Value,
    media_sources: &[Value],
) -> bool {
    let maximum = |key: &str| {
        media_sources
            .iter()
            .filter_map(|source| i64_field(source, key))
            .chain(i64_field(source_item, key))
            .max()
            .unwrap_or(0)
    };
    let source_streams = media_sources.iter().flat_map(|source| {
        source
            .get("MediaStreams")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
    });
    let item_streams = source_item
        .get("MediaStreams")
        .and_then(Value::as_array)
        .into_iter()
        .flatten();
    let has_audio_or_video = source_streams.chain(item_streams).any(|stream| {
        string_field(stream, "Type")
            .is_some_and(|kind| matches!(kind.to_ascii_lowercase().as_str(), "video" | "audio"))
    });
    maximum("Size") <= 0 || maximum("Bitrate") <= 0 || !has_audio_or_video
}

pub(super) fn streams_have_audio_or_video(streams: &Value) -> bool {
    streams.as_array().into_iter().flatten().any(|stream| {
        string_field(stream, "Type")
            .is_some_and(|kind| matches!(kind.to_ascii_lowercase().as_str(), "video" | "audio"))
    })
}

pub(super) fn remap_media_stream_paths(streams: &mut Value, mappings: &[PathMapping]) {
    for stream in streams.as_array_mut().into_iter().flatten() {
        let Some(stream) = stream.as_object_mut() else {
            continue;
        };
        if let Some(path) = stream.get("Path").and_then(Value::as_str) {
            stream.insert("Path".into(), json!(remap_path(path, mappings)));
        }
    }
}
