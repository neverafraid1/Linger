use std::{ffi::OsString, path::PathBuf};

use emby_core::library_options::default_library_options;
use emby_db::repo::items::MigrationSeasonTarget;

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
        if library.is_virtual() {
            return false;
        }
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
        if library.is_virtual() {
            continue;
        }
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
    pub(super) item_type: String,
    pub(super) series_id: Option<i64>,
    pub(super) season_id: Option<i64>,
}

struct EpisodeSeason {
    source_series_id: Option<String>,
    explicit_parent_id: Option<String>,
    number: Option<i32>,
}

impl EpisodeSeason {
    fn resolve(item: &Value, context: &LibraryImportContext) -> Self {
        let parent_id = string_field(item, "ParentId");
        let parent = parent_id
            .as_deref()
            .and_then(|id| context.prefetched_season(id));
        let source_series_id =
            string_field(item, "SeriesId").or_else(|| string_field(parent?, "SeriesId"));
        let explicit_parent_id = parent_id.filter(|id| Some(id) != source_series_id.as_ref());
        let number =
            i32_field(item, "ParentIndexNumber").or_else(|| i32_field(parent?, "IndexNumber"));
        Self {
            source_series_id,
            explicit_parent_id,
            number,
        }
    }

    fn record_series(&self, series_id: i64, context: &mut LibraryImportContext) {
        if let Some(id) = &self.source_series_id {
            context.source_series_targets.insert(id.clone(), series_id);
        }
    }

    fn is_implicit_unnumbered(&self) -> bool {
        self.number.is_none() && self.explicit_parent_id.is_none()
    }

    fn prefetched<'c>(&self, context: &'c LibraryImportContext) -> Option<&'c Value> {
        if let Some(id) = &self.explicit_parent_id {
            return context.prefetched_season(id);
        }
        let key = (self.source_series_id.clone()?, Some(self.number?));
        let position = context.source_series_season_items.get(&key)?;
        context.prefetched_hierarchy_items.get(*position)
    }

    fn cached_target(
        &self,
        series_id: i64,
        context: &LibraryImportContext,
    ) -> Option<MigrationSeasonTarget> {
        // A coordinate hit cannot rule out an exact server-scoped match in
        // the database, especially when a number has just become available.
        if let Some(parent_id) = &self.explicit_parent_id {
            return context.source_season_targets.get(parent_id).copied();
        }
        let id = if self.is_implicit_unnumbered() {
            context.implicit_season_targets.get(&series_id)?
        } else {
            context
                .source_series_season_targets
                .get(&(self.source_series_id.clone()?, self.number?))?
        };
        Some(MigrationSeasonTarget {
            id: *id,
            index_number: self.number,
        })
    }

    fn record_direct_target(
        &self,
        series_id: i64,
        target: MigrationSeasonTarget,
        context: &mut LibraryImportContext,
    ) {
        self.record_series(series_id, context);
        if self.is_implicit_unnumbered() {
            context.implicit_season_targets.insert(series_id, target.id);
        } else {
            self.record_source_target(target, context);
        }
    }

    fn record_source_target(
        &self,
        target: MigrationSeasonTarget,
        context: &mut LibraryImportContext,
    ) {
        if let Some(parent_id) = &self.explicit_parent_id {
            context
                .explicit_season_owners
                .insert(target.id, parent_id.clone());
            context
                .source_season_targets
                .insert(parent_id.clone(), target);
        }
        if let (Some(series), Some(number)) = (&self.source_series_id, self.number) {
            context
                .source_series_season_targets
                .insert((series.to_owned(), number), target.id);
        }
    }
}

pub(super) async fn record_episode_hierarchy_context(
    pool: &emby_db::PgPool,
    library_id: i64,
    source_server_id: &str,
    source_item: &Value,
    existing: &ExistingPhysicalTarget,
    context: &mut LibraryImportContext,
) -> AppResult<Option<i32>> {
    let Some(series_id) = existing.series_id else {
        return Ok(None);
    };
    let season = EpisodeSeason::resolve(source_item, context);
    season.record_series(series_id, context);
    let Some(id) = existing.season_id else {
        return Ok(None);
    };
    // A path match says nothing about the eligibility of an implicit season.
    // Leave that choice to the first new episode and the ordered SQL lookup.
    if season.is_implicit_unnumbered() {
        return Ok(None);
    }
    let Some(target) = match_direct_season(
        pool,
        library_id,
        series_id,
        source_server_id,
        &season,
        context,
        Some(id),
    )
    .await?
    else {
        return Ok(None);
    };
    season.record_source_target(target, context);
    Ok(target.index_number)
}

pub fn hierarchy_target(source_item: &Value, context: &LibraryImportContext) -> Option<i64> {
    let id = string_field(source_item, "Id")?;
    match string_field(source_item, "Type").as_deref() {
        Some("Series") => context.source_series_targets.get(&id).copied(),
        Some("Season") => context
            .source_season_targets
            .get(&id)
            .map(|target| target.id)
            .or_else(|| {
                let number = i32_field(source_item, "IndexNumber")?;
                let source_series_id = string_field(source_item, "SeriesId")?;
                context
                    .source_series_season_targets
                    .get(&(source_series_id, number))
                    .copied()
                    .filter(|target| {
                        context
                            .explicit_season_owners
                            .get(target)
                            .is_none_or(|owner| owner == &id)
                    })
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

fn media_info_for_insert(
    source_item: &Value,
    target_path: &Path,
    mappings: &[PathMapping],
) -> PreparedMediaInfo {
    let is_strm = emby_scanner::formats::is_strm_file(target_path);
    if let Some(mut info) = prepare_media_info(source_item, None, mappings) {
        if is_strm && info.container.is_none() {
            info.container = Some("strm".into());
        }
        return info;
    }

    // Only new items need placeholder media info when the source is incomplete.
    let container = if is_strm {
        Some("strm".into())
    } else {
        source_item
            .get("Container")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| {
                target_path
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(str::to_ascii_lowercase)
            })
    };
    PreparedMediaInfo {
        sources: json!([]),
        streams: json!([]),
        video_codec: None,
        audio_codec: None,
        width: i32_field(source_item, "Width"),
        height: i32_field(source_item, "Height"),
        average_frame_rate: None,
        container,
        size: if is_strm {
            Some(0)
        } else {
            i64_field(source_item, "Size")
        },
        run_time_ticks: i64_field(source_item, "RunTimeTicks"),
    }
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

fn build_migrated_metadata(
    source_item: &Value,
    source_server_id: &str,
    name: String,
) -> items::MediaItemInsert {
    let array_field_or_empty = |key: &str| {
        source_item
            .get(key)
            .filter(|value| value.is_array())
            .cloned()
            .unwrap_or_else(|| json!([]))
    };
    items::MediaItemInsert {
        sort_name: string_field(source_item, "SortName").or_else(|| Some(name.to_lowercase())),
        name,
        original_title: string_field(source_item, "OriginalTitle"),
        production_year: i32_field(source_item, "ProductionYear"),
        community_rating: f32_field(source_item, "CommunityRating"),
        official_rating: string_field(source_item, "OfficialRating"),
        date_created: date_field(source_item, "DateCreated").unwrap_or_else(Utc::now),
        date_modified: Some(Utc::now()),
        premiere_date: date_field(source_item, "PremiereDate"),
        end_date: date_field(source_item, "EndDate"),
        overview: string_field(source_item, "Overview"),
        tagline: extract_tagline(source_item),
        provider_ids: source_item
            .get("ProviderIds")
            .filter(|v| v.is_object())
            .cloned()
            .unwrap_or_else(|| json!({})),
        genres: array_field_or_empty("Genres"),
        studios: array_field_or_empty("Studios"),
        tags: array_field_or_empty("Tags"),
        external_urls: array_field_or_empty("ExternalUrls"),
        remote_trailers: array_field_or_empty("RemoteTrailers"),
        locked_fields: array_field_or_empty("LockedFields"),
        extra_data: Value::Object(build_item_extra_data(source_item, source_server_id)),
        ..items::MediaItemInsert::empty_json_defaults()
    }
}

fn build_prefetched_hierarchy_insert(
    library_id: i64,
    source_item: &Value,
    source_server_id: &str,
    path: Option<String>,
    series_id: Option<i64>,
    season_number: Option<i32>,
    fallback_name: &str,
) -> items::MediaItemInsert {
    let name = string_field(source_item, "Name").unwrap_or_else(|| fallback_name.to_owned());
    let item_type = if series_id.is_some() {
        "Season"
    } else {
        "Series"
    };
    items::MediaItemInsert {
        library_id,
        item_type: item_type.into(),
        is_folder: true,
        is_synthetic: true,
        parent_id: series_id,
        series_id,
        index_number: i32_field(source_item, "IndexNumber").or(season_number),
        path,
        run_time_ticks: i64_field(source_item, "RunTimeTicks"),
        ..build_migrated_metadata(source_item, source_server_id, name)
    }
}

fn synthetic_folder_defaults(library_id: i64) -> items::MediaItemInsert {
    items::MediaItemInsert {
        library_id,
        date_created: Utc::now(),
        is_folder: true,
        is_synthetic: true,
        ..items::MediaItemInsert::empty_json_defaults()
    }
}

async fn match_direct_series(
    state: &AppState,
    library_id: i64,
    source_server_id: &str,
    source_series_id: Option<&str>,
    insert_path: &mut Option<String>,
    context: &LibraryImportContext,
) -> AppResult<Option<i64>> {
    if let Some(id) = source_series_id {
        if let Some(&target) = context.source_series_targets.get(id) {
            return Ok(Some(target));
        }
        let candidates =
            items::version_candidates_by_emby_import(&state.db, source_server_id, &[id.to_owned()])
                .await?;
        if let Some(existing) = candidates.get(id).and_then(|list| {
            list.iter()
                .find(|c| c.library_id == library_id && c.media_type == "Series")
        }) {
            return Ok(Some(existing.version_id));
        }
    }
    let Some(path) = insert_path.as_deref() else {
        return Ok(None);
    };
    if let Some(existing) =
        items::find_synthetic_series_by_path(&state.db, library_id, path).await?
    {
        let marker = existing
            .extra_data
            .get("LinlangEmbyImport")
            .and_then(|m| m.get("ItemId"))
            .and_then(Value::as_str);
        if marker.is_none() || marker == source_series_id {
            return Ok(Some(existing.id));
        }
        *insert_path = None;
    } else if items::get_by_path_in_library(&state.db, library_id, path)
        .await?
        .is_some()
    {
        *insert_path = None;
    }
    Ok(None)
}

async fn match_direct_season(
    pool: &emby_db::PgPool,
    library_id: i64,
    series_id: i64,
    source_server_id: &str,
    season: &EpisodeSeason,
    context: &LibraryImportContext,
    existing_parent: Option<i64>,
) -> AppResult<Option<MigrationSeasonTarget>> {
    let target = match season.cached_target(series_id, context) {
        Some(target) => Some(target),
        None => {
            MigrationSeasonTarget::find_for_import(
                pool,
                library_id,
                series_id,
                source_server_id,
                season.explicit_parent_id.as_deref(),
                season.number,
            )
            .await?
        }
    };
    // Validate the existing path's parent before writing any new number.
    let target = target.filter(|target| existing_parent.is_none_or(|id| id == target.id));
    match (target, season.number) {
        (Some(target), Some(number)) if target.index_number.is_none() => target
            .supply_number(pool, series_id, number)
            .await
            .map(Some),
        _ => Ok(target),
    }
}

/// The job owns the pending parent IDs so cancellation can finish cleanup
/// even if shutdown drops the physical write future.
#[derive(Default)]
pub(super) struct PendingHierarchy {
    library_id: i64,
    created_series_id: Option<i64>,
    created_season_id: Option<i64>,
}

impl PendingHierarchy {
    async fn insert_folder(
        &mut self,
        pool: &emby_db::PgPool,
        row: &items::MediaItemInsert,
    ) -> AppResult<i64> {
        let write = row.insert_migrated_with_status(pool).await?;
        self.library_id = row.library_id;
        let created = write.created.then_some(write.version_id);
        match row.item_type.as_str() {
            "Series" => self.created_series_id = created,
            "Season" => self.created_season_id = created,
            _ => unreachable!("only synthetic TV folders are pending"),
        }
        Ok(write.version_id)
    }

    pub(super) async fn cleanup(&mut self, pool: &emby_db::PgPool) {
        let library_id = self.library_id;
        for (kind, id) in [
            ("Season", self.created_season_id),
            ("Series", self.created_series_id),
        ] {
            let Some(id) = id else { continue };
            if let Err(error) =
                items::delete_orphaned_synthetic_tv_containers(pool, library_id, kind, Some(&[id]))
                    .await
            {
                tracing::warn!(library_id, kind, id, %error, "Cannot remove empty import folder");
            }
        }
        *self = Self::default();
    }
}

struct EpisodeHierarchy {
    season: EpisodeSeason,
    series_id: i64,
    target: MigrationSeasonTarget,
}

#[allow(clippy::too_many_arguments)]
async fn ensure_direct_episode_hierarchy(
    state: &AppState,
    library_id: i64,
    source_item: &Value,
    target_path: &Path,
    allowed_roots: &[PathBuf],
    source_server_id: &str,
    context: &LibraryImportContext,
    pending: &mut PendingHierarchy,
) -> AppResult<EpisodeHierarchy> {
    let season = EpisodeSeason::resolve(source_item, context);
    let source_series_id = season.source_series_id.as_deref();
    let (mut series_folder_path, season_folder_path) =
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

    let matched_series = match_direct_series(
        state,
        library_id,
        source_server_id,
        source_series_id,
        &mut series_folder_path,
        context,
    )
    .await?;
    let series_id = if let Some(id) = matched_series {
        id
    } else {
        let prefetched = source_series_id.and_then(|id| context.prefetched_series(id));
        let row = if let Some(series) = prefetched {
            build_prefetched_hierarchy_insert(
                library_id,
                series,
                source_server_id,
                series_folder_path,
                None,
                None,
                &series_name,
            )
        } else {
            let mut extra = Map::new();
            if let Some(src_sid) = source_series_id {
                extra.insert(
                    "LinlangEmbyImport".into(),
                    json!({ "ServerId": source_server_id, "ItemId": src_sid }),
                );
            }
            items::MediaItemInsert {
                name: series_name.clone(),
                sort_name: Some(series_name.to_lowercase()),
                item_type: "Series".into(),
                path: series_folder_path,
                extra_data: Value::Object(extra),
                ..synthetic_folder_defaults(library_id)
            }
        };
        pending.insert_folder(&state.db, &row).await?
    };

    let existing = match_direct_season(
        &state.db,
        library_id,
        series_id,
        source_server_id,
        &season,
        context,
        None,
    )
    .await?;
    let target = if let Some(target) = existing {
        target
    } else {
        let season_number = season.number;
        let season_name = string_field(source_item, "SeasonName").unwrap_or_else(|| {
            season_number
                .map(|n| format!("Season {n}"))
                .unwrap_or_else(|| "Season Unknown".into())
        });
        // The implicit (series, None) placeholder must leave a shared folder
        // available for the prefetched season even when it arrives first.
        let reserve_for_explicit = season.is_implicit_unnumbered()
            && source_series_id.is_some_and(|series| {
                context
                    .source_series_season_items
                    .contains_key(&(series.to_owned(), None))
            });
        let insert_season_path = if let Some(path) = season_folder_path.as_deref()
            && !reserve_for_explicit
            && items::get_by_path_in_library(&state.db, library_id, path)
                .await?
                .is_none()
        {
            Some(path.to_owned())
        } else {
            None
        };
        let row = if let Some(prefetched) = season.prefetched(context) {
            build_prefetched_hierarchy_insert(
                library_id,
                prefetched,
                source_server_id,
                insert_season_path,
                Some(series_id),
                season_number,
                &season_name,
            )
        } else {
            let mut extra = json!({
                "SeriesName": series_name,
                "SeasonName": season_name,
            });
            if let Some(pid) = &season.explicit_parent_id {
                extra["LinlangEmbyImport"] = json!({ "ServerId": source_server_id, "ItemId": pid });
            }
            items::MediaItemInsert {
                sort_name: Some(format!(
                    "{:04}-{}",
                    season_number.unwrap_or(-1),
                    season_name.to_lowercase()
                )),
                name: season_name,
                item_type: "Season".into(),
                parent_id: Some(series_id),
                series_id: Some(series_id),
                index_number: season_number,
                path: insert_season_path,
                extra_data: extra,
                ..synthetic_folder_defaults(library_id)
            }
        };
        MigrationSeasonTarget {
            id: pending.insert_folder(&state.db, &row).await?,
            index_number: season_number,
        }
    };

    Ok(EpisodeHierarchy {
        season,
        series_id,
        target,
    })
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
    pending: &mut PendingHierarchy,
) -> AppResult<(ExistingPhysicalTarget, items::MigrationWrite)> {
    let target_fs_path = Path::new(target_path);
    let item_type = match string_field(source_item, "Type").as_deref() {
        Some("Movie") => "Movie",
        Some("Episode") => "Episode",
        _ => "Video",
    };
    let name = string_field(source_item, "Name")
        .or_else(|| {
            target_fs_path
                .file_stem()
                .and_then(|s| s.to_str())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "未命名媒体".into());
    let strm_target = resolve_strm_target_if_applicable(target_fs_path).await;
    let media = media_info_for_insert(source_item, target_fs_path, mappings);
    let chapters = extract_sanitized_chapters(source_item).unwrap_or_else(|| json!([]));
    let people = normalized_people(source_item, source_server_id, people_cache);
    let mut row = items::MediaItemInsert {
        library_id,
        item_type: item_type.to_owned(),
        index_number: i32_field(source_item, "IndexNumber"),
        parent_index_number: i32_field(source_item, "ParentIndexNumber"),
        run_time_ticks: media.run_time_ticks,
        path: Some(target_path.to_owned()),
        video_codec: media.video_codec,
        audio_codec: media.audio_codec,
        width: media.width,
        height: media.height,
        average_frame_rate: media.average_frame_rate,
        container: media.container,
        size: media.size,
        media_sources: media.sources,
        media_streams: media.streams,
        people,
        chapters,
        strm_target,
        ..build_migrated_metadata(source_item, source_server_id, name)
    };
    let hierarchy = if item_type == "Episode" {
        let hierarchy = ensure_direct_episode_hierarchy(
            state,
            library_id,
            source_item,
            target_fs_path,
            allowed_roots,
            source_server_id,
            context,
            pending,
        )
        .await?;
        row.series_id = Some(hierarchy.series_id);
        row.season_id = Some(hierarchy.target.id);
        row.parent_id = row.season_id;
        row.parent_index_number = hierarchy.target.index_number;
        Some(hierarchy)
    } else {
        None
    };

    let write = row.insert_migrated_with_status(&state.db).await?;
    *pending = PendingHierarchy::default();
    // Only a committed child makes either container eligible for finalization.
    if let Some(parent) = hierarchy {
        parent
            .season
            .record_direct_target(parent.series_id, parent.target, context);
    }
    let target = ExistingPhysicalTarget {
        id: write.version_id,
        item_type: row.item_type,
        series_id: row.series_id,
        season_id: row.season_id,
    };
    Ok((target, write))
}

pub(super) struct MetadataTarget {
    pub(super) id: i64,
    pub(super) hierarchy: bool,
    pub(super) season_number: Option<i32>,
}

pub(super) async fn import_source_item(
    state: &AppState,
    source_item: &Value,
    target: MetadataTarget,
    mappings: &[PathMapping],
    source_server_id: &str,
    people_cache: &PersonImportCache,
) -> AppResult<items::MigrationWrite> {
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
        parent_index_number: i32_field(source_item, "ParentIndexNumber").or(target.season_number),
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
    let write = update
        .apply_migration(&state.db, target.id, target.hierarchy)
        .await?;
    if write.preserved_locked_target && target.hierarchy {
        return Ok(write);
    }
    let surviving_target_id = write.version_id;

    if matches!(
        string_field(source_item, "Type").as_deref(),
        Some("Movie" | "Episode" | "Video")
    ) {
        import_media_info(state, source_item, surviving_target_id, mappings).await?;
    }
    if let Some(chapters) = extract_sanitized_chapters(source_item) {
        items::update_chapters(&state.db, surviving_target_id, &chapters).await?;
    }
    Ok(write)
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

    fn season_target(id: i64, index_number: Option<i32>) -> MigrationSeasonTarget {
        MigrationSeasonTarget { id, index_number }
    }

    #[test]
    fn episode_targets_use_prefetched_season_numbers_before_cached_coordinates() {
        let mut context = LibraryImportContext::default();
        context.implicit_season_targets.insert(10, 99);
        for n in [1, 2] {
            let id = format!("season-{n}");
            let season = json!({"Type": "Season", "Id": id, "SeriesId": "s", "IndexNumber": n});
            context.record_prefetched_hierarchy_item(season.clone());
            let episode = json!({"SeriesId": "s", "ParentId": id});
            let resolved = EpisodeSeason::resolve(&episode, &context);
            assert_eq!(resolved.number, Some(n));
            assert_eq!(resolved.prefetched(&context), Some(&season));
            assert_eq!(resolved.cached_target(10, &context), None);

            let target = season_target(i64::from(n) + 10, Some(n));
            resolved.record_direct_target(10, target, &mut context);
            let by_number = json!({"SeriesId": "s", "ParentId": "s", "ParentIndexNumber": n});
            let resolved = EpisodeSeason::resolve(&by_number, &context);
            assert_eq!(resolved.cached_target(10, &context), Some(target));
            assert_eq!(resolved.prefetched(&context), Some(&season));
        }
        assert_eq!(context.implicit_season_targets[&10], 99);
    }

    #[test]
    fn explicit_unnumbered_seasons_share_neither_metadata_nor_targets() {
        let mut context = LibraryImportContext::default();
        for id in ["a", "b"] {
            context.record_prefetched_hierarchy_item(json!({
                "Type": "Season", "Id": id, "SeriesId": "s"
            }));
        }
        for (id, target) in [("a", 11), ("b", 12)] {
            let episode = json!({"SeriesId": "s", "ParentId": id});
            let resolved = EpisodeSeason::resolve(&episode, &context);
            assert_eq!(resolved.number, None);
            assert_eq!(resolved.prefetched(&context), context.prefetched_season(id));
            assert_eq!(resolved.cached_target(10, &context), None);
            let target = season_target(target, None);
            resolved.record_direct_target(10, target, &mut context);
            assert_eq!(resolved.cached_target(10, &context), Some(target));
        }
        assert!(context.source_series_season_targets.is_empty());
        assert!(context.implicit_season_targets.is_empty());
        let missing = EpisodeSeason::resolve(&json!({"ParentId": "missing"}), &context);
        assert_eq!(missing.prefetched(&context), None);
        assert_eq!(missing.cached_target(10, &context), None);
    }

    #[test]
    fn mixed_unnumbered_parents_keep_separate_cache_entries_in_both_orders() {
        let season = json!({"Type": "Season", "Id": "season-u", "SeriesId": "s"});
        let implicit = json!({"SeriesId": "s", "ParentId": "s"});
        let explicit = json!({"SeriesId": "s", "ParentId": "season-u"});
        for order in [[&implicit, &explicit], [&explicit, &implicit]] {
            let mut context = LibraryImportContext::default();
            context.record_prefetched_hierarchy_item(season.clone());
            for episode in order {
                let resolved = EpisodeSeason::resolve(episode, &context);
                assert_eq!(resolved.number, None);
                assert_eq!(resolved.cached_target(10, &context), None);
                let target = if episode == &explicit {
                    assert_eq!(resolved.prefetched(&context), Some(&season));
                    assert_eq!(hierarchy_target(&season, &context), None);
                    12
                } else {
                    assert_eq!(resolved.prefetched(&context), None);
                    11
                };
                resolved.record_direct_target(10, season_target(target, None), &mut context);
            }
            let cached =
                |episode| EpisodeSeason::resolve(episode, &context).cached_target(10, &context);
            assert_eq!(cached(&implicit), Some(season_target(11, None)));
            assert_eq!(cached(&explicit), Some(season_target(12, None)));
            assert_eq!(hierarchy_target(&season, &context), Some(12));
        }
    }

    #[test]
    fn explicit_parent_retains_the_matched_season_number_for_later_episodes() {
        let mut context = LibraryImportContext::default();
        let season = json!({"Type": "Season", "Id": "volume", "SeriesId": "s"});
        context.record_prefetched_hierarchy_item(season.clone());
        let episode = json!({"SeriesId": "s", "ParentId": "volume"});
        let resolved = EpisodeSeason::resolve(&episode, &context);
        assert_eq!(resolved.number, None);
        let matched = season_target(12, Some(0));
        resolved.record_direct_target(10, matched, &mut context);
        assert_eq!(hierarchy_target(&season, &context), Some(12));
        let later = EpisodeSeason::resolve(&episode, &context);
        assert_eq!(later.cached_target(10, &context), Some(matched));
        let numbered =
            EpisodeSeason::resolve(&json!({"SeriesId": "s", "ParentIndexNumber": 0}), &context);
        assert_eq!(numbered.cached_target(10, &context), None);
        assert!(context.implicit_season_targets.is_empty());
    }

    #[test]
    fn explicit_season_owns_the_episode_number_in_both_hierarchy_orders() {
        let a = json!({"Type": "Season", "Id": "a", "SeriesId": "s"});
        let b = json!({"Type": "Season", "Id": "b", "SeriesId": "s", "IndexNumber": 7});
        let episode = json!({"SeriesId": "s", "ParentId": "a", "ParentIndexNumber": 7});
        for order in [[&a, &b], [&b, &a]] {
            let mut context = LibraryImportContext::default();
            for item in order {
                context.record_prefetched_hierarchy_item(item.clone());
            }
            let parent = EpisodeSeason::resolve(&episode, &context);
            assert_eq!(parent.prefetched(&context), Some(&a));
            parent.record_direct_target(10, season_target(12, Some(7)), &mut context);
            for item in order {
                let expected = (item == &a).then_some(12);
                assert_eq!(hierarchy_target(item, &context), expected);
            }
        }
    }

    #[tokio::test]
    async fn parent_season_supplies_series_for_new_and_existing_episodes() -> AppResult<()> {
        let mut context = LibraryImportContext::default();
        let series = json!({"Type": "Series", "Id": "s"});
        let season = json!({"Type": "Season", "Id": "a", "SeriesId": "s", "IndexNumber": 7});
        context.record_prefetched_hierarchy_item(series.clone());
        context.record_prefetched_hierarchy_item(season.clone());
        let episode = json!({"ParentId": "a"});
        let parent = EpisodeSeason::resolve(&episode, &context);
        assert_eq!(parent.source_series_id.as_deref(), Some("s"));
        assert_eq!(parent.number, Some(7));
        parent.record_direct_target(10, season_target(12, Some(7)), &mut context);
        assert_eq!(hierarchy_target(&series, &context), Some(10));
        assert_eq!(hierarchy_target(&season, &context), Some(12));

        context.source_series_targets.clear();
        let pool = emby_db::PgPool::connect_lazy("postgres://localhost:1/unused")?;
        pool.close().await;
        let existing = ExistingPhysicalTarget {
            id: 1,
            item_type: "Episode".into(),
            series_id: Some(10),
            season_id: Some(12),
        };
        let number =
            record_episode_hierarchy_context(&pool, 1, "server", &episode, &existing, &mut context)
                .await?;
        assert_eq!(number, Some(7));
        assert_eq!(hierarchy_target(&series, &context), Some(10));
        Ok(())
    }

    #[test]
    fn recovered_season_number_does_not_target_an_unrelated_prefetched_season() {
        let mut context = LibraryImportContext::default();
        let season_a = json!({"Type": "Season", "Id": "src-season-a", "SeriesId": "s"});
        let season_b = json!({
            "Type": "Season", "Id": "src-season-b", "SeriesId": "s", "IndexNumber": 7
        });
        context.record_prefetched_hierarchy_item(season_a.clone());
        context.record_prefetched_hierarchy_item(season_b.clone());

        let existing = json!({"Id": "ep-1", "SeriesId": "s", "ParentId": "src-season-a"});
        let resolved = EpisodeSeason::resolve(&existing, &context);
        assert_eq!(resolved.number, None);
        let target = season_target(12, Some(7));
        resolved.record_source_target(target, &mut context);

        let episode = json!({"Id": "ep-2", "SeriesId": "s", "ParentId": "src-season-a"});
        let later = EpisodeSeason::resolve(&episode, &context);
        assert_eq!(later.cached_target(10, &context), Some(target));
        assert_eq!(hierarchy_target(&season_a, &context), Some(target.id));
        assert_eq!(hierarchy_target(&season_b, &context), None);
    }

    #[tokio::test]
    async fn existing_paths_cannot_seed_or_replace_implicit_seasons() -> AppResult<()> {
        let pool = emby_db::PgPool::connect_lazy("postgres://localhost:1/unused")?;
        pool.close().await;
        let existing = ExistingPhysicalTarget {
            id: 1,
            item_type: "Episode".into(),
            series_id: Some(10),
            season_id: Some(11),
        };
        for item in [
            json!({"SeriesId": "s"}),
            json!({"SeriesId": "s", "ParentId": "s"}),
        ] {
            let mut context = LibraryImportContext::default();
            let implicit = EpisodeSeason::resolve(&item, &context);
            let number = record_episode_hierarchy_context(
                &pool,
                1,
                "server",
                &item,
                &existing,
                &mut context,
            )
            .await?;
            assert_eq!(number, None);
            assert_eq!(context.source_series_targets["s"], 10);
            assert_eq!(implicit.cached_target(10, &context), None);
            let eligible = season_target(12, None);
            implicit.record_direct_target(10, eligible, &mut context);
            let number = record_episode_hierarchy_context(
                &pool,
                1,
                "server",
                &item,
                &existing,
                &mut context,
            )
            .await?;
            assert_eq!(number, None);
            assert_eq!(implicit.cached_target(10, &context), Some(eligible));
            assert_eq!(implicit.cached_target(20, &context), None);
            assert!(context.source_season_targets.is_empty());
            assert!(context.source_series_season_targets.is_empty());
        }
        Ok(())
    }

    #[test]
    fn prefetched_series_insert_has_provider_identity_and_core_metadata_before_people() {
        let source = json!({
            "Id": "series", "Type": "Series", "Name": "Series A",
            "ProviderIds": {"Tmdb": "123"}, "OriginalTitle": "Original", "SortName": "A",
            "ProductionYear": 2022, "CommunityRating": 8.5, "OfficialRating": "TV-14",
            "DateCreated": "2022-01-01T00:00:00Z", "PremiereDate": "2022-02-01T00:00:00Z",
            "EndDate": "2023-01-01T00:00:00Z", "Overview": "Overview", "Taglines": ["First"],
            "Genres": ["Drama"], "Studios": [{"Name": "Studio"}], "Tags": ["Tag"],
            "ExternalUrls": [{"Url": "link"}], "RemoteTrailers": [{"Url": "trailer"}],
            "LockedFields": ["Name"], "Status": "Ended", "People": [{"Id": "actor"}]
        });
        let row = build_prefetched_hierarchy_insert(
            7,
            &source,
            "server",
            Some("/tv/A".into()),
            None,
            None,
            "Fallback",
        );
        assert!(row.is_synthetic && row.is_folder);
        assert_eq!(row.library_id, 7);
        assert_eq!(row.path.as_deref(), Some("/tv/A"));
        assert_eq!(
            (row.parent_id, row.series_id, row.index_number),
            (None, None, None)
        );
        assert_eq!(row.item_type, "Series");
        assert_eq!(row.name, "Series A");
        assert_eq!(row.original_title.as_deref(), Some("Original"));
        assert_eq!(row.sort_name.as_deref(), Some("A"));
        assert_eq!(row.production_year, Some(2022));
        assert_eq!(row.community_rating, Some(8.5));
        assert_eq!(row.official_rating.as_deref(), Some("TV-14"));
        assert_eq!(Some(row.date_created), date_field(&source, "DateCreated"));
        assert_eq!(row.premiere_date, date_field(&source, "PremiereDate"));
        assert_eq!(row.end_date, date_field(&source, "EndDate"));
        assert_eq!(row.overview.as_deref(), Some("Overview"));
        assert_eq!(row.tagline.as_deref(), Some("First"));
        assert_eq!(row.provider_ids, source["ProviderIds"]);
        assert_eq!(row.genres, source["Genres"]);
        assert_eq!(row.studios, source["Studios"]);
        assert_eq!(row.tags, source["Tags"]);
        assert_eq!(row.external_urls, source["ExternalUrls"]);
        assert_eq!(row.remote_trailers, source["RemoteTrailers"]);
        assert_eq!(row.locked_fields, source["LockedFields"]);
        assert_eq!(row.people, json!([]));
        assert_eq!(row.extra_data["Status"], "Ended");
        assert_eq!(
            row.extra_data["LinlangEmbyImport"],
            json!({"ServerId": "server", "ItemId": "series"})
        );
    }

    #[test]
    fn prefetched_season_uses_surviving_parent_and_safe_defaults() {
        let source = json!({
            "Id": "season", "Type": "Season", "SeriesId": "series", "IndexNumber": 0,
            "ProviderIds": null, "Genres": "invalid"
        });
        let row = build_prefetched_hierarchy_insert(
            7,
            &source,
            "server",
            None,
            Some(19),
            None,
            "Specials",
        );
        assert!(row.is_synthetic && row.is_folder);
        assert_eq!(row.item_type, "Season");
        assert_eq!(row.name, "Specials");
        assert_eq!((row.parent_id, row.series_id), (Some(19), Some(19)));
        assert_eq!(row.index_number, Some(0));
        assert_eq!(row.provider_ids, json!({}));
        assert_eq!(row.genres, json!([]));
        assert_eq!(row.extra_data["LinlangEmbyImport"]["ItemId"], "season");
    }

    #[test]
    fn incomplete_media_uses_fallbacks_only_for_inserts() {
        let mut item = json!({"Size": 42, "RunTimeTicks": 1000, "Width": 640});
        assert!(prepare_media_info(&item, Some(1), &[]).is_none());

        let file = media_info_for_insert(&item, Path::new("video.MKV"), &[]);
        assert_eq!(file.container.as_deref(), Some("mkv"));
        assert_eq!(file.size, Some(42));
        assert_eq!(file.run_time_ticks, Some(1000));
        assert_eq!(file.width, Some(640));
        assert_eq!(file.sources, json!([]));
        assert_eq!(file.streams, json!([]));

        item["Container"] = json!("mp4");
        let path = Path::new("video.strm");
        let placeholder = media_info_for_insert(&item, path, &[]);
        assert_eq!(placeholder.container.as_deref(), Some("strm"));
        assert_eq!(placeholder.size, Some(0));

        item["Bitrate"] = json!(2000);
        item["MediaStreams"] = json!([{"Type": "Video"}]);
        let probed = media_info_for_insert(&item, path, &[]);
        assert_eq!(probed.container.as_deref(), Some("mp4"));
        assert_eq!(probed.size, Some(42));
    }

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
