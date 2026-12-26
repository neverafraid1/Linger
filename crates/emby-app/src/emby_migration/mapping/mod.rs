use std::{ffi::OsString, path::PathBuf};

use emby_core::library_options::default_library_options;
use emby_db::repo::items::MigrationSeasonTarget;

use super::*;
use crate::library_helpers::{options_with_path_infos, stored_path_info, updated_library_options};

mod hierarchy;
mod media_info;
mod metadata;

pub(super) use hierarchy::*;
pub(super) use media_info::*;
pub(super) use metadata::*;

/// Caches `read_dir` file listings per parent folder so direct Emby migration
/// can verify physical file presence in O(folders) instead of O(files) over
/// network/FUSE mounts such as CloudDrive2.
#[derive(Default)]
pub struct DirectoryPresenceCache {
    dirs: HashMap<PathBuf, Option<HashSet<OsString>>>,
}

impl DirectoryPresenceCache {
    #[cfg(test)]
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

fn find_existing_library_for_import<'a>(
    existing_libraries: &'a [emby_db::models::LibraryRow],
    source: &SourceLibrary,
    path_value: &Value,
    server_id: &str,
) -> Option<&'a emby_db::models::LibraryRow> {
    if let Some(matched) = existing_libraries.iter().find(|library| {
        if library.is_virtual() {
            return false;
        }
        let marker = library.options.get("LinlangEmbyImport");
        marker
            .and_then(|value| value.get("ServerId"))
            .and_then(Value::as_str)
            == Some(server_id)
            && marker
                .and_then(|value| value.get("LibraryId"))
                .and_then(Value::as_str)
                .is_some_and(|lib_id| {
                    lib_id == source.id
                        || normalize_source_library_key(lib_id)
                            == normalize_source_library_key(&source.id)
                })
    }) {
        return Some(matched);
    }

    existing_libraries.iter().find(|library| {
        !library.is_virtual()
            && !emby_db::repo::libraries::is_system_boxsets_library(library)
            && library.options.get("LinlangEmbyImport").is_none()
            && library.r#type == source.collection_type
            && library.paths == *path_value
    })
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
    let existing = find_existing_library_for_import(&libraries, source, &path_value, server_id);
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

pub(super) fn i64_field(value: &Value, key: &str) -> Option<i64> {
    value
        .get(key)
        .and_then(|value| value.as_i64().or_else(|| value.as_str()?.parse().ok()))
}

pub(super) fn i32_field(value: &Value, key: &str) -> Option<i32> {
    i64_field(value, key).and_then(|value| i32::try_from(value).ok())
}

pub(super) fn f32_field(value: &Value, key: &str) -> Option<f32> {
    value.get(key).and_then(|value| {
        value
            .as_f64()
            .map(|value| value as f32)
            .or_else(|| value.as_str()?.parse().ok())
    })
}

pub(super) fn date_field(value: &Value, key: &str) -> Option<DateTime<Utc>> {
    value
        .get(key)
        .and_then(Value::as_str)
        .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
        .map(|value| value.with_timezone(&Utc))
}

pub(super) fn stable_identity(value: &str) -> String {
    let digest = Sha256::digest(value.as_bytes());
    hex::encode(&digest[..12])
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn find_existing_library_for_import_prefers_exact_import_marker_before_unmarked_paths() {
        let now = chrono::Utc::now();
        let unmarked_first = emby_db::models::LibraryRow {
            id: 10,
            name: "A Unmarked Movies".into(),
            r#type: "movies".into(),
            paths: json!(["/media/movies"]),
            options: json!({}),
            created_at: now,
            last_scan_at: None,
        };
        let marked_second = emby_db::models::LibraryRow {
            id: 20,
            name: "Z Imported Movies".into(),
            r#type: "movies".into(),
            paths: json!(["/old/movies"]),
            options: json!({
                "LinlangEmbyImport": {
                    "ServerId": "srv-1",
                    "LibraryId": "lib-1"
                }
            }),
            created_at: now,
            last_scan_at: None,
        };
        let libraries = vec![unmarked_first, marked_second];

        let source_reimport =
            source_library(&json!({"Id": "lib-1", "Name": "Movies", "CollectionType": "movies"}))
                .unwrap();
        let matched = find_existing_library_for_import(
            &libraries,
            &source_reimport,
            &json!(["/media/movies"]),
            "srv-1",
        );
        assert_eq!(
            matched.map(|row| row.id),
            Some(20),
            "exact (ServerId, LibraryId) marker must win over an earlier unmarked library with matching paths"
        );

        let source_fallback =
            source_library(&json!({"Id": "lib-2", "Name": "Movies 2", "CollectionType": "movies"}))
                .unwrap();
        let fallback = find_existing_library_for_import(
            &libraries,
            &source_fallback,
            &json!(["/media/movies"]),
            "srv-1",
        );
        assert_eq!(
            fallback.map(|row| row.id),
            Some(10),
            "unmarked path match applies only when no library carries the exact import marker"
        );

        let no_steal_marked = find_existing_library_for_import(
            &libraries,
            &source_fallback,
            &json!(["/old/movies"]),
            "srv-1",
        );
        assert_eq!(
            no_steal_marked.map(|row| row.id),
            None,
            "path fallback must never overwrite a library already marked for a different source LibraryId"
        );
    }
}
