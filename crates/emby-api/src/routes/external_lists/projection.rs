use super::*;

pub(crate) fn external_item_primary_image_tag(item_id: i64, poster_url: &str) -> String {
    stable_tag(&format!("ext-poster:{item_id}:{poster_url}"))
}

pub(crate) fn external_item_backdrop_image_tag(item_id: i64, backdrop_url: &str) -> String {
    stable_tag(&format!("ext-backdrop:{item_id}:{backdrop_url}"))
}

pub(super) async fn project_chart_page(
    state: &ApiState,
    user_id: Uuid,
    access: &UserAccessContext,
    preloaded: Option<&ListUserData>,
    page_entries: Vec<ChartEntry>,
    options: ItemListOptions<'_>,
) -> AppResult<Vec<Value>> {
    let mut local_indices = Vec::new();
    let mut local_rows = Vec::new();
    let mut slots: Vec<Option<Value>> = vec![None; page_entries.len()];
    let server_id = state.config.server_id.as_str();
    let include_user_data = options.enable_user_data != Some(false);
    for (slot_idx, entry) in page_entries.into_iter().enumerate() {
        if let ChartEntry::Virtual(item) = entry {
            let mut value =
                build_virtual_external_item_json(server_id, &item, false, include_user_data);
            apply_image_options_to_values(
                std::slice::from_mut(&mut value),
                options.enable_images,
                options.enable_image_types,
                options.image_type_limit,
            );
            slots[slot_idx] = Some(value);
        } else if let ChartEntry::Local(row) = entry {
            local_indices.push(slot_idx);
            local_rows.push(*row);
        }
    }

    if !local_rows.is_empty() {
        let locals = options
            .finalize_rows(state, local_rows, user_id, None, access, preloaded)
            .await?;
        for (idx, value) in local_indices.into_iter().zip(locals) {
            slots[idx] = Some(value);
        }
    }
    Ok(slots.into_iter().flatten().collect())
}

fn extract_genre_strings(genres: &Value) -> Vec<String> {
    genres
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|value| {
                    value
                        .as_str()
                        .or_else(|| value.get("Name").and_then(Value::as_str))
                        .or_else(|| value.get("name").and_then(Value::as_str))
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                })
                .collect()
        })
        .unwrap_or_default()
}

pub(crate) fn build_virtual_external_item_json(
    server_id: &str,
    item: &ExternalListItemRow,
    is_detail: bool,
    include_user_data: bool,
) -> Value {
    let media_type = canonical_external_media_type(&item.media_type);
    let is_folder = media_type == "Series";
    let mut provider_ids = Map::new();
    let mut external_urls = Vec::new();
    if let Some(tmdb) = item
        .tmdb_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        provider_ids.insert("Tmdb".into(), Value::String(tmdb.to_owned()));
        let tmdb_path = if media_type == "Series" {
            "tv"
        } else {
            "movie"
        };
        external_urls.push(json!({
            "Name": "TheMovieDb",
            "Url": format!("https://www.themoviedb.org/{tmdb_path}/{tmdb}"),
        }));
    }
    if let Some(imdb) = item
        .imdb_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        provider_ids.insert("Imdb".into(), Value::String(imdb.to_owned()));
        external_urls.push(json!({
            "Name": "IMDb",
            "Url": format!("https://www.imdb.com/title/{imdb}"),
        }));
    }

    let mut image_tags = Map::new();
    let has_poster = if let Some(poster) = item
        .poster_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        image_tags.insert(
            "Primary".into(),
            Value::String(external_item_primary_image_tag(item.id, poster)),
        );
        true
    } else {
        false
    };

    let backdrop_tags: Vec<Value> = item
        .backdrop_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|backdrop| Value::String(external_item_backdrop_image_tag(item.id, backdrop)))
        .into_iter()
        .collect();

    let genres = extract_genre_strings(&item.genres);

    let mut obj = Map::new();
    obj.insert("Name".into(), json!(item.title));
    if let Some(orig) = item
        .original_title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        obj.insert("OriginalTitle".into(), json!(orig));
    }
    obj.insert("ServerId".into(), json!(server_id));
    obj.insert("Id".into(), json!(item.id.to_string()));
    obj.insert("Type".into(), json!(media_type));
    obj.insert("IsFolder".into(), json!(is_folder));
    obj.insert("LocationType".into(), json!("Virtual"));
    if media_type == "Movie" {
        obj.insert("MediaType".into(), json!("Video"));
    }
    obj.insert("MediaSources".into(), json!([]));
    obj.insert("CanDownload".into(), json!(false));
    obj.insert("CanDelete".into(), json!(false));
    obj.insert("PlayAccess".into(), json!("None"));
    obj.insert("ProviderIds".into(), Value::Object(provider_ids));
    if let Some(year) = item.production_year {
        obj.insert("ProductionYear".into(), json!(year));
    }
    if let Some(rating) = item.community_rating {
        obj.insert("CommunityRating".into(), json!(rating));
    }
    if let Some(overview) = item
        .overview
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        obj.insert("Overview".into(), json!(overview));
    }
    obj.insert("Genres".into(), json!(genres));
    obj.insert("ImageTags".into(), Value::Object(image_tags));
    obj.insert("BackdropImageTags".into(), Value::Array(backdrop_tags));
    if has_poster {
        obj.insert("PrimaryImageAspectRatio".into(), json!(2.0 / 3.0));
    }
    if include_user_data {
        obj.insert("UserData".into(), default_user_data_json());
    }

    if is_detail {
        attach_virtual_detail_fields(&mut obj, item, &genres, external_urls);
    }

    Value::Object(obj)
}

fn attach_virtual_detail_fields(
    obj: &mut Map<String, Value>,
    item: &ExternalListItemRow,
    genres: &[String],
    external_urls: Vec<Value>,
) {
    let genre_items: Vec<Value> = genres
        .iter()
        .map(|name| {
            json!({
                "Name": name,
                "Id": emby_app::item_dto::stable_numeric_id(&format!("genre:{name}")),
            })
        })
        .collect();
    obj.insert(
        "Etag".into(),
        json!(stable_tag(&format!(
            "ext-item:{}:{}",
            item.id, item.updated_at
        ))),
    );
    obj.insert("DateCreated".into(), json!(emby_date(item.updated_at)));
    obj.insert("DateModified".into(), json!(emby_date(item.updated_at)));
    obj.insert("SortName".into(), json!(item.title));
    obj.insert("ForcedSortName".into(), json!(item.title));
    obj.insert("ExternalUrls".into(), Value::Array(external_urls));
    obj.insert("GenreItems".into(), Value::Array(genre_items));
    obj.insert("MediaStreams".into(), json!([]));
    obj.insert("People".into(), json!([]));
    obj.insert("Studios".into(), json!([]));
    obj.insert("Tags".into(), json!([]));
    obj.insert("TagItems".into(), json!([]));
    obj.insert("Taglines".into(), json!([]));
    obj.insert("RemoteTrailers".into(), json!([]));
    obj.insert("Chapters".into(), json!([]));
    obj.insert("ProductionLocations".into(), json!([]));
    obj.insert("LockedFields".into(), json!([]));
    obj.insert("LockData".into(), json!(false));
    obj.insert("SupportsSync".into(), json!(false));
    obj.insert("LocalTrailerCount".into(), json!(0));
    obj.insert("PartCount".into(), json!(0));
    obj.insert("DisplayPreferencesId".into(), json!(item.id.to_string()));
    obj.insert("PresentationUniqueKey".into(), json!(item.id.to_string()));
}

pub(crate) async fn virtual_item_detail_json(
    state: &ApiState,
    user_id: Uuid,
    is_admin: bool,
    item_id: i64,
) -> AppResult<Option<Value>> {
    let Some((item, list)) =
        emby_db::repo::external_lists::get_item_by_id(&state.db, item_id).await?
    else {
        return Ok(None);
    };
    if !can_access_external_list_virtual_item(state, user_id, is_admin, &list).await? {
        return Ok(None);
    }
    Ok(Some(build_virtual_external_item_json(
        &state.config.server_id,
        &item,
        true,
        true,
    )))
}
