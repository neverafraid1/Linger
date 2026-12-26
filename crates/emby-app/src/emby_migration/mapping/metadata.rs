use super::*;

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

fn metadata_fields(source_item: &Value) -> MediaItemUpdate {
    MediaItemUpdate {
        original_title: string_field(source_item, "OriginalTitle"),
        sort_name: string_field(source_item, "SortName"),
        overview: string_field(source_item, "Overview"),
        tagline: extract_tagline(source_item),
        production_year: i32_field(source_item, "ProductionYear"),
        community_rating: f32_field(source_item, "CommunityRating"),
        official_rating: string_field(source_item, "OfficialRating"),
        premiere_date: date_field(source_item, "PremiereDate"),
        end_date: date_field(source_item, "EndDate"),
        provider_ids: source_item.get("ProviderIds").cloned(),
        genres: source_item.get("Genres").cloned(),
        studios: source_item.get("Studios").cloned(),
        tags: source_item.get("Tags").cloned(),
        external_urls: source_item.get("ExternalUrls").cloned(),
        remote_trailers: source_item.get("RemoteTrailers").cloned(),
        locked_fields: source_item.get("LockedFields").cloned(),
        ..Default::default()
    }
}

pub(super) fn build_migrated_metadata(
    source_item: &Value,
    source_server_id: &str,
    name: String,
) -> items::MediaItemInsert {
    let fields = metadata_fields(source_item);
    let array = |value: Option<Value>| value.filter(Value::is_array).unwrap_or_else(|| json!([]));
    items::MediaItemInsert {
        sort_name: fields.sort_name.or_else(|| Some(name.to_lowercase())),
        name,
        original_title: fields.original_title,
        production_year: fields.production_year,
        community_rating: fields.community_rating,
        official_rating: fields.official_rating,
        date_created: date_field(source_item, "DateCreated").unwrap_or_else(Utc::now),
        date_modified: Some(Utc::now()),
        premiere_date: fields.premiere_date,
        end_date: fields.end_date,
        overview: fields.overview,
        tagline: fields.tagline,
        provider_ids: fields
            .provider_ids
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({})),
        genres: array(fields.genres),
        studios: array(fields.studios),
        tags: array(fields.tags),
        external_urls: array(fields.external_urls),
        remote_trailers: array(fields.remote_trailers),
        locked_fields: array(fields.locked_fields),
        extra_data: Value::Object(build_item_extra_data(source_item, source_server_id)),
        ..items::MediaItemInsert::empty_json_defaults()
    }
}

pub(in crate::emby_migration) struct MetadataTarget {
    pub(in crate::emby_migration) id: i64,
    pub(in crate::emby_migration) hierarchy: bool,
    pub(in crate::emby_migration) season_number: Option<i32>,
}

pub(in crate::emby_migration) async fn import_source_item(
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
        run_time_ticks: i64_field(source_item, "RunTimeTicks"),
        index_number: i32_field(source_item, "IndexNumber"),
        parent_index_number: i32_field(source_item, "ParentIndexNumber").or(target.season_number),
        people: Some(people),
        extra_data: Some(Value::Object(extra_data)),
        ..metadata_fields(source_item)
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
