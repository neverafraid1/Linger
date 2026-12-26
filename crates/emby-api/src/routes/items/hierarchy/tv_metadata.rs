use super::*;

pub async fn attach_tv_folder_metadata(
    state: &ApiState,
    items: &mut [BaseItemDto],
) -> AppResult<()> {
    attach_tv_folder_metadata_opts(state, items, true, true, true, true, None).await
}

pub async fn attach_tv_folder_metadata_for_projection(
    state: &ApiState,
    items: &mut [BaseItemDto],
    projection: ItemProjection,
    fields: Option<&str>,
    enable_images: Option<bool>,
) -> AppResult<()> {
    attach_tv_folder_metadata_for_projection_with_parent_series(
        state,
        items,
        projection,
        fields,
        enable_images,
        None,
    )
    .await
}

pub(super) async fn attach_tv_folder_metadata_for_projection_with_parent_series(
    state: &ApiState,
    items: &mut [BaseItemDto],
    projection: ItemProjection,
    fields: Option<&str>,
    enable_images: Option<bool>,
    preloaded_series: Option<&emby_db::models::MediaItemRow>,
) -> AppResult<()> {
    let mut has_series = false;
    let mut has_season = false;
    let mut has_episode = false;
    for item in items.iter() {
        match item.item_type.as_deref() {
            Some("Series") => has_series = true,
            Some("Season") => has_season = true,
            Some("Episode") => has_episode = true,
            _ => {}
        }
    }
    if !has_series && !has_season && !has_episode {
        return Ok(());
    }

    let allow_images = matches!(projection, ItemProjection::Detail) || enable_images != Some(false);
    let mut need_path = false;
    let mut need_people = false;
    let mut need_backdrops = false;
    let mut need_parent_artwork = false;
    for item_type in [
        has_series.then_some("Series"),
        has_season.then_some("Season"),
        has_episode.then_some("Episode"),
    ]
    .into_iter()
    .flatten()
    {
        let allowed = projection_keys(projection, fields, item_type, true);
        if matches!(item_type, "Series" | "Season") && allowed.contains("Path") {
            need_path = true;
        }
        if item_type == "Series" && allowed.contains("People") {
            need_people = true;
        }
        if item_type == "Series" && allow_images && allowed.contains("BackdropImageTags") {
            need_backdrops = true;
        }
        if matches!(item_type, "Season" | "Episode")
            && ((allow_images
                && (allowed.contains("SeriesPrimaryImageTag")
                    || allowed.contains("ParentPrimaryImageTag")
                    || allowed.contains("ParentLogoImageTag")
                    || allowed.contains("ParentBackdropItemId")
                    || allowed.contains("ParentThumbImageTag")))
                || allowed.contains("SeriesName"))
        {
            need_parent_artwork = true;
        }
    }

    attach_tv_folder_metadata_opts(
        state,
        items,
        need_path,
        need_people,
        need_backdrops,
        need_parent_artwork,
        preloaded_series,
    )
    .await
}

async fn attach_tv_folder_metadata_opts(
    state: &ApiState,
    items: &mut [BaseItemDto],
    need_path: bool,
    need_people: bool,
    need_backdrops: bool,
    need_parent_artwork: bool,
    preloaded_series: Option<&emby_db::models::MediaItemRow>,
) -> AppResult<()> {
    for item in items.iter_mut() {
        if item.item_type.as_deref() == Some("Season") {
            item.people.clear();
        }
    }
    if need_parent_artwork {
        attach_parent_series_artwork(state, items, preloaded_series).await?;
    }
    if !need_path && !need_people && !need_backdrops {
        return Ok(());
    }

    let mut series_path_ids: Vec<i64> = Vec::new();
    let mut season_path_ids: Vec<i64> = Vec::new();
    let mut backdrop_series_ids: Vec<i64> = Vec::new();
    let mut people_series_ids: Vec<i64> = Vec::new();
    for item in items.iter() {
        let Some(item_type) = item.item_type.as_deref() else {
            continue;
        };
        if !matches!(item_type, "Series" | "Season") {
            continue;
        }
        let Some(item_id) = item.id.as_deref().and_then(parse_media_id) else {
            continue;
        };
        if need_path && item.path.as_deref().unwrap_or_default().is_empty() {
            if item_type == "Series" {
                series_path_ids.push(item_id);
            } else {
                season_path_ids.push(item_id);
            }
        }
        if item_type == "Series" {
            if need_backdrops && item.backdrop_image_tags.is_empty() {
                backdrop_series_ids.push(item_id);
            }
            if need_people && item.people.is_empty() {
                people_series_ids.push(item_id);
            }
        }
    }
    if series_path_ids.is_empty()
        && season_path_ids.is_empty()
        && backdrop_series_ids.is_empty()
        && people_series_ids.is_empty()
    {
        return Ok(());
    }

    series_path_ids.sort_unstable();
    series_path_ids.dedup();
    season_path_ids.sort_unstable();
    season_path_ids.dedup();
    backdrop_series_ids.sort_unstable();
    backdrop_series_ids.dedup();
    people_series_ids.sort_unstable();
    people_series_ids.dedup();

    let (child_paths, backdrop_tags_by_series, people_rows) = tokio::try_join!(
        async {
            if series_path_ids.is_empty() && season_path_ids.is_empty() {
                Ok(HashMap::new())
            } else {
                emby_db::repo::items::get_tv_folder_child_paths(
                    &state.db,
                    &series_path_ids,
                    &season_path_ids,
                )
                .await
            }
        },
        async {
            if backdrop_series_ids.is_empty() {
                Ok(HashMap::new())
            } else {
                emby_db::repo::items::get_series_backdrop_tags(&state.db, &backdrop_series_ids)
                    .await
            }
        },
        async {
            if people_series_ids.is_empty() {
                Ok(Vec::new())
            } else {
                emby_db::repo::items::get_series_child_people(&state.db, &people_series_ids).await
            }
        },
    )?;
    let mut people_by_series: HashMap<i64, Vec<Value>> = HashMap::new();
    for (item_id, people) in people_rows {
        people_by_series.entry(item_id).or_default().push(people);
    }

    for item in items {
        let Some(item_type) = item.item_type.as_deref() else {
            continue;
        };
        if !matches!(item_type, "Series" | "Season") {
            continue;
        }
        let Some(item_id) = item.id.as_deref().and_then(parse_media_id) else {
            continue;
        };

        if need_path
            && item.path.as_deref().unwrap_or_default().is_empty()
            && let Some(Some(path)) = child_paths.get(&item_id)
        {
            item.path = folder_path_from_episode_path(path, item_type);
        }

        if item_type == "Series"
            && need_backdrops
            && item.backdrop_image_tags.is_empty()
            && let Some(tags) = backdrop_tags_by_series.get(&item_id)
            && !tags.is_empty()
        {
            item.backdrop_image_tags = tags.clone();
        }

        if item_type == "Series" && need_people && item.people.is_empty() {
            item.people =
                folder_people_from_values(people_by_series.remove(&item_id).unwrap_or_default());
        }
    }
    Ok(())
}

/// Batch-inherit parent Series artwork (`SeriesPrimaryImageTag`, `ParentLogo*`,
/// `ParentBackdrop*`, `ParentThumb*`) onto Season and Episode DTOs so artwork
/// updates on a Series propagate immediately without stale `extra_data` copies.
async fn attach_parent_series_artwork(
    state: &ApiState,
    items: &mut [BaseItemDto],
    preloaded_series: Option<&emby_db::models::MediaItemRow>,
) -> AppResult<()> {
    let mut series_ids: Vec<i64> = Vec::new();
    for item in items.iter() {
        if !matches!(item.item_type.as_deref(), Some("Season" | "Episode")) {
            continue;
        }
        let missing_any = item.series_primary_image_tag.is_none()
            || item.parent_logo_image_tag.is_none()
            || item.parent_backdrop_item_id.is_none()
            || item.parent_backdrop_image_tags.is_empty()
            || item.parent_thumb_image_tag.is_none()
            || item.series_name.is_none();
        if !missing_any {
            continue;
        }
        if let Some(series_id) = item.series_id.as_deref().and_then(parse_media_id) {
            series_ids.push(series_id);
        }
    }
    if series_ids.is_empty() {
        return Ok(());
    }
    series_ids.sort_unstable();
    series_ids.dedup();

    type SeriesArtworkInfo = (String, HashMap<String, String>, Vec<String>);
    let mut series_by_id: HashMap<i64, SeriesArtworkInfo> = HashMap::new();
    if let Some(series_row) = preloaded_series.filter(|row| row.r#type == "Series")
        && series_ids.binary_search(&series_row.id).is_ok()
    {
        let image_tags: HashMap<String, String> =
            serde_json::from_value(series_row.image_tags.clone()).unwrap_or_default();
        let backdrops: Vec<String> =
            serde_json::from_value(series_row.backdrop_image_tags.clone()).unwrap_or_default();
        series_by_id.insert(
            series_row.id,
            (series_row.name.clone(), image_tags, backdrops),
        );
    }
    series_ids.retain(|id| !series_by_id.contains_key(id));
    if !series_ids.is_empty() {
        let series_rows =
            emby_db::repo::items::get_by_ids_projected(&state.db, &series_ids, true).await?;
        for row in series_rows {
            let image_tags: HashMap<String, String> =
                serde_json::from_value(row.image_tags).unwrap_or_default();
            let backdrops: Vec<String> =
                serde_json::from_value(row.backdrop_image_tags).unwrap_or_default();
            series_by_id.insert(row.id, (row.name, image_tags, backdrops));
        }
    }

    for item in items.iter_mut() {
        if !matches!(item.item_type.as_deref(), Some("Season" | "Episode")) {
            continue;
        }
        let Some(series_id) = item.series_id.as_deref().and_then(parse_media_id) else {
            continue;
        };
        let Some((series_name, image_tags, backdrops)) = series_by_id.get(&series_id) else {
            continue;
        };
        let series_id_str = series_id.to_string();

        if item.series_name.is_none() && !series_name.is_empty() {
            item.series_name = Some(series_name.clone());
        }
        if item.series_primary_image_tag.is_none()
            && let Some(primary_tag) = image_tags.get("Primary")
        {
            item.series_primary_image_tag = Some(primary_tag.clone());
            if item.parent_primary_image_tag.is_none() {
                item.parent_primary_image_item_id = Some(series_id_str.clone());
                item.parent_primary_image_tag = Some(primary_tag.clone());
            }
        }
        if item.parent_logo_image_tag.is_none()
            && let Some(logo_tag) = image_tags.get("Logo")
        {
            item.parent_logo_item_id = Some(series_id_str.clone());
            item.parent_logo_image_tag = Some(logo_tag.clone());
        }
        if !backdrops.is_empty() {
            if item.parent_backdrop_item_id.is_none() {
                item.parent_backdrop_item_id = Some(series_id_str.clone());
            }
            if item.parent_backdrop_image_tags.is_empty() {
                item.parent_backdrop_image_tags = backdrops.clone();
            }
        }
        if item.parent_thumb_image_tag.is_none()
            && let Some(thumb_tag) = image_tags.get("Thumb")
            && image_tags.get("Primary") != Some(thumb_tag)
        {
            item.parent_thumb_item_id = Some(series_id_str);
            item.parent_thumb_image_tag = Some(thumb_tag.clone());
        }
    }
    Ok(())
}

pub(in crate::routes::items) fn folder_people_from_values(
    values: Vec<Value>,
) -> Vec<BaseItemPerson> {
    let mut seen = HashSet::new();
    let mut people = Vec::new();
    for value in values {
        let parsed: Vec<BaseItemPerson> = serde_json::from_value(value).unwrap_or_default();
        for person in normalize_people_for_item("Episode", parsed) {
            let key = format!(
                "{}|{}|{}|{}",
                person.id.as_deref().unwrap_or_default(),
                person.name.as_deref().unwrap_or_default(),
                person.person_type.as_deref().unwrap_or_default(),
                person.role.as_deref().unwrap_or_default()
            );
            if seen.insert(key) {
                people.push(person);
            }
        }
    }
    people
}

pub(in crate::routes::items) fn folder_path_from_episode_path(
    path: &str,
    item_type: &str,
) -> Option<String> {
    let parent = std::path::Path::new(path).parent()?;
    let folder = if item_type == "Series"
        && parent
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(looks_like_season_folder)
    {
        parent.parent().unwrap_or(parent)
    } else {
        parent
    };
    Some(folder.to_string_lossy().to_string())
}

pub(in crate::routes::items) fn looks_like_season_folder(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    lower == "season"
        || lower.starts_with("season ")
        || lower.starts_with("season.")
        || lower.starts_with("season-")
        || lower.starts_with("第")
        || (lower.starts_with('s')
            && lower[1..]
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_digit()))
}

fn partition_tv_folder_ids(candidates: &[(i64, &str)]) -> (Vec<i64>, Vec<i64>) {
    let mut series_ids: Vec<i64> = Vec::new();
    let mut season_ids: Vec<i64> = Vec::new();
    for (id, item_type) in candidates {
        if *item_type == "Series" {
            series_ids.push(*id);
        } else {
            season_ids.push(*id);
        }
    }
    series_ids.sort_unstable();
    series_ids.dedup();
    season_ids.sort_unstable();
    season_ids.dedup();
    (series_ids, season_ids)
}

pub(in crate::routes::items) async fn attach_folder_runtime_ticks(
    state: &ApiState,
    items: &mut [BaseItemDto],
) -> AppResult<()> {
    let candidates: Vec<(i64, &str)> = items
        .iter()
        .filter(|item| item.run_time_ticks.is_none())
        .filter_map(|item| {
            let item_type = item.item_type.as_deref()?;
            matches!(item_type, "Series" | "Season")
                .then_some((parse_media_id(item.id.as_deref()?)?, item_type))
        })
        .collect();
    if candidates.is_empty() {
        return Ok(());
    }
    let (series_ids, season_ids) = partition_tv_folder_ids(&candidates);
    if series_ids.is_empty() && season_ids.is_empty() {
        return Ok(());
    }

    let runtimes =
        emby_db::repo::items::get_tv_folder_avg_runtimes(&state.db, &series_ids, &season_ids)
            .await?;

    for item in items {
        if item.run_time_ticks.is_some() {
            continue;
        }
        if let Some(runtime) = item
            .id
            .as_deref()
            .and_then(parse_media_id)
            .and_then(|id| runtimes.get(&id))
        {
            item.run_time_ticks = *runtime;
        }
    }
    Ok(())
}

pub(in crate::routes::items) async fn attach_counts_with_access(
    state: &ApiState,
    items: &mut [BaseItemDto],
    user_id: Uuid,
    access: Option<&UserAccessContext>,
    preloaded: Option<&ListUserData>,
) -> AppResult<()> {
    if let Some(data) = preloaded {
        apply_tv_counts(items, &data.tv_counts);
        return Ok(());
    }
    let candidates: Vec<(i64, &str)> = items
        .iter()
        .filter_map(|item| {
            let item_type = item.item_type.as_deref()?;
            matches!(item_type, "Series" | "Season")
                .then_some((parse_media_id(item.id.as_deref()?)?, item_type))
        })
        .collect();
    if candidates.is_empty() {
        return Ok(());
    }
    let (series_ids, season_ids) = partition_tv_folder_ids(&candidates);
    if series_ids.is_empty() && season_ids.is_empty() {
        return Ok(());
    }

    let loaded;
    let access = if let Some(access) = access {
        access
    } else {
        loaded = UserAccessContext::load(state, user_id).await?;
        &loaded
    };
    let counts = emby_db::repo::items::get_tv_folder_counts(
        &state.db,
        &series_ids,
        &season_ids,
        user_id,
        access.visibility_policy(),
    )
    .await?;

    apply_tv_counts(items, &counts);
    Ok(())
}

fn apply_tv_counts(
    items: &mut [BaseItemDto],
    counts: &HashMap<i64, emby_db::repo::items::TvFolderCountRow>,
) {
    for item in items {
        let Some(item_id) = item.id.as_deref().and_then(parse_media_id) else {
            continue;
        };
        let Some(count) = counts.get(&item_id) else {
            continue;
        };
        let total_episodes = match item.item_type.as_deref() {
            Some("Season") => {
                item.child_count = Some(count.child_count as i32);
                item.recursive_item_count = Some(count.recursive_item_count as i32);
                count.recursive_item_count
            }
            Some("Series") => {
                item.child_count = Some(count.series_season_count as i32);
                item.recursive_item_count = Some(count.series_episode_count as i32);
                count.series_episode_count
            }
            _ => continue,
        };
        set_tv_folder_user_data(item, total_episodes, count.unplayed_item_count as i32);
    }
}

pub(in crate::routes::items) fn set_tv_folder_user_data(
    item: &mut BaseItemDto,
    total_episodes: i64,
    unplayed_count: i32,
) {
    let all_played = total_episodes > 0 && unplayed_count == 0;
    let value = item.user_data.get_or_insert_with(|| {
        json!({
            "PlaybackPositionTicks": 0,
            "PlayCount": 0,
            "IsFavorite": false,
            "Played": all_played,
        })
    });
    if let Some(object) = value.as_object_mut() {
        object.insert("UnplayedItemCount".into(), json!(unplayed_count));
        object.insert("Played".into(), json!(all_played));
    }
}
