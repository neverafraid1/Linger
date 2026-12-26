use super::*;

/// GET /Items/{id}/Ancestors — 返回面包屑导航路径
pub(super) async fn get_item_ancestors(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
    Query(q): Query<BrowseQuery>,
) -> AppResult<impl IntoResponse> {
    let uid = parse_browse_resource_id(&id, "Invalid item ID")?;
    let item = require_item_access(&state, auth.user_id, uid).await?;
    let rows = emby_db::repo::items::get_ancestors(&state.db, uid).await?;
    let library = emby_db::repo::libraries::get_by_id(&state.db, item.library_id).await?;
    let anchor = rows.last().unwrap_or(&item).clone();

    let items = rows_to_list_dtos_with_server_id(
        rows,
        Some(state.config.server_id.as_str()),
        ItemProjection::Ancestor,
        q.fields.as_deref(),
    );
    let mut items = project_items_with_image_options(
        items,
        ItemProjection::Ancestor,
        q.fields.as_deref(),
        q.enable_images,
        q.enable_image_types.as_deref(),
        q.image_type_limit,
    );
    if let Some(lib) = library.as_ref() {
        append_library_folder_ancestors(
            &mut items,
            anchor.path.as_deref(),
            anchor.is_folder,
            lib,
            state.config.server_id.as_str(),
        );
    }
    Ok(Json(items))
}

fn trim_trailing_sep(path: &str) -> &str {
    let trimmed = path.trim_end_matches(['/', '\\']);
    if trimmed.is_empty() && !path.is_empty() {
        &path[..1]
    } else {
        trimmed
    }
}

fn split_parent_dir(path: &str) -> Option<&str> {
    let trimmed = trim_trailing_sep(path);
    let idx = trimmed.rfind(['/', '\\'])?;
    if idx == 0 {
        return None;
    }
    Some(&trimmed[..idx])
}

fn folder_leaf_name(path: &str) -> &str {
    let trimmed = trim_trailing_sep(path);
    trimmed
        .rsplit(['/', '\\'])
        .next()
        .filter(|segment| !segment.is_empty())
        .unwrap_or(trimmed)
}

fn path_starts_with_root(path: &str, root: &str) -> bool {
    let root = trim_trailing_sep(root);
    if root.is_empty() || path.len() <= root.len() || !path.starts_with(root) {
        return false;
    }
    matches!(path.as_bytes().get(root.len()), Some(b'/' | b'\\'))
}

fn synthetic_folder_ancestor(
    server_id: &str,
    id: String,
    name: &str,
    path: Option<&str>,
    item_type: &str,
) -> Value {
    let mut obj = Map::new();
    obj.insert("Name".into(), json!(name));
    obj.insert("ServerId".into(), json!(server_id));
    obj.insert("Id".into(), json!(id));
    if let Some(path) = path {
        obj.insert("Path".into(), json!(path));
    }
    obj.insert("IsFolder".into(), json!(true));
    obj.insert("Type".into(), json!(item_type));
    obj.insert("ImageTags".into(), json!({}));
    obj.insert("BackdropImageTags".into(), json!([]));
    Value::Object(obj)
}

fn synthetic_folder_id(library_id: i64, path: &str) -> String {
    let digest = sha2::Sha256::digest(format!("folder:{library_id}:{path}").as_bytes());
    let num = u64::from_be_bytes([
        digest[0], digest[1], digest[2], digest[3], digest[4], digest[5], digest[6], digest[7],
    ]);
    format!("folder-{num:016x}")
}

/// Emby includes filesystem folder ancestors (movie folder, intermediate
/// subfolders, library root, and the virtual `root` AggregateFolder) in
/// `/Items/{id}/Ancestors`. Third-party artwork tools such as Posterizarr rely
/// on those `Type == "Folder"` entries and their `Path` values to resolve the
/// item's relative folder under its library.
pub(super) fn append_library_folder_ancestors(
    items: &mut Vec<Value>,
    anchor_path: Option<&str>,
    anchor_is_folder: bool,
    library: &emby_db::models::LibraryRow,
    server_id: &str,
) {
    let Some(anchor_path) = anchor_path.map(str::trim).filter(|p| !p.is_empty()) else {
        return;
    };
    let Some(matched_root) = library
        .paths
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(trim_trailing_sep)
        .filter(|root| path_starts_with_root(anchor_path, root))
        .max_by_key(|root| root.len())
    else {
        return;
    };

    let mut dirs: Vec<&str> = Vec::new();
    let mut cursor = split_parent_dir(anchor_path);
    while let Some(dir) = cursor {
        let dir = trim_trailing_sep(dir);
        if dir == matched_root {
            break;
        }
        if !path_starts_with_root(dir, matched_root) {
            break;
        }
        dirs.push(dir);
        cursor = split_parent_dir(dir);
    }

    let is_series_with_subfolder = anchor_is_folder && !dirs.is_empty();
    for (idx, dir) in dirs.into_iter().enumerate() {
        let folder_type = if anchor_is_folder && idx > 0 {
            "CollectionFolder"
        } else {
            "Folder"
        };
        items.push(synthetic_folder_ancestor(
            server_id,
            synthetic_folder_id(library.id, dir),
            folder_leaf_name(dir),
            Some(dir),
            folder_type,
        ));
    }
    items.push(synthetic_folder_ancestor(
        server_id,
        library.id.to_string(),
        &library.name,
        Some(matched_root),
        if is_series_with_subfolder {
            "CollectionFolder"
        } else {
            "Folder"
        },
    ));
    items.push(synthetic_folder_ancestor(
        server_id,
        "1".into(),
        "root",
        None,
        "AggregateFolder",
    ));
}
