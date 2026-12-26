use super::*;
use crate::image_store::remove_unreferenced_image_paths;
use emby_db::repo::people as people_repo;

pub(super) struct CachedPerson {
    pub(super) identity: String,
    pub(super) id: Option<i64>,
    pub(super) tag: Option<String>,
    pub(super) completed: bool,
}

pub(super) type PersonImportCache = HashMap<String, CachedPerson>;

pub(super) fn uncached_people<'a>(
    source_items: impl IntoIterator<Item = &'a Value>,
    cache: &PersonImportCache,
) -> HashMap<String, &'a Value> {
    let mut missing = HashMap::new();
    for item in source_items {
        for person in item
            .get("People")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let Some(id) = string_field(person, "Id")
                && !cache.get(&id).is_some_and(|p| p.completed)
            {
                missing.entry(id).or_insert(person);
            }
        }
    }
    missing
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
    source_people: HashMap<String, &Value>,
    source_server_id: &str,
    cache: &mut PersonImportCache,
) -> AppResult<()> {
    let missing: Vec<_> = source_people.into_iter().collect();
    for batch in missing.chunks(PERSON_BATCH_SIZE) {
        let ids: Vec<_> = batch.iter().map(|(id, _)| id.as_str()).collect();
        // Do not silently turn a transient source error into permanently
        // incomplete actor records. The caller can continue importing media,
        // while a later batch or rerun gets a clean chance to retry people.
        let details = source.people_by_ids(&ids).await?;
        let mut details_by_id: HashMap<String, Value> = details
            .into_iter()
            .filter_map(|value| string_field(&value, "Id").map(|id| (id, value)))
            .collect();
        let mut staged = Vec::with_capacity(batch.len());
        let mut stubs = Vec::with_capacity(batch.len());
        for (source_id, fallback) in batch {
            let fetched = details_by_id.remove(source_id);
            let detail = fetched.as_ref().unwrap_or(fallback);
            let name = string_field(detail, "Name")
                .or_else(|| string_field(fallback, "Name"))
                .unwrap_or_else(|| "Unknown".into());
            let provider_ids = detail
                .get("ProviderIds")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let identity = person_identity(&provider_ids, source_server_id, source_id, &name);
            stubs.push(PersonStub {
                identity_key: identity,
                name,
                provider_ids,
                image_url: None,
            });
            let complete = fetched.is_some();
            staged.push((
                source_id.clone(),
                fetched.unwrap_or_else(|| (*fallback).clone()),
                complete,
            ));
        }
        let rows = people_repo::upsert_stubs(&state.db, &stubs).await?;
        let rows = rows
            .into_iter()
            .map(|row| (row.identity_key.clone(), row))
            .collect::<HashMap<_, _>>();
        for ((source_id, _, _), stub) in staged.iter().zip(&stubs) {
            let row = rows.get(&stub.identity_key);
            cache.insert(
                source_id.clone(),
                CachedPerson {
                    identity: stub.identity_key.clone(),
                    id: row.map(|r| r.id),
                    tag: row
                        .and_then(|r| r.primary_image_tag.clone())
                        .filter(|tag| !tag.is_empty()),
                    completed: false,
                },
            );
        }
        let completed = futures_util::stream::iter(staged.into_iter().zip(stubs).map(
            |((source_id, detail, fetched), stub)| {
                let PersonStub { identity_key: identity, name, provider_ids, .. } = stub;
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
                                people_repo::clear_missing_local_image(&state.db, &identity, path).await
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
                    people_repo::complete_metadata_refresh(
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
                    let complete = fetched && row.is_some() && (!has_primary_image || image_tag.is_some());
                    let final_tag = image_tag.or_else(|| {
                        (!cleared_missing_image)
                            .then(|| row.and_then(|r| r.primary_image_tag))
                            .flatten()
                    });
                    Ok::<_, AppError>((source_id, final_tag, complete))
                }
            },
        ))
        .buffer_unordered(IMPORT_IMAGE_CONCURRENCY)
        .collect::<Vec<_>>()
        .await;
        let mut first_error = None;
        for result in completed {
            match result {
                Ok((source_id, final_tag, complete)) => {
                    if let Some(person) = cache.get_mut(&source_id) {
                        person.tag = final_tag.filter(|t| !t.is_empty());
                        person.completed = complete;
                    }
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
                Some(id) => cache.get(id)?.identity.clone(),
                None => person_identity(&json!({}), source_server_id, "", &name),
            };
            let mut credit = json!({
                "Id": identity,
                "Name": name,
                "Role": string_field(person, "Role").unwrap_or_default(),
                "Type": string_field(person, "Type").unwrap_or_default(),
                "SortOrder": i32_field(person, "SortOrder").unwrap_or(index as i32),
            });
            if let Some(person_id) = source_id.as_deref().and_then(|id| cache.get(id)?.id) {
                credit["PublicId"] = json!(person_id.to_string());
            }
            if let Some(tag) = source_id
                .as_deref()
                .and_then(|id| cache.get(id)?.tag.as_deref())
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
