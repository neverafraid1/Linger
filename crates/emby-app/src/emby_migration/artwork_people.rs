use super::*;
use crate::image_store::{
    remove_unreferenced_image_paths, save_imported_image_bytes, save_user_image_bytes,
};
use crate::user_helpers::{effective_user_configuration, effective_user_policy, password_hash_for};

pub(super) async fn import_entity_artwork(
    state: &AppState,
    source: &SourceEmby,
    source_item: &Value,
    entity_id: i64,
    imported_images: &Arc<ImportedImageCache>,
) -> AppResult<()> {
    import_artwork(
        state,
        source,
        source_item,
        "Entity",
        entity_id,
        "Entity",
        entity_id,
        imported_images,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn import_artwork(
    state: &AppState,
    source: &SourceEmby,
    source_item: &Value,
    owner_type: &'static str,
    owner_id: i64,
    identity_type: &'static str,
    identity_id: i64,
    imported_images: &Arc<ImportedImageCache>,
) -> AppResult<()> {
    let source_id = string_field(source_item, "Id")
        .ok_or_else(|| AppError::ValidationError("Source item has no Id".into()))?;
    let mut first_error = None;
    for (image_type, index) in image_descriptors(source_item) {
        let key = (
            identity_type.to_owned(),
            identity_id,
            image_type.clone(),
            index,
        );
        let image_lock = imported_images.lock_for(key.clone()).await;
        let _image_guard = image_lock.lock().await;
        if imported_images.completed.lock().await.contains(&key) {
            continue;
        }
        let result = async {
            if let Some(image) = source
                .image("Items", &source_id, &image_type, index)
                .await?
            {
                save_imported_image_bytes(
                    state,
                    owner_type,
                    owner_id,
                    &image_type,
                    index,
                    &image.bytes,
                    image.content_type.as_deref(),
                )
                .await?;
            }
            Ok::<(), AppError>(())
        }
        .await;
        if let Err(error) = result {
            if first_error.is_none() {
                first_error = Some(error);
            }
            continue;
        }
        // Mark a missing image as completed too: the source explicitly
        // advertised the tag but returned 404, and retrying it for every
        // physical version would only multiply the same failed request.
        imported_images.completed.lock().await.insert(key);
    }
    match first_error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

pub fn image_descriptors(item: &Value) -> Vec<(String, i32)> {
    let mut descriptors = Vec::new();
    if let Some(tags) = item.get("ImageTags").and_then(Value::as_object) {
        descriptors.extend(
            tags.iter()
                .filter(|(_, tag)| tag.as_str().is_some_and(|value| !value.is_empty()))
                .map(|(image_type, _)| (image_type.clone(), 0)),
        );
    }
    if let Some(backdrops) = item.get("BackdropImageTags").and_then(Value::as_array) {
        for (index, tag) in backdrops.iter().enumerate() {
            if tag.as_str().is_some_and(|value| !value.is_empty())
                && let Ok(index) = i32::try_from(index)
            {
                descriptors.push(("Backdrop".into(), index));
            }
        }
    }
    if let Some(chapters) = item.get("Chapters").and_then(Value::as_array) {
        for (index, chapter) in chapters.iter().enumerate() {
            if chapter
                .get("ImageTag")
                .and_then(Value::as_str)
                .is_some_and(|value| !value.is_empty())
                && let Ok(index) = i32::try_from(index)
            {
                descriptors.push(("Chapter".into(), index));
            }
        }
    }
    descriptors.sort();
    descriptors.dedup();
    descriptors
}

pub(super) async fn import_library_artwork(
    state: &AppState,
    source: &SourceEmby,
    source_library: &SourceLibrary,
    library_id: i64,
) -> AppResult<()> {
    if let Some(image) = source
        .image(
            "Items",
            source_library
                .primary_image_item_id
                .as_deref()
                .unwrap_or(&source_library.item_id),
            "Primary",
            0,
        )
        .await?
    {
        save_imported_image_bytes(
            state,
            "Library",
            library_id,
            "Primary",
            0,
            &image.bytes,
            image.content_type.as_deref(),
        )
        .await?;
    }
    Ok(())
}

pub fn has_uncached_people(source_items: &[Value], cache: &PersonImportCache) -> bool {
    source_items.iter().any(|item| {
        item.get("People")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|person| string_field(person, "Id"))
            .any(|id| !cache.completed.contains(&id))
    })
}

// Only a missing path or a non-file permits clearing a persisted image.
// Propagate other errors so a transient storage outage preserves the reference.
async fn person_image_exists(name: &str, path: &str) -> AppResult<bool> {
    match tokio::fs::metadata(path).await {
        Ok(metadata) => Ok(metadata.is_file()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => {
            tracing::warn!(
                person = %name,
                path,
                kind = ?error.kind(),
                %error,
                "Person local image path temporarily unavailable during Emby import; preserving database reference"
            );
            Err(AppError::IoError(error))
        }
    }
}

pub(super) async fn prepare_people(
    state: &AppState,
    source: &SourceEmby,
    source_items: &[Value],
    source_server_id: &str,
    cache: &mut PersonImportCache,
) -> AppResult<()> {
    let mut source_people = HashMap::<String, Value>::new();
    for item in source_items {
        for person in item
            .get("People")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let Some(id) = string_field(person, "Id") {
                source_people.entry(id).or_insert_with(|| person.clone());
            }
        }
    }
    let missing: Vec<String> = source_people
        .keys()
        .filter(|id| !cache.completed.contains(*id))
        .cloned()
        .collect();
    for ids in missing.chunks(PERSON_BATCH_SIZE) {
        // Do not silently turn a transient source error into permanently
        // incomplete actor records. The caller can continue importing media,
        // while a later batch or rerun gets a clean chance to retry people.
        let details = source.people_by_ids(ids).await?;
        let details_by_id: HashMap<String, Value> = details
            .into_iter()
            .filter_map(|value| string_field(&value, "Id").map(|id| (id, value)))
            .collect();
        let mut staged = Vec::new();
        for source_id in ids {
            let fallback = source_people.get(source_id);
            let detail = details_by_id.get(source_id).or(fallback);
            let Some(detail) = detail else {
                cache.completed.insert(source_id.clone());
                continue;
            };
            let name = string_field(detail, "Name")
                .or_else(|| fallback.and_then(|value| string_field(value, "Name")))
                .unwrap_or_else(|| "Unknown".into());
            let provider_ids = detail
                .get("ProviderIds")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let identity = person_identity(&provider_ids, source_server_id, source_id, &name);
            staged.push((
                source_id.clone(),
                name.clone(),
                provider_ids.clone(),
                identity.clone(),
                detail.clone(),
            ));
        }
        let stubs = staged
            .iter()
            .map(|(_, name, provider_ids, identity, _)| PersonStub {
                identity_key: identity.clone(),
                name: name.clone(),
                provider_ids: provider_ids.clone(),
                image_url: None,
            })
            .collect::<Vec<_>>();
        let rows = people::upsert_stubs(&state.db, &stubs).await?;
        let rows = rows
            .into_iter()
            .map(|row| (row.identity_key.clone(), row))
            .collect::<HashMap<_, _>>();
        for (source_id, _, _, identity, _) in &staged {
            cache.identities.insert(source_id.clone(), identity.clone());
            if let Some(row) = rows.get(identity) {
                cache.person_ids.insert(source_id.clone(), row.id);
                if let Some(tag) = row.primary_image_tag.as_deref().filter(|t| !t.is_empty()) {
                    cache
                        .primary_image_tags
                        .insert(source_id.clone(), tag.to_owned());
                }
            }
        }
        let completed = futures_util::stream::iter(staged.into_iter().map(
            |(source_id, name, provider_ids, identity, detail)| {
                let state = state.clone();
                let source = source.clone();
                let row = rows.get(&identity).cloned();
                async move {
                    let overview = string_field(&detail, "Overview")
                        .or_else(|| row.as_ref().and_then(|row| row.overview.clone()));
                    let external_urls = detail
                        .get("ExternalUrls")
                        .filter(|value| value.as_array().is_some_and(|items| !items.is_empty()))
                        .cloned()
                        .or_else(|| row.as_ref().map(|row| row.external_urls.clone()))
                        .unwrap_or_else(|| json!([]));
                    let mut image_path = None;
                    let mut image_tag = None;
                    let has_primary_image = detail
                        .get("ImageTags")
                        .and_then(|value| value.get("Primary"))
                        .and_then(Value::as_str)
                        .or_else(|| detail.get("PrimaryImageTag").and_then(Value::as_str))
                        .is_some_and(|tag| !tag.is_empty());
                    let mut cleared_missing_image = false;
                    let reusable_local_image = if let Some(row) = &row
                        && let (Some(path), Some(tag)) =
                            (row.image_path.as_deref(), row.primary_image_tag.as_deref())
                    {
                        if person_image_exists(&name, path).await? {
                            Some((path.to_owned(), tag.to_owned()))
                        } else {
                            if let Err(error) =
                                people::clear_missing_local_image(&state.db, &identity, path).await
                            {
                                tracing::warn!(person = %name, %error, "Cannot clear missing person image reference");
                            } else {
                                cleared_missing_image = true;
                            }
                            None
                        }
                    } else {
                        None
                    };
                    if let Some((path, tag)) = reusable_local_image {
                        // People are canonical across libraries. Reuse artwork
                        // imported by an earlier title instead of downloading
                        // the same actor image for every migration run.
                        image_path = Some(path);
                        image_tag = Some(tag);
                    } else if has_primary_image && row.is_some() {
                        match source.image("Items", &source_id, "Primary", 0).await {
                            Ok(Some(image)) => match save_person_image(&state, &image).await {
                                Ok(saved) => {
                                    image_path = Some(saved.0);
                                    image_tag = Some(saved.1);
                                }
                                Err(error) => tracing::warn!(
                                    person = %name,
                                    %error,
                                    "Cannot store imported person image"
                                ),
                            },
                            Ok(None) => {}
                            // Older Emby databases can advertise a person
                            // image in one query while the image route itself
                            // crashes with HTTP 500 for the stale record. The
                            // biography and credits are still valid, so keep
                            // importing the person and let a later run retry
                            // the optional artwork without flooding WARN logs.
                            Err(error) => tracing::debug!(
                                person = %name,
                                source_person_id = %source_id,
                                %error,
                                "Source Emby person image is unavailable"
                            ),
                        }
                    }
                    let premiere_date = date_field(&detail, "PremiereDate")
                        .or_else(|| row.as_ref().and_then(|row| row.premiere_date));
                    let production_locations = detail
                        .get("ProductionLocations")
                        .filter(|value| value.as_array().is_some_and(|items| !items.is_empty()))
                        .cloned()
                        .or_else(|| row.as_ref().map(|row| row.production_locations.clone()))
                        .unwrap_or_else(|| json!([]));
                    people::complete_metadata_refresh(
                        &state.db,
                        &identity,
                        &name,
                        overview.as_deref(),
                        &provider_ids,
                        &external_urls,
                        premiere_date,
                        &production_locations,
                        None,
                        image_path.as_deref(),
                        image_tag.as_deref(),
                    )
                    .await?;
                    if let (Some(row), Some(new_path)) = (&row, image_path.as_deref())
                        && row
                            .image_path
                            .as_deref()
                            .is_some_and(|old_path| old_path != new_path)
                        && let Some(old_path) = row.image_path.clone()
                    {
                        remove_unreferenced_image_paths(&state, &[old_path]).await;
                    }
                    let final_tag = image_tag.or_else(|| {
                        (!cleared_missing_image)
                            .then(|| row.and_then(|r| r.primary_image_tag))
                            .flatten()
                    });
                    Ok::<(String, Option<String>), AppError>((source_id, final_tag))
                }
            },
        ))
        .buffer_unordered(IMPORT_IMAGE_CONCURRENCY)
        .collect::<Vec<_>>()
        .await;
        let mut first_error = None;
        for result in completed {
            match result {
                Ok((source_id, final_tag)) => {
                    if let Some(tag) = final_tag.filter(|t| !t.is_empty()) {
                        cache.primary_image_tags.insert(source_id.clone(), tag);
                    } else {
                        cache.primary_image_tags.remove(&source_id);
                    }
                    cache.completed.insert(source_id);
                }
                Err(error) => {
                    tracing::warn!(%error, "Emby import person sync failed");
                    if first_error.is_none() {
                        first_error = Some(error);
                    }
                }
            }
        }
        if let Some(error) = first_error {
            return Err(error);
        }
    }
    Ok(())
}

pub fn normalized_people(item: &Value, source_server_id: &str, cache: &PersonImportCache) -> Value {
    let people = item
        .get("People")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .enumerate()
        .filter_map(|(index, person)| {
            let name = string_field(person, "Name")?;
            let source_id = string_field(person, "Id");
            // A failed details request may hide the provider ID that makes an
            // actor globally canonical. Do not persist a synthetic duplicate
            // in that case; omit the credit for this run and let a retry add
            // it once the source can resolve the person.
            let identity = match source_id.as_deref() {
                Some(id) => cache.identities.get(id).cloned()?,
                None => person_identity(&json!({}), source_server_id, "", &name),
            };
            let mut credit = json!({
                "Id": identity,
                "Name": name,
                "Role": string_field(person, "Role").unwrap_or_default(),
                "Type": string_field(person, "Type").unwrap_or_default(),
                "SortOrder": i32_field(person, "SortOrder").unwrap_or(index as i32),
            });
            if let Some(person_id) = source_id.as_deref().and_then(|id| cache.person_ids.get(id)) {
                credit["PublicId"] = json!(person_id.to_string());
            }
            if let Some(tag) = source_id
                .as_deref()
                .and_then(|id| cache.primary_image_tags.get(id))
            {
                credit["PrimaryImageTag"] = json!(tag);
            }
            Some(credit)
        })
        .collect();
    Value::Array(people)
}

pub fn person_identity(
    provider_ids: &Value,
    source_server_id: &str,
    source_id: &str,
    name: &str,
) -> String {
    provider_id(provider_ids, "Tmdb")
        .map(|id| format!("tmdb-person-{id}"))
        .or_else(|| {
            provider_id(provider_ids, "TvdbPerson")
                .or_else(|| provider_id(provider_ids, "Tvdb"))
                .map(|id| format!("tvdb-person-{id}"))
        })
        .unwrap_or_else(|| {
            let source_key = if source_id.is_empty() {
                name
            } else {
                source_id
            };
            format!(
                "emby-person-{}",
                stable_identity(&format!("{source_server_id}:{source_key}"))
            )
        })
}

pub(super) fn provider_id<'a>(provider_ids: &'a Value, provider: &str) -> Option<&'a str> {
    provider_ids.as_object()?.iter().find_map(|(key, value)| {
        key.eq_ignore_ascii_case(provider)
            .then(|| value.as_str())
            .flatten()
            .map(str::trim)
            .filter(|value| !value.is_empty())
    })
}

pub(super) async fn save_person_image(
    state: &AppState,
    image: &DownloadedImage,
) -> AppResult<(String, String)> {
    let stored = emby_metadata::images::store_image_blob(
        &state.config.cache_dir,
        &image.bytes,
        image.content_type.as_deref(),
        None,
    )
    .await?;
    Ok((stored.path.to_string_lossy().into_owned(), stored.tag))
}

pub(super) enum UserImportOutcome {
    Imported {
        target_user_id: Uuid,
        target_name: String,
    },
    LinkedExisting {
        target_user_id: Uuid,
        target_name: String,
    },
    Skipped,
}

pub(super) async fn import_user(
    state: &AppState,
    source: &SourceEmby,
    source_user: &SourceUser,
    source_server_id: &str,
    source_library_targets: &HashMap<String, i64>,
    explicit_target_user_id: Option<Uuid>,
    cancel_rx: &mut ImportCancellation,
) -> AppResult<UserImportOutcome> {
    // 1. Explicit mapping to an existing Linlang user: NEVER mutate credentials,
    //    enabled state, policy, configuration, or avatar.
    if let Some(target_id) = explicit_target_user_id {
        let target = emby_db::repo::users::get_by_id(&state.db, target_id)
            .await?
            .ok_or_else(|| {
                AppError::ValidationError(format!("Target user {target_id} no longer exists"))
            })?;
        return Ok(UserImportOutcome::LinkedExisting {
            target_user_id: target.id,
            target_name: target.name,
        });
    }

    // 2. Server-managed source identity match: safely resume/continue a user
    //    created by a previous migration from this same source Emby server.
    if let Some(existing) =
        emby_db::repo::users::find_by_source_identity(&state.db, source_server_id, &source_user.id)
            .await?
    {
        return Ok(UserImportOutcome::LinkedExisting {
            target_user_id: existing.id,
            target_name: existing.name,
        });
    }

    // 3. Unmapped same-name local user: refuse to implicitly write data without
    //    explicit administrator confirmation via `UserMappings`.
    if emby_db::repo::users::name_exists(&state.db, &source_user.name).await? {
        return Ok(UserImportOutcome::Skipped);
    }

    let mut policy = effective_user_policy(&source_user.policy);
    rewrite_user_library_policy(&mut policy, source_library_targets);
    if let Some(policy) = policy.as_object_mut() {
        // Authentication providers are server-local implementations. Copying
        // Emby's provider identifier would make the imported account advertise
        // a provider Linlang cannot execute.
        policy.remove("AuthenticationProviderId");
        policy.insert("IsDisabled".into(), json!(true));
    }
    let mut configuration = effective_user_configuration(&source_user.configuration);
    rewrite_user_library_configuration(&mut configuration, source_library_targets);
    if let Some(configuration) = configuration.as_object_mut() {
        configuration.insert(
            "LinlangEmbyImport".into(),
            json!({ "ServerId": source_server_id, "UserId": source_user.id }),
        );
    }
    let random_password = Uuid::new_v4().to_string();
    let password_hash = tokio::task::spawn_blocking(move || password_hash_for(&random_password))
        .await
        .map_err(|error| {
            AppError::InternalError(format!("Imported user password task failed: {error}"))
        })??;
    let user_id = emby_db::repo::users::insert_imported(
        &state.db,
        &source_user.name,
        &password_hash,
        &policy,
        &configuration,
        source_server_id,
        &source_user.id,
    )
    .await?;
    if source_user.primary_image_tag.is_some()
        && let Err(error) = import_user_image(state, source, source_user, user_id, cancel_rx).await
    {
        // The account itself is valid and intentionally disabled. Do not turn
        // a transient avatar failure into a partially-created import that a
        // retry can only see as a name conflict.
        tracing::warn!(user = %source_user.name, %error, "Cannot import Emby user image");
    }
    Ok(UserImportOutcome::Imported {
        target_user_id: user_id,
        target_name: source_user.name.clone(),
    })
}

pub(super) async fn import_user_image(
    state: &AppState,
    source: &SourceEmby,
    source_user: &SourceUser,
    user_id: Uuid,
    cancel_rx: &mut ImportCancellation,
) -> AppResult<()> {
    let download = source.image("Users", &source_user.id, "Primary", 0);
    let Some(Some(image)) = until_cancelled(cancel_rx, download).await.transpose()? else {
        return Ok(());
    };
    save_user_image_bytes(
        state,
        user_id,
        "Primary",
        0,
        &image.bytes,
        image.content_type.as_deref(),
    )
    .await
}

fn map_library_id_list(entries: &[Value], mappings: &HashMap<String, i64>) -> Vec<Value> {
    let mut out = Vec::with_capacity(entries.len());
    let mut seen = HashSet::new();
    for source_id in entries.iter().filter_map(Value::as_str) {
        if let Some(library_id) = lookup_source_library_target(mappings, source_id)
            && seen.insert(library_id)
        {
            out.push(Value::String(library_id.to_string()));
        }
    }
    out
}

pub fn rewrite_user_library_policy(policy: &mut Value, mappings: &HashMap<String, i64>) {
    let Some(policy) = policy.as_object_mut() else {
        return;
    };
    for key in ["EnabledFolders", "EnableContentDeletionFromFolders"] {
        let source_entries = policy
            .get(key)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mapped = map_library_id_list(&source_entries, mappings);
        if key == "EnabledFolders"
            && policy
                .get("EnableAllFolders")
                .and_then(Value::as_bool)
                .is_some_and(|all| !all)
            && !source_entries.is_empty()
            && mapped.is_empty()
        {
            tracing::warn!(
                "Imported restricted user had EnabledFolders that did not match any mapped Linlang library; keeping EnabledFolders empty"
            );
        }
        policy.insert(key.into(), Value::Array(mapped));
    }
    // `BlockedMediaFolders` is an Emby compatibility field that may hold either
    // library IDs/GUIDs or library names (used by external bots/plugins).
    // Rewrite recognized IDs to Linlang library IDs while preserving unmapped names.
    if let Some(blocked) = policy
        .get("BlockedMediaFolders")
        .and_then(Value::as_array)
        .cloned()
    {
        let mut rewritten = Vec::with_capacity(blocked.len());
        for entry in blocked {
            if let Some(raw) = entry.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                let value = lookup_source_library_target(mappings, raw)
                    .map(|id| id.to_string())
                    .unwrap_or_else(|| raw.to_string());
                if !rewritten
                    .iter()
                    .any(|v: &Value| v.as_str() == Some(value.as_str()))
                {
                    rewritten.push(Value::String(value));
                }
            }
        }
        policy.insert("BlockedMediaFolders".into(), Value::Array(rewritten));
    }
}

pub fn rewrite_user_library_configuration(
    configuration: &mut Value,
    mappings: &HashMap<String, i64>,
) {
    let Some(configuration) = configuration.as_object_mut() else {
        return;
    };
    for key in [
        "OrderedViews",
        "LinlangLibraryDisplayOrder",
        "LatestItemsExcludes",
        "MyMediaExcludes",
    ] {
        let source_entries = configuration
            .get(key)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mapped = map_library_id_list(&source_entries, mappings);
        configuration.insert(key.into(), Value::Array(mapped));
    }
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
