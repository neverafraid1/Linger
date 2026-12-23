use std::{ffi::OsString, path::PathBuf};

use emby_core::library_options::default_library_options;

use super::*;
use crate::library_helpers::{options_with_path_infos, stored_path_info, updated_library_options};

/// Caches `read_dir` file listings per parent folder so direct Emby migration
/// can verify physical file presence in O(folders) instead of O(files) over
/// network/FUSE mounts such as CloudDrive2.
#[derive(Default)]
pub struct DirectoryPresenceCache {
    dirs: HashMap<PathBuf, Option<HashSet<OsString>>>,
}

impl DirectoryPresenceCache {
    pub fn cached_dir_count(&self) -> usize {
        self.dirs.len()
    }

    pub async fn file_exists(&mut self, path: &Path, allowed_roots: &[PathBuf]) -> bool {
        if !path_is_within_roots(path, allowed_roots) {
            return false;
        }
        let (Some(parent), Some(file_name)) = (path.parent(), path.file_name()) else {
            return false;
        };
        if let Some(cached) = self.dirs.get(parent) {
            return cached
                .as_ref()
                .is_some_and(|entries| entries.contains(file_name));
        }
        match tokio::fs::read_dir(parent).await {
            Ok(mut rd) => {
                let mut names = HashSet::new();
                let mut read_complete = true;
                loop {
                    match rd.next_entry().await {
                        Ok(Some(entry)) => {
                            let is_dir = entry
                                .file_type()
                                .await
                                .map(|ft| ft.is_dir())
                                .unwrap_or(false);
                            if !is_dir {
                                names.insert(entry.file_name());
                            }
                        }
                        Ok(None) => break,
                        Err(error) => {
                            tracing::warn!(
                                dir = %parent.display(),
                                %error,
                                "Transient read_dir error during Emby import; falling back to direct stat without caching partial directory"
                            );
                            read_complete = false;
                            break;
                        }
                    }
                }
                if read_complete {
                    let present = names.contains(file_name);
                    self.dirs.insert(parent.to_path_buf(), Some(names));
                    present
                } else {
                    tokio::fs::metadata(path)
                        .await
                        .is_ok_and(|meta| meta.is_file())
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                self.dirs.insert(parent.to_path_buf(), None);
                false
            }
            Err(_) => tokio::fs::metadata(path)
                .await
                .is_ok_and(|meta| meta.is_file()),
        }
    }
}

pub fn path_is_within_roots(path: &Path, allowed_roots: &[PathBuf]) -> bool {
    if !path.is_absolute()
        || path
            .components()
            .any(|component| matches!(component, std::path::Component::ParentDir))
    {
        return false;
    }
    allowed_roots
        .iter()
        .any(|root| path != root && path.starts_with(root))
}

fn is_season_folder_name(name: &str) -> bool {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    if matches!(lower.as_str(), "specials" | "season" | "season unknown") {
        return true;
    }
    if let Some(rest) = lower.strip_prefix("season") {
        let digits = rest.trim_start_matches([' ', '.', '_', '-']);
        if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
            return true;
        }
    }
    if let Some(rest) = lower.strip_prefix('s')
        && !rest.is_empty()
        && rest.bytes().all(|b| b.is_ascii_digit())
    {
        return true;
    }
    trimmed.starts_with('第') && trimmed.ends_with('季')
}

/// Derives `(series_folder_path, season_folder_path)` from a remapped episode
/// file path while guaranteeing returned paths stay strictly below one of the
/// library's `allowed_roots`.
pub fn derive_episode_hierarchy_paths(
    episode_path: &Path,
    allowed_roots: &[PathBuf],
) -> (Option<String>, Option<String>) {
    let Some(parent) = episode_path.parent() else {
        return (None, None);
    };
    if !path_is_within_roots(parent, allowed_roots) {
        return (None, None);
    }
    let parent_name = parent.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if is_season_folder_name(parent_name) {
        let season_path = Some(parent.to_string_lossy().into_owned());
        let series_path = parent
            .parent()
            .filter(|grandparent| path_is_within_roots(grandparent, allowed_roots))
            .map(|grandparent| grandparent.to_string_lossy().into_owned());
        return (series_path, season_path);
    }
    (Some(parent.to_string_lossy().into_owned()), None)
}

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
pub fn strict_value_items<'a>(value: &'a Value, operation: &str) -> AppResult<&'a [Value]> {
    value
        .as_array()
        .or_else(|| value.get("Items").and_then(Value::as_array))
        .map(Vec::as_slice)
        .ok_or_else(|| {
            AppError::BadGateway(format!(
                "源 Emby {operation} 响应缺少 Items 数组，请确认源服务器接口正常"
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

pub fn source_library(value: &Value) -> Option<SourceLibrary> {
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
        missing_locations: Vec::new(),
        library_options: value
            .get("LibraryOptions")
            .filter(|v| !v.is_null())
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
        policy: value
            .get("Policy")
            .filter(|v| !v.is_null())
            .cloned()
            .unwrap_or_else(|| json!({})),
        configuration: value
            .get("Configuration")
            .filter(|v| !v.is_null())
            .cloned()
            .unwrap_or_else(|| json!({})),
    })
}

pub fn select_libraries<'a>(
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

pub fn select_users<'a>(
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

pub fn validate_selection(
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

pub fn validate_path_mappings(mut mappings: Vec<PathMapping>) -> AppResult<Vec<PathMapping>> {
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

pub fn remap_path(source: &str, mappings: &[PathMapping]) -> String {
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

pub fn imported_library_options(
    source: &SourceLibrary,
    paths: &[String],
    server_id: &str,
) -> Value {
    let supported = default_library_options(&source.collection_type);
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
    let mut options = updated_library_options(&Value::Object(filtered), &source.collection_type);
    let path_infos = paths
        .iter()
        .map(|path| stored_path_info(path, None))
        .collect();
    options = options_with_path_infos(&options, path_infos);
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
    state: &AppState,
    source: &SourceLibrary,
    paths: &[String],
    options: &Value,
    server_id: &str,
) -> AppResult<(i64, emby_core::state::LibraryImportGuard)> {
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
    let import_guard = state.begin_library_import(id);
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
    mappings: &mut HashMap<String, i64>,
    source_id: &str,
    library_id: i64,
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
    mappings: &HashMap<String, i64>,
    source_id: &str,
) -> Option<i64> {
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
    state: &AppState,
    server_id: &str,
) -> AppResult<HashMap<String, i64>> {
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

pub(super) struct ExistingPhysicalTarget {
    pub(super) id: i64,
    pub(super) entity_id: i64,
    pub(super) item_type: String,
    pub(super) series_id: Option<i64>,
    pub(super) season_id: Option<i64>,
}

pub(super) fn record_episode_hierarchy_context(
    source_item: &Value,
    series_id: Option<i64>,
    season_id: Option<i64>,
    context: &mut LibraryImportContext,
) {
    if let (Some(source_series_id), Some(target_series_id)) =
        (string_field(source_item, "SeriesId"), series_id)
    {
        context
            .source_series_targets
            .insert(source_series_id.clone(), target_series_id);
        if let Some(target_season_id) = season_id {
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
        (string_field(source_item, "ParentId"), season_id)
        && string_field(source_item, "SeriesId").as_deref() != Some(source_parent_id.as_str())
    {
        context
            .source_season_targets
            .insert(source_parent_id, target_season_id);
    }
}

pub fn hierarchy_target(source_item: &Value, context: &LibraryImportContext) -> Option<i64> {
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

fn build_item_extra_data(source_item: &Value, source_server_id: &str) -> Map<String, Value> {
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
    extra_data
}

fn extract_tagline(source_item: &Value) -> Option<String> {
    source_item
        .get("Taglines")
        .and_then(Value::as_array)
        .and_then(|values| values.first())
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| string_field(source_item, "Tagline"))
}

fn extract_sanitized_chapters(source_item: &Value) -> Option<Value> {
    let mut chapters = source_item
        .get("Chapters")
        .filter(|value| value.is_array())?
        .clone();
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
    Some(chapters)
}

struct PreparedMediaInfo {
    sources: Value,
    streams: Value,
    video_codec: Option<String>,
    audio_codec: Option<String>,
    width: Option<i32>,
    height: Option<i32>,
    average_frame_rate: Option<f32>,
    container: Option<String>,
    size: Option<i64>,
    run_time_ticks: Option<i64>,
}

fn prepare_media_info(
    source_item: &Value,
    target_id: Option<i64>,
    mappings: &[PathMapping],
) -> Option<PreparedMediaInfo> {
    let mut media_sources = source_item
        .get("MediaSources")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if imported_media_info_is_incomplete(source_item, &media_sources) {
        return None;
    }
    for (index, media_source) in media_sources.iter_mut().enumerate() {
        let Some(object) = media_source.as_object_mut() else {
            continue;
        };
        if let Some(path) = object.get("Path").and_then(Value::as_str) {
            object.insert("Path".into(), json!(remap_path(path, mappings)));
        }
        if let Some(target_id) = target_id {
            object.insert(
                "Id".into(),
                json!(if index == 0 {
                    format!("mediasource_{target_id}")
                } else {
                    format!("mediasource_{target_id}_{index}")
                }),
            );
            object.insert("ItemId".into(), json!(target_id.to_string()));
        }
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
    Some(PreparedMediaInfo {
        video_codec: video_stream
            .and_then(|value| value.get("Codec"))
            .and_then(Value::as_str)
            .map(str::to_owned),
        audio_codec: audio_stream
            .and_then(|value| value.get("Codec"))
            .and_then(Value::as_str)
            .map(str::to_owned),
        width: video_stream
            .and_then(|value| i32_field(value, "Width"))
            .or_else(|| i32_field(source_item, "Width")),
        height: video_stream
            .and_then(|value| i32_field(value, "Height"))
            .or_else(|| i32_field(source_item, "Height")),
        average_frame_rate: video_stream.and_then(|value| f32_field(value, "AverageFrameRate")),
        container: first_source
            .and_then(|value| value.get("Container"))
            .and_then(Value::as_str)
            .or_else(|| source_item.get("Container").and_then(Value::as_str))
            .map(str::to_owned),
        size: first_source
            .and_then(|value| i64_field(value, "Size"))
            .or_else(|| i64_field(source_item, "Size")),
        run_time_ticks: first_source
            .and_then(|value| i64_field(value, "RunTimeTicks"))
            .or_else(|| i64_field(source_item, "RunTimeTicks")),
        sources,
        streams,
    })
}

async fn resolve_strm_target_if_applicable(target_path: &Path) -> Option<String> {
    if !emby_scanner::formats::is_strm_file(target_path) {
        return None;
    }
    let content = match emby_media::strm::read_strm_file(target_path).await {
        Ok(content) => content,
        Err(error) => {
            tracing::warn!(path = %target_path.display(), %error, "Cannot read STRM file during Emby import");
            return None;
        }
    };
    emby_media::strm::resolve_strm_target(target_path, &content).map(|src| match src {
        emby_media::strm::MediaSource::Local { path } => path.to_string_lossy().into_owned(),
        emby_media::strm::MediaSource::Remote { url } => url,
    })
}

#[allow(clippy::too_many_arguments)]
async fn ensure_direct_episode_hierarchy(
    state: &AppState,
    library_id: i64,
    source_item: &Value,
    target_path: &Path,
    allowed_roots: &[PathBuf],
    source_server_id: &str,
    context: &mut LibraryImportContext,
) -> AppResult<(i64, i64)> {
    let source_series_id = string_field(source_item, "SeriesId");
    let source_parent_id = string_field(source_item, "ParentId");
    let season_number = i32_field(source_item, "ParentIndexNumber");
    let (series_folder_path, season_folder_path) =
        derive_episode_hierarchy_paths(target_path, allowed_roots);
    let series_name = string_field(source_item, "SeriesName")
        .or_else(|| {
            series_folder_path
                .as_deref()
                .and_then(|p| Path::new(p).file_name())
                .and_then(|n| n.to_str())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "Unknown Series".into());

    let series_id = if let Some(sid) = source_series_id
        .as_deref()
        .and_then(|id| context.source_series_targets.get(id).copied())
    {
        sid
    } else {
        let mut matched_series = None;
        if let Some(src_sid) = source_series_id.as_deref() {
            let candidates = items::version_candidates_by_emby_import(
                &state.db,
                source_server_id,
                &[src_sid.to_owned()],
            )
            .await?;
            matched_series = candidates
                .get(src_sid)
                .and_then(|list| {
                    list.iter()
                        .find(|c| c.library_id == library_id && c.media_type == "Series")
                })
                .map(|c| c.version_id);
        }
        let mut insert_series_path = series_folder_path.clone();
        if matched_series.is_none()
            && let Some(path) = insert_series_path.as_deref()
        {
            if let Some(existing_series) =
                items::find_synthetic_series_by_path(&state.db, library_id, path).await?
            {
                let existing_src_id = existing_series
                    .extra_data
                    .get("LinlangEmbyImport")
                    .and_then(|m| m.get("ItemId"))
                    .and_then(Value::as_str);
                if existing_src_id.is_none() || existing_src_id == source_series_id.as_deref() {
                    matched_series = Some(existing_series.id);
                } else {
                    insert_series_path = None;
                }
            } else if items::get_by_path_in_library(&state.db, library_id, path)
                .await?
                .is_some()
            {
                insert_series_path = None;
            }
        }
        let series_id = if let Some(id) = matched_series {
            id
        } else {
            let mut extra = Map::new();
            if let Some(src_sid) = source_series_id.as_deref() {
                extra.insert(
                    "LinlangEmbyImport".into(),
                    json!({ "ServerId": source_server_id, "ItemId": src_sid }),
                );
            }
            let row = items::MediaItemInsert {
                name: series_name.clone(),
                sort_name: Some(series_name.to_lowercase()),
                item_type: "Series".into(),
                library_id,
                path: insert_series_path,
                date_created: Utc::now(),
                is_folder: true,
                is_synthetic: true,
                media_sources: json!([]),
                media_streams: json!([]),
                provider_ids: json!({}),
                image_tags: json!({}),
                backdrop_image_tags: json!([]),
                people: json!([]),
                genres: json!([]),
                studios: json!([]),
                tags: json!([]),
                chapters: json!([]),
                external_urls: json!([]),
                remote_trailers: json!([]),
                locked_fields: json!([]),
                extra_data: Value::Object(extra),
                ..Default::default()
            };
            items::insert(&state.db, &row).await?
        };
        if let Some(src_sid) = source_series_id.as_ref() {
            context
                .source_series_targets
                .insert(src_sid.clone(), series_id);
        }
        series_id
    };

    let cached_season = source_parent_id
        .as_deref()
        .filter(|pid| source_series_id.as_deref() != Some(*pid))
        .and_then(|pid| context.source_season_targets.get(pid).copied())
        .or_else(|| {
            source_series_id.as_ref().and_then(|sid| {
                context
                    .source_series_season_targets
                    .get(&(sid.clone(), season_number))
                    .copied()
            })
        });

    let season_id = if let Some(sid) = cached_season {
        sid
    } else if let Some(existing_season) =
        items::find_synthetic_season_by_number(&state.db, library_id, series_id, season_number)
            .await?
    {
        existing_season.id
    } else {
        let season_name = string_field(source_item, "SeasonName").unwrap_or_else(|| {
            season_number
                .map(|n| format!("Season {n}"))
                .unwrap_or_else(|| "Season Unknown".into())
        });
        let insert_season_path = if let Some(path) = season_folder_path.as_deref()
            && items::get_by_path_in_library(&state.db, library_id, path)
                .await?
                .is_none()
        {
            Some(path.to_owned())
        } else {
            None
        };
        let mut extra = json!({
            "SeriesName": series_name,
            "SeasonName": season_name,
        });
        if let Some(pid) = source_parent_id
            .as_deref()
            .filter(|pid| source_series_id.as_deref() != Some(*pid))
            && let Some(obj) = extra.as_object_mut()
        {
            obj.insert(
                "LinlangEmbyImport".into(),
                json!({ "ServerId": source_server_id, "ItemId": pid }),
            );
        }
        let row = items::MediaItemInsert {
            name: season_name.clone(),
            sort_name: Some(format!(
                "{:04}-{}",
                season_number.unwrap_or(-1),
                season_name.to_lowercase()
            )),
            item_type: "Season".into(),
            library_id,
            parent_id: Some(series_id),
            series_id: Some(series_id),
            index_number: season_number,
            path: insert_season_path,
            date_created: Utc::now(),
            is_folder: true,
            is_synthetic: true,
            media_sources: json!([]),
            media_streams: json!([]),
            provider_ids: json!({}),
            image_tags: json!({}),
            backdrop_image_tags: json!([]),
            people: json!([]),
            genres: json!([]),
            studios: json!([]),
            tags: json!([]),
            chapters: json!([]),
            external_urls: json!([]),
            remote_trailers: json!([]),
            locked_fields: json!([]),
            extra_data: extra,
            ..Default::default()
        };
        items::insert(&state.db, &row).await?
    };

    record_episode_hierarchy_context(source_item, Some(series_id), Some(season_id), context);
    Ok((series_id, season_id))
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn import_new_physical_item(
    state: &AppState,
    library_id: i64,
    source_item: &Value,
    target_path: &str,
    allowed_roots: &[PathBuf],
    mappings: &[PathMapping],
    source_server_id: &str,
    people_cache: &PersonImportCache,
    context: &mut LibraryImportContext,
) -> AppResult<(i64, i64)> {
    let target_fs_path = Path::new(target_path);
    let item_type = match string_field(source_item, "Type").as_deref() {
        Some("Movie") => "Movie",
        Some("Episode") => "Episode",
        _ => "Video",
    };
    let (parent_id, series_id, season_id) = if item_type == "Episode" {
        let (sid, season_id) = ensure_direct_episode_hierarchy(
            state,
            library_id,
            source_item,
            target_fs_path,
            allowed_roots,
            source_server_id,
            context,
        )
        .await?;
        (Some(season_id), Some(sid), Some(season_id))
    } else {
        (None, None, None)
    };

    let name = string_field(source_item, "Name")
        .or_else(|| {
            target_fs_path
                .file_stem()
                .and_then(|s| s.to_str())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "未命名媒体".into());
    let sort_name = string_field(source_item, "SortName").or_else(|| Some(name.to_lowercase()));
    let strm_target = resolve_strm_target_if_applicable(target_fs_path).await;
    let is_strm = emby_scanner::formats::is_strm_file(target_fs_path);
    let prepared = prepare_media_info(source_item, None, mappings);
    let chapters = extract_sanitized_chapters(source_item).unwrap_or_else(|| json!([]));
    let people = normalized_people(source_item, source_server_id, people_cache);
    let extra_data = build_item_extra_data(source_item, source_server_id);
    let (
        media_sources,
        media_streams,
        video_codec,
        audio_codec,
        width,
        height,
        average_frame_rate,
        container,
        size,
        run_time_ticks,
    ) = if let Some(info) = prepared {
        (
            info.sources,
            info.streams,
            info.video_codec,
            info.audio_codec,
            info.width,
            info.height,
            info.average_frame_rate,
            info.container.or_else(|| is_strm.then(|| "strm".into())),
            info.size,
            info.run_time_ticks
                .or_else(|| i64_field(source_item, "RunTimeTicks")),
        )
    } else {
        let fallback_container = if is_strm {
            Some("strm".into())
        } else {
            source_item
                .get("Container")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or_else(|| {
                    target_fs_path
                        .extension()
                        .and_then(|e| e.to_str())
                        .map(str::to_ascii_lowercase)
                })
        };
        let fallback_size = if is_strm {
            Some(0)
        } else {
            i64_field(source_item, "Size")
        };
        (
            json!([]),
            json!([]),
            None,
            None,
            i32_field(source_item, "Width"),
            i32_field(source_item, "Height"),
            None,
            fallback_container,
            fallback_size,
            i64_field(source_item, "RunTimeTicks"),
        )
    };

    let row = items::MediaItemInsert {
        name,
        original_title: string_field(source_item, "OriginalTitle"),
        sort_name,
        item_type: item_type.to_owned(),
        parent_id,
        series_id,
        season_id,
        index_number: i32_field(source_item, "IndexNumber"),
        parent_index_number: i32_field(source_item, "ParentIndexNumber"),
        production_year: i32_field(source_item, "ProductionYear"),
        community_rating: f32_field(source_item, "CommunityRating"),
        official_rating: string_field(source_item, "OfficialRating"),
        date_created: date_field(source_item, "DateCreated").unwrap_or_else(Utc::now),
        date_modified: Some(Utc::now()),
        premiere_date: date_field(source_item, "PremiereDate"),
        end_date: date_field(source_item, "EndDate"),
        run_time_ticks,
        is_folder: false,
        is_synthetic: false,
        path: Some(target_path.to_owned()),
        source_group: None,
        library_id,
        overview: string_field(source_item, "Overview"),
        tagline: extract_tagline(source_item),
        video_codec,
        audio_codec,
        width,
        height,
        average_frame_rate,
        container,
        size,
        media_sources,
        media_streams,
        provider_ids: source_item
            .get("ProviderIds")
            .filter(|v| v.is_object())
            .cloned()
            .unwrap_or_else(|| json!({})),
        image_tags: json!({}),
        backdrop_image_tags: json!([]),
        people,
        genres: source_item
            .get("Genres")
            .filter(|v| v.is_array())
            .cloned()
            .unwrap_or_else(|| json!([])),
        studios: source_item
            .get("Studios")
            .filter(|v| v.is_array())
            .cloned()
            .unwrap_or_else(|| json!([])),
        tags: source_item
            .get("Tags")
            .filter(|v| v.is_array())
            .cloned()
            .unwrap_or_else(|| json!([])),
        chapters,
        external_urls: source_item
            .get("ExternalUrls")
            .filter(|v| v.is_array())
            .cloned()
            .unwrap_or_else(|| json!([])),
        remote_trailers: source_item
            .get("RemoteTrailers")
            .filter(|v| v.is_array())
            .cloned()
            .unwrap_or_else(|| json!([])),
        locked_fields: source_item
            .get("LockedFields")
            .filter(|v| v.is_array())
            .cloned()
            .unwrap_or_else(|| json!([])),
        extra_data: Value::Object(extra_data),
        strm_target,
        ..Default::default()
    };
    items::insert_migrated_item(&state.db, &row).await
}

pub(super) async fn import_source_item(
    state: &AppState,
    source_item: &Value,
    target_id: i64,
    known_entity_id: Option<i64>,
    mappings: &[PathMapping],
    source_server_id: &str,
    people_cache: &PersonImportCache,
) -> AppResult<(i64, i64)> {
    let people = normalized_people(source_item, source_server_id, people_cache);
    let extra_data = build_item_extra_data(source_item, source_server_id);
    let update = MediaItemUpdate {
        name: string_field(source_item, "Name"),
        original_title: string_field(source_item, "OriginalTitle"),
        sort_name: string_field(source_item, "SortName"),
        overview: string_field(source_item, "Overview"),
        tagline: extract_tagline(source_item),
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
    let surviving_target_id = items::update_metadata(&state.db, target_id, &update).await?;

    if matches!(
        string_field(source_item, "Type").as_deref(),
        Some("Movie" | "Episode" | "Video")
    ) {
        import_media_info(state, source_item, surviving_target_id, mappings).await?;
    }
    if let Some(chapters) = extract_sanitized_chapters(source_item) {
        items::update_chapters(&state.db, surviving_target_id, &chapters).await?;
    }
    let entity_id = match known_entity_id {
        Some(entity_id)
            if surviving_target_id == target_id
                && source_item
                    .get("ProviderIds")
                    .and_then(Value::as_object)
                    .is_none_or(Map::is_empty) =>
        {
            entity_id
        }
        _ => items::entity_id_for_version(&state.db, surviving_target_id)
            .await?
            .ok_or_else(|| {
                AppError::NotFound(format!("Entity for item {surviving_target_id} not found"))
            })?,
    };
    Ok((surviving_target_id, entity_id))
}

pub(super) async fn import_media_info(
    state: &AppState,
    source_item: &Value,
    target_id: i64,
    mappings: &[PathMapping],
) -> AppResult<()> {
    let Some(info) = prepare_media_info(source_item, Some(target_id), mappings) else {
        tracing::debug!(
            item_id = %target_id,
            item_name = %string_field(source_item, "Name").unwrap_or_default(),
            "Skipping incomplete Emby media info"
        );
        return Ok(());
    };
    items::update_media_info(
        &state.db,
        target_id,
        &info.sources,
        &info.streams,
        info.video_codec.as_deref(),
        info.audio_codec.as_deref(),
        info.width,
        info.height,
        info.average_frame_rate,
        info.container.as_deref(),
        info.size,
        info.run_time_ticks,
    )
    .await
}

/// Emby can return a structurally non-empty `MediaSources` array before it has
/// probed the file. Persisting that placeholder prevents a later scan from
/// distinguishing it from real media information.
pub fn imported_media_info_is_incomplete(source_item: &Value, media_sources: &[Value]) -> bool {
    let maximum = |key: &str| {
        media_sources
            .iter()
            .filter_map(|source| i64_field(source, key))
            .chain(i64_field(source_item, key))
            .max()
            .unwrap_or(0)
    };
    let has_audio_or_video = media_sources
        .iter()
        .filter_map(|source| source.get("MediaStreams"))
        .chain(source_item.get("MediaStreams"))
        .any(streams_have_audio_or_video);
    maximum("Size") <= 0 || maximum("Bitrate") <= 0 || !has_audio_or_video
}

pub fn streams_have_audio_or_video(streams: &Value) -> bool {
    streams.as_array().into_iter().flatten().any(|stream| {
        string_field(stream, "Type")
            .is_some_and(|kind| matches!(kind.to_ascii_lowercase().as_str(), "video" | "audio"))
    })
}

pub fn remap_media_stream_paths(streams: &mut Value, mappings: &[PathMapping]) {
    for stream in streams.as_array_mut().into_iter().flatten() {
        let Some(stream) = stream.as_object_mut() else {
            continue;
        };
        if let Some(path) = stream.get("Path").and_then(Value::as_str) {
            stream.insert("Path".into(), json!(remap_path(path, mappings)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_normalizes_explicit_null_settings_to_objects() {
        let library = source_library(&json!({"Id": "library", "LibraryOptions": null})).unwrap();
        let user = source_user(&json!({
            "Id": "user",
            "Name": "Example",
            "Policy": null,
            "Configuration": null
        }))
        .unwrap();
        assert_eq!(library.library_options, json!({}));
        assert_eq!(user.policy, json!({}));
        assert_eq!(user.configuration, json!({}));
    }
}
