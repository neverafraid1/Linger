//! Emby response field projection and image-limit shaping.

use emby_dto::base_item::BaseItemDto;
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};

use super::user_data::default_user_data_json;

#[derive(Debug, Clone, Copy)]
pub enum ItemProjection {
    Browse,
    Search,
    ShowBrowse,
    Latest,
    Suggestions,
    Detail,
    Ancestor,
    Person,
}

pub fn project_items(
    items: Vec<BaseItemDto>,
    projection: ItemProjection,
    fields: Option<&str>,
    enable_images: Option<bool>,
) -> Vec<Value> {
    project_items_with_image_options(items, projection, fields, enable_images, None, None)
}

pub fn project_items_with_image_options(
    items: Vec<BaseItemDto>,
    projection: ItemProjection,
    fields: Option<&str>,
    enable_images: Option<bool>,
    enable_image_types: Option<&str>,
    image_type_limit: Option<i32>,
) -> Vec<Value> {
    let honor_image_filter = !matches!(projection, ItemProjection::Detail);
    let requested_image_types = if honor_image_filter && enable_images != Some(false) {
        parse_requested_image_types(enable_image_types)
    } else {
        None
    };
    let mut allowed_cache: HashMap<(String, bool), HashSet<&'static str>> = HashMap::new();
    items
        .into_iter()
        .map(|item| {
            project_item_dto_with_cache(
                item,
                projection,
                fields,
                enable_images,
                requested_image_types.as_ref(),
                image_type_limit,
                &mut allowed_cache,
            )
        })
        .collect()
}

pub fn project_item_dto(
    item: BaseItemDto,
    projection: ItemProjection,
    fields: Option<&str>,
    enable_images: Option<bool>,
) -> Value {
    project_item_dto_with_image_options(item, projection, fields, enable_images, None, None)
}

pub fn project_item_dto_with_image_options(
    item: BaseItemDto,
    projection: ItemProjection,
    fields: Option<&str>,
    enable_images: Option<bool>,
    enable_image_types: Option<&str>,
    image_type_limit: Option<i32>,
) -> Value {
    let honor_image_filter = !matches!(projection, ItemProjection::Detail);
    let requested_image_types = if honor_image_filter && enable_images != Some(false) {
        parse_requested_image_types(enable_image_types)
    } else {
        None
    };
    let mut allowed_cache: HashMap<(String, bool), HashSet<&'static str>> = HashMap::new();
    project_item_dto_with_cache(
        item,
        projection,
        fields,
        enable_images,
        requested_image_types.as_ref(),
        image_type_limit,
        &mut allowed_cache,
    )
}

fn project_item_dto_with_cache(
    item: BaseItemDto,
    projection: ItemProjection,
    fields: Option<&str>,
    enable_images: Option<bool>,
    requested_image_types: Option<&HashSet<String>>,
    image_type_limit: Option<i32>,
    allowed_cache: &mut HashMap<(String, bool), HashSet<&'static str>>,
) -> Value {
    let mut object = match serde_json::to_value(item).unwrap_or_else(|_| json!({})) {
        Value::Object(object) => object,
        _ => Map::new(),
    };
    let item_type = object
        .get("Type")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let include_user_data = object.get("UserData").is_some_and(|value| !value.is_null());
    let honor_image_filter = !matches!(projection, ItemProjection::Detail);
    let cache_key = (item_type.clone(), include_user_data);
    let allowed = allowed_cache.entry(cache_key).or_insert_with(|| {
        let mut keys = projection_keys(projection, fields, &item_type, include_user_data);
        if honor_image_filter && enable_images == Some(false) {
            remove_image_keys(&mut keys);
        }
        keys
    });
    object.retain(|key, _| allowed.contains(key.as_str()));
    ensure_projected_defaults(&mut object, allowed, &item_type);
    apply_projection_overrides(&mut object, projection, &item_type);
    if honor_image_filter && enable_images != Some(false) {
        apply_image_type_options_parsed(&mut object, requested_image_types, image_type_limit);
    }
    if honor_image_filter && enable_images == Some(false) {
        object.retain(|key, _| !is_image_key(key));
    }
    Value::Object(object)
}

pub fn apply_image_options_to_values(
    items: &mut [Value],
    enable_images: Option<bool>,
    enable_image_types: Option<&str>,
    image_type_limit: Option<i32>,
) {
    if enable_images == Some(false) {
        for item in items {
            if let Value::Object(object) = item {
                object.retain(|key, _| !is_image_key(key));
            }
        }
        return;
    }

    let requested_types = parse_requested_image_types(enable_image_types);
    for item in items {
        if let Value::Object(object) = item {
            apply_image_type_options_parsed(object, requested_types.as_ref(), image_type_limit);
        }
    }
}

fn parse_requested_image_types(enable_image_types: Option<&str>) -> Option<HashSet<String>> {
    enable_image_types.map(|raw| {
        raw.split(',')
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(|name| name.to_ascii_lowercase())
            .collect::<HashSet<_>>()
    })
}

pub(super) fn apply_image_type_options_parsed(
    object: &mut Map<String, Value>,
    requested_types: Option<&HashSet<String>>,
    image_type_limit: Option<i32>,
) {
    let limit = image_type_limit.unwrap_or(i32::MAX);

    if limit <= 0 {
        if let Some(tags) = object.get_mut("ImageTags").and_then(Value::as_object_mut) {
            tags.clear();
        }
        clear_image_array(object, "BackdropImageTags");
        clear_image_array(object, "ParentBackdropImageTags");
        remove_direct_image_references(object);
        return;
    }

    if let Some(types) = requested_types {
        if let Some(tags) = object.get_mut("ImageTags").and_then(Value::as_object_mut) {
            tags.retain(|name, _| types.contains(&name.to_ascii_lowercase()));
        }
        if !types.contains("primary") {
            object.remove("PrimaryImageTag");
            object.remove("PrimaryImageItemId");
        }
        if !types.contains("logo") {
            object.remove("ParentLogoImageTag");
            object.remove("ParentLogoItemId");
        }
        if !types.contains("thumb") {
            object.remove("ParentThumbImageTag");
            object.remove("ParentThumbItemId");
        }
        if types.contains("backdrop") {
            truncate_image_array(object, "BackdropImageTags", limit as usize);
            truncate_image_array(object, "ParentBackdropImageTags", limit as usize);
        } else {
            clear_image_array(object, "BackdropImageTags");
            clear_image_array(object, "ParentBackdropImageTags");
            object.remove("ParentBackdropItemId");
        }
    } else {
        truncate_image_array(object, "BackdropImageTags", limit as usize);
        truncate_image_array(object, "ParentBackdropImageTags", limit as usize);
    }
}

pub(super) fn clear_image_array(object: &mut Map<String, Value>, key: &str) {
    if object.contains_key(key) {
        object.insert(key.into(), json!([]));
    }
}

pub(super) fn truncate_image_array(object: &mut Map<String, Value>, key: &str, limit: usize) {
    let Some(values) = object.get_mut(key).and_then(Value::as_array_mut) else {
        return;
    };
    values.truncate(limit);
}

pub(super) fn remove_direct_image_references(object: &mut Map<String, Value>) {
    for key in [
        "PrimaryImageTag",
        "PrimaryImageItemId",
        "ParentBackdropItemId",
        "ParentLogoImageTag",
        "ParentLogoItemId",
        "ParentThumbImageTag",
        "ParentThumbItemId",
    ] {
        object.remove(key);
    }
}

pub(super) fn projection_keys(
    projection: ItemProjection,
    fields: Option<&str>,
    item_type: &str,
    include_user_data: bool,
) -> HashSet<&'static str> {
    let requested = requested_fields(fields);
    let mut keys = HashSet::new();
    add_keys(
        &mut keys,
        &[
            "Name",
            "ServerId",
            "Id",
            "Type",
            "IsFolder",
            "ImageTags",
            "BackdropImageTags",
        ],
    );

    if matches!(projection, ItemProjection::Detail) && item_type == "Person" {
        keys.clear();
        add_keys(
            &mut keys,
            &[
                "Name",
                "ServerId",
                "Id",
                "Etag",
                "DateCreated",
                "DateModified",
                "CanDelete",
                "CanDownload",
                "SortName",
                "ForcedSortName",
                "Overview",
                "PremiereDate",
                "ProductionLocations",
                "ProductionYear",
                "ExternalUrls",
                "Taglines",
                "Type",
                "TagItems",
                "UserData",
                "DisplayPreferencesId",
                "PresentationUniqueKey",
                "PrimaryImageAspectRatio",
                "ImageTags",
                "BackdropImageTags",
                "LockedFields",
                "LockData",
                "RemoteTrailers",
                "ProviderIds",
            ],
        );
        return keys;
    }

    match projection {
        ItemProjection::Browse | ItemProjection::Search | ItemProjection::ShowBrowse => {
            if !requested.is_empty() {
                add_requested_field_keys(&mut keys, &requested);
            }
            add_browse_type_keys(
                &mut keys,
                item_type,
                include_user_data,
                matches!(projection, ItemProjection::ShowBrowse),
            );
            if matches!(projection, ItemProjection::Browse) && item_type == "Episode" {
                keys.remove("RunTimeTicks");
            }
            if matches!(projection, ItemProjection::Search) && item_type == "Series" {
                add_keys(&mut keys, &["ProviderIds", "RunTimeTicks"]);
            }
        }
        ItemProjection::Latest => {
            keys.clear();
            add_keys(
                &mut keys,
                &[
                    "Name",
                    "ServerId",
                    "Id",
                    "Type",
                    "IsFolder",
                    "ImageTags",
                    "BackdropImageTags",
                ],
            );
            if !requested.is_empty() {
                add_requested_field_keys(&mut keys, &requested);
            }
            add_browse_type_keys(&mut keys, item_type, include_user_data, false);
            if item_type == "Series" {
                add_keys(&mut keys, &["EndDate", "RunTimeTicks", "Status"]);
            }
        }
        ItemProjection::Suggestions => {
            keys.clear();
            add_keys(
                &mut keys,
                &[
                    "Name",
                    "ServerId",
                    "Id",
                    "Type",
                    "IsFolder",
                    "ImageTags",
                    "BackdropImageTags",
                    "IndexNumber",
                    "ParentIndexNumber",
                    "ParentBackdropImageTags",
                    "ParentBackdropItemId",
                    "ParentLogoImageTag",
                    "ParentLogoItemId",
                    "ParentThumbImageTag",
                    "ParentThumbItemId",
                    "PremiereDate",
                    "SeasonId",
                    "SeasonName",
                    "SeriesId",
                    "SeriesName",
                    "SeriesPrimaryImageTag",
                    "MediaType",
                ],
            );
            if !requested.is_empty() {
                add_requested_field_keys(&mut keys, &requested);
            }
            if include_user_data {
                keys.insert("UserData");
            }
        }
        ItemProjection::Detail => {
            keys.clear();
            add_keys(
                &mut keys,
                &[
                    "Name",
                    "OriginalTitle",
                    "ServerId",
                    "Id",
                    "Etag",
                    "DateCreated",
                    "DateModified",
                    "CanDelete",
                    "CanDownload",
                    "Container",
                    "MimeType",
                    "Size",
                    "Bitrate",
                    "VideoCodec",
                    "AudioCodec",
                    "AverageFrameRate",
                    "RealFrameRate",
                    "FileName",
                    "SortName",
                    "ForcedSortName",
                    "PremiereDate",
                    "EndDate",
                    "ExternalUrls",
                    "Path",
                    "Overview",
                    "Taglines",
                    "Tags",
                    "CommunityRating",
                    "CriticRating",
                    "OfficialRating",
                    "ProductionLocations",
                    "RunTimeTicks",
                    "ProductionYear",
                    "IndexNumber",
                    "ParentIndexNumber",
                    "ParentId",
                    "Type",
                    "People",
                    "Studios",
                    "GenreItems",
                    "TagItems",
                    "UserData",
                    "ChildCount",
                    "RecursiveItemCount",
                    "DisplayPreferencesId",
                    "PresentationUniqueKey",
                    "Status",
                    "LocalTrailerCount",
                    "AirDays",
                    "AirTime",
                    "DisplayOrder",
                    "SeasonName",
                    "MediaStreams",
                    "PartCount",
                    "MediaSources",
                    "PrimaryImageAspectRatio",
                    "ImageTags",
                    "BackdropImageTags",
                    "ParentBackdropItemId",
                    "ParentBackdropImageTags",
                    "ParentLogoItemId",
                    "ParentLogoImageTag",
                    "ParentThumbItemId",
                    "ParentThumbImageTag",
                    "Chapters",
                    "MediaType",
                    "LockedFields",
                    "LockData",
                    "Width",
                    "Height",
                    "SeriesId",
                    "SeasonId",
                    "SeriesName",
                    "SeriesPrimaryImageTag",
                    "SupportsSync",
                    "RemoteTrailers",
                    "ProviderIds",
                    "Genres",
                    "IsFolder",
                ],
            );
            if !requested.is_empty() {
                add_requested_field_keys(&mut keys, &requested);
            }
        }
        ItemProjection::Ancestor => {
            keys.clear();
            add_keys(
                &mut keys,
                &[
                    "Name",
                    "ServerId",
                    "Id",
                    "Etag",
                    "DateCreated",
                    "DateModified",
                    "CanDelete",
                    "CanDownload",
                    "FileName",
                    "SortName",
                    "ForcedSortName",
                    "PremiereDate",
                    "EndDate",
                    "ExternalUrls",
                    "Path",
                    "Overview",
                    "Taglines",
                    "ProductionYear",
                    "IndexNumber",
                    "ParentId",
                    "Type",
                    "ProviderIds",
                    "IsFolder",
                    "RemoteTrailers",
                    "Tags",
                    "DisplayPreferencesId",
                    "PresentationUniqueKey",
                    "PrimaryImageAspectRatio",
                    "ImageTags",
                    "BackdropImageTags",
                    "ParentBackdropItemId",
                    "ParentBackdropImageTags",
                    "ParentLogoItemId",
                    "ParentLogoImageTag",
                    "ParentThumbItemId",
                    "ParentThumbImageTag",
                    "LockedFields",
                    "LockData",
                    "SeriesId",
                    "SeriesName",
                    "SeriesPrimaryImageTag",
                ],
            );
        }
        ItemProjection::Person => {
            keys.clear();
            add_keys(
                &mut keys,
                &[
                    "Name",
                    "ServerId",
                    "Id",
                    "Type",
                    "ImageTags",
                    "BackdropImageTags",
                ],
            );
            if requested.contains("providerids") {
                keys.insert("ProviderIds");
            }
            if requested.contains("externalurls") {
                keys.insert("ExternalUrls");
            }
            if requested.contains("datecreated") {
                keys.insert("DateCreated");
            }
            if requested.contains("primaryimageaspectratio") {
                keys.insert("PrimaryImageAspectRatio");
            }
        }
    }
    normalize_projection_keys(&mut keys, item_type);
    keys
}

pub(super) fn add_browse_type_keys(
    keys: &mut HashSet<&'static str>,
    item_type: &str,
    include_user_data: bool,
    include_episode_premiere_date: bool,
) {
    if include_user_data {
        keys.insert("UserData");
    }
    match item_type {
        "Movie" | "Video" | "Trailer" => {
            // The list projection carries only playback essentials by
            // default. Emby returns parent/provider/presentation identity
            // fields only when the caller explicitly includes them in
            // `Fields`.
            add_keys(keys, &["MediaType", "RunTimeTicks"]);
        }
        "Episode" => {
            add_keys(
                keys,
                &[
                    "MediaType",
                    "IndexNumber",
                    "ParentIndexNumber",
                    "ParentBackdropImageTags",
                    "ParentBackdropItemId",
                    "ParentLogoImageTag",
                    "ParentLogoItemId",
                    "SeasonId",
                    "SeasonName",
                    "SeriesId",
                    "SeriesName",
                    "SeriesPrimaryImageTag",
                ],
            );
            add_keys(keys, &["ParentThumbImageTag", "ParentThumbItemId"]);
            if include_episode_premiere_date {
                add_keys(keys, &["PremiereDate", "RunTimeTicks"]);
            }
            keys.remove("PrimaryImageAspectRatio");
        }
        "Season" => {
            add_keys(
                keys,
                &[
                    "IndexNumber",
                    "ParentBackdropImageTags",
                    "ParentBackdropItemId",
                    "ParentLogoImageTag",
                    "ParentLogoItemId",
                    "SeriesId",
                    "SeriesName",
                    "SeriesPrimaryImageTag",
                ],
            );
            add_keys(keys, &["ParentThumbImageTag", "ParentThumbItemId"]);
        }
        "Series" => {
            keys.insert("AirDays");
        }
        _ => {}
    }
}

pub(super) fn requested_fields(fields: Option<&str>) -> HashSet<String> {
    fields
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|field| !field.is_empty())
        .map(|field| field.to_ascii_lowercase())
        .collect()
}

pub(super) fn add_requested_field_keys(
    keys: &mut HashSet<&'static str>,
    requested: &HashSet<String>,
) {
    for field in requested {
        match field.as_str() {
            "mediasources" => {
                keys.insert("MediaSources");
                keys.insert("Size");
                keys.insert("Container");
                keys.insert("RunTimeTicks");
                keys.insert("Bitrate");
            }
            "mediastreams" => {
                keys.insert("MediaStreams");
                keys.insert("MediaSources");
                keys.insert("Size");
                keys.insert("Container");
                keys.insert("RunTimeTicks");
                keys.insert("Bitrate");
            }
            "path" => {
                keys.insert("Path");
            }
            "basicsyncinfo" => {
                keys.insert("SupportsSync");
            }
            "chapters" => {
                keys.insert("Chapters");
            }
            "overview" => {
                keys.insert("Overview");
            }
            "primaryimageaspectratio" => {
                keys.insert("PrimaryImageAspectRatio");
            }
            "genres" => add_keys(keys, &["Genres", "GenreItems"]),
            "people" => {
                keys.insert("People");
            }
            "providerids" => {
                keys.insert("ProviderIds");
            }
            "datecreated" => {
                keys.insert("DateCreated");
            }
            "datemodified" => {
                keys.insert("DateModified");
            }
            "etag" => {
                keys.insert("Etag");
            }
            "originaltitle" => {
                keys.insert("OriginalTitle");
            }
            "guid" => {
                keys.insert("Guid");
            }
            "videocodec" => {
                keys.insert("VideoCodec");
            }
            "audiocodec" => {
                keys.insert("AudioCodec");
            }
            "averageframerate" => {
                keys.insert("AverageFrameRate");
            }
            "realframerate" => {
                keys.insert("RealFrameRate");
            }
            "displayorder" => {
                keys.insert("DisplayOrder");
            }
            "airdays" => {
                keys.insert("AirDays");
            }
            "airtime" => {
                keys.insert("AirTime");
            }
            "filename" => {
                keys.insert("FileName");
            }
            "sortname" => {
                keys.insert("SortName");
            }
            "forcedsortname" => {
                keys.insert("ForcedSortName");
            }
            "productionyear" => {
                keys.insert("ProductionYear");
            }
            "productionlocations" => {
                keys.insert("ProductionLocations");
            }
            "enddate" => {
                keys.insert("EndDate");
            }
            "status" => {
                keys.insert("Status");
            }
            "officialrating" => {
                keys.insert("OfficialRating");
            }
            "candelete" => {
                keys.insert("CanDelete");
            }
            "candownload" => {
                keys.insert("CanDownload");
            }
            "communityrating" => {
                keys.insert("CommunityRating");
            }
            "criticrating" => {
                keys.insert("CriticRating");
            }
            "recursiveitemcount" => {
                keys.insert("RecursiveItemCount");
            }
            "childcount" => {
                keys.insert("ChildCount");
            }
            "externalurls" => {
                keys.insert("ExternalUrls");
            }
            "taglines" | "tagline" => {
                keys.insert("Taglines");
            }
            "tags" => {
                keys.insert("Tags");
                keys.insert("TagItems");
            }
            "studios" => {
                keys.insert("Studios");
            }
            "genreitems" => {
                keys.insert("GenreItems");
            }
            "tagitems" => {
                keys.insert("TagItems");
            }
            "parentid" => {
                keys.insert("ParentId");
            }
            "indexnumber" => {
                keys.insert("IndexNumber");
            }
            "parentindexnumber" => {
                keys.insert("ParentIndexNumber");
            }
            "seriesid" => {
                keys.insert("SeriesId");
            }
            "seriesname" => {
                keys.insert("SeriesName");
            }
            "seasonid" => {
                keys.insert("SeasonId");
            }
            "seasonname" => {
                keys.insert("SeasonName");
            }
            "seriesprimaryimagetag" => {
                keys.insert("SeriesPrimaryImageTag");
            }
            "parentbackdropitemid" => {
                keys.insert("ParentBackdropItemId");
            }
            "parentbackdropimagetags" => {
                keys.insert("ParentBackdropImageTags");
            }
            "premieredate" => {
                keys.insert("PremiereDate");
            }
            "runtime" | "runtimeticks" => {
                keys.insert("RunTimeTicks");
            }
            "width" => {
                keys.insert("Width");
            }
            "height" => {
                keys.insert("Height");
            }
            "container" => {
                keys.insert("Container");
            }
            "size" => {}
            "bitrate" => {
                keys.insert("Bitrate");
            }
            "partcount" => {
                keys.insert("PartCount");
            }
            "localtrailercount" => {
                keys.insert("LocalTrailerCount");
            }
            "remotetrailers" => {
                keys.insert("RemoteTrailers");
            }
            "displaypreferencesid" => {
                keys.insert("DisplayPreferencesId");
            }
            "presentationuniquekey" => {
                keys.insert("PresentationUniqueKey");
            }
            "lockedfields" => {
                keys.insert("LockedFields");
            }
            "lockdata" => {
                keys.insert("LockData");
            }
            "supportssync" => {
                keys.insert("SupportsSync");
            }
            "userdata" => {
                keys.insert("UserData");
            }
            _ => {}
        }
    }
}

pub(super) fn add_keys(keys: &mut HashSet<&'static str>, names: &[&'static str]) {
    keys.extend(names.iter().copied());
}

pub(super) fn normalize_projection_keys(keys: &mut HashSet<&'static str>, item_type: &str) {
    if item_type != "Series" {
        keys.remove("AirDays");
        keys.remove("AirTime");
        keys.remove("Status");
        keys.remove("DisplayOrder");
    }
    if !matches!(item_type, "Series" | "Person") {
        keys.remove("EndDate");
    }
    if item_type == "Series" {
        keys.remove("ParentBackdropImageTags");
        keys.remove("ParentBackdropItemId");
        keys.remove("ParentLogoImageTag");
        keys.remove("ParentLogoItemId");
        keys.remove("ParentThumbImageTag");
        keys.remove("ParentThumbItemId");
        keys.remove("SeriesPrimaryImageTag");
    }
    if !matches!(item_type, "Series" | "Season" | "BoxSet" | "Playlist") {
        keys.remove("RecursiveItemCount");
        keys.remove("ChildCount");
    }
    if matches!(item_type, "Series" | "Season") {
        keys.remove("Chapters");
        keys.remove("MediaSources");
        keys.remove("MediaStreams");
        keys.remove("Size");
    }
    if item_type == "Season" && keys.contains("RecursiveItemCount") {
        keys.insert("ChildCount");
    }
}

pub(super) fn is_video_like(item_type: &str) -> bool {
    matches!(item_type, "Movie" | "Episode" | "Video" | "Trailer")
}

pub(super) fn is_image_key(key: &str) -> bool {
    matches!(
        key,
        "ImageTags"
            | "BackdropImageTags"
            | "PrimaryImageAspectRatio"
            | "PrimaryImageTag"
            | "PrimaryImageItemId"
            | "ParentPrimaryImageTag"
            | "ParentPrimaryImageItemId"
            | "ParentBackdropImageTags"
            | "ParentBackdropItemId"
            | "ParentLogoImageTag"
            | "ParentLogoItemId"
            | "ParentThumbImageTag"
            | "ParentThumbItemId"
            | "SeriesPrimaryImageTag"
    )
}

pub(super) fn remove_image_keys(keys: &mut HashSet<&'static str>) {
    keys.retain(|key| !is_image_key(key));
}

pub(super) fn ensure_projected_defaults(
    object: &mut Map<String, Value>,
    allowed: &HashSet<&'static str>,
    item_type: &str,
) {
    for key in allowed {
        if object.contains_key(*key) {
            continue;
        }
        let value = match *key {
            "ImageTags" => json!({}),
            "BackdropImageTags" | "AirDays" | "ExternalUrls" | "RemoteTrailers" | "Taglines"
            | "Chapters" | "People" | "Genres" | "GenreItems" | "Studios" | "TagItems"
            | "MediaSources" | "MediaStreams" | "LockedFields" => json!([]),
            "UserData" => default_user_data_json(),
            "IsFolder" => json!(item_type == "Series" || item_type == "Season"),
            "LockData" => json!(false),
            "LocalTrailerCount" => json!(0),
            "FileName" => object
                .get("Name")
                .cloned()
                .unwrap_or_else(|| Value::String(String::new())),
            "Path" => Value::String(String::new()),
            "PrimaryImageAspectRatio" => {
                json!(if item_type == "Episode" {
                    16.0 / 9.0
                } else {
                    2.0 / 3.0
                })
            }
            "ProviderIds" => json!({}),
            "RecursiveItemCount" | "ChildCount" => json!(0),
            // Emby preserves this field as JSON null for stream-backed items
            // whose remote source has no known byte length.
            "Size" => Value::Null,
            "MediaType" if is_video_like(item_type) => json!("Video"),
            _ => continue,
        };
        object.insert((*key).to_string(), value);
    }
}

pub(super) fn apply_projection_overrides(
    object: &mut Map<String, Value>,
    projection: ItemProjection,
    item_type: &str,
) {
    if matches!(projection, ItemProjection::Ancestor) && matches!(item_type, "Season" | "Series") {
        object.insert("CanDelete".into(), Value::Bool(true));
    }
}
