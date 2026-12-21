//! GenresService + PersonsService + StudiosService + OfficialRatingService route handlers.

use axum::{
    Json, Router,
    body::Body,
    extract::{Extension, Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use emby_core::error::{AppError, AppResult};
use emby_db::repo::items::{SortDirection, SortSpec};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::Digest;
use std::collections::{BTreeMap, HashMap};
use std::time::Duration;
#[cfg(test)]
use std::{io::Cursor, path::PathBuf};

use crate::middleware::auth::AuthenticatedUser;
use crate::middleware::public_ids::resolve_optional_parent_id;
use crate::routes::access::{parse_emby_query_user_id, visible_library_ids};
use crate::routes::images::{
    ImageQuery, format_to_mime, not_modified_image_response, quoted_etag,
    read_image_source_for_render, render_cached_stored_image, serve_person_image,
};
use crate::routes::items::{
    ItemProjection, attach_user_data, default_user_data_json, find_person_item_dto_for_user,
    person_record_from_stored, person_record_to_dto, project_item_dto,
};
use crate::routes::library::emby_date;
use crate::state::ApiState;
use uuid::Uuid;

pub fn router() -> Router<ApiState> {
    Router::new()
        .route("/Genres", get(list_genres))
        .route("/Genres/{name}", get(get_genre))
        .route(
            "/Genres/{name}/Images/{image_type}",
            get(get_genre_image).head(head_genre_image),
        )
        .route(
            "/Genres/{name}/Images/{image_type}/{index}",
            get(get_genre_image_by_index).head(head_genre_image_by_index),
        )
        .route("/Persons", get(list_persons))
        .route("/Persons/{name}", get(get_person))
        .route(
            "/Persons/{name}/Images/{image_type}",
            get(get_person_image).head(head_person_image),
        )
        .route(
            "/Persons/{name}/Images/{image_type}/{index}",
            get(get_person_image_by_index).head(head_person_image_by_index),
        )
        .route("/Studios", get(list_studios))
        .route("/Studios/{name}", get(get_studio))
        .route(
            "/Studios/{name}/Images/{image_type}",
            get(get_studio_image).head(head_studio_image),
        )
        .route(
            "/Studios/{name}/Images/{image_type}/{index}",
            get(get_studio_image_by_index).head(head_studio_image_by_index),
        )
        .route("/OfficialRatings", get(list_official_ratings))
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct TaxonomyQuery {
    #[serde(alias = "userId", alias = "userid", alias = "UserID")]
    user_id: Option<String>,
    #[serde(alias = "parentId", alias = "parentid", alias = "ParentID")]
    parent_id: Option<String>,
    #[serde(alias = "recursive")]
    recursive: Option<bool>,
    #[serde(alias = "startIndex", alias = "startindex")]
    #[serde(deserialize_with = "crate::query::empty_i64_as_none")]
    start_index: Option<i64>,
    #[serde(alias = "limit")]
    #[serde(deserialize_with = "crate::query::empty_i64_as_none")]
    limit: Option<i64>,
    #[serde(alias = "fields")]
    fields: Option<String>,
    #[serde(alias = "includeItemTypes", alias = "includeitemtypes")]
    include_item_types: Option<String>,
    #[serde(alias = "searchTerm", alias = "searchterm")]
    search_term: Option<String>,
    #[serde(alias = "filters")]
    filters: Option<String>,
    #[serde(alias = "isFavorite", alias = "isfavorite")]
    is_favorite: Option<bool>,
    #[serde(alias = "sortBy", alias = "sortby")]
    sort_by: Option<String>,
    #[serde(alias = "sortOrder", alias = "sortorder")]
    sort_order: Option<String>,
}

pub(crate) fn taxonomy_id(kind: &str, name: &str) -> String {
    let mut hash = 0xcbf29ce484222325u64;
    for byte in kind.bytes().chain([b':']).chain(name.bytes()) {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

fn taxonomy_item(kind: &str, name: &str, server_id: &str, include_user_data: bool) -> Value {
    let mut item = json!({
        "Name": name,
        "Id": taxonomy_id(kind, name),
        "ServerId": server_id,
        "Type": kind,
        "ImageTags": {},
        "BackdropImageTags": [],
    });
    if include_user_data {
        item["UserData"] = default_user_data_json();
    }
    item
}

#[derive(Clone, Copy)]
enum TaxonomyValueKind {
    Genres,
    Studios,
    People,
}

struct PagedTaxonomyValues {
    items: Vec<String>,
    total: usize,
}

type GenreRow = emby_db::repo::taxonomy::GenreRow;

fn db_taxonomy_kind(kind: TaxonomyValueKind) -> emby_db::repo::taxonomy::TaxonomyKind {
    match kind {
        TaxonomyValueKind::Genres => emby_db::repo::taxonomy::TaxonomyKind::Genres,
        TaxonomyValueKind::Studios => emby_db::repo::taxonomy::TaxonomyKind::Studios,
        TaxonomyValueKind::People => emby_db::repo::taxonomy::TaxonomyKind::People,
    }
}

/// Return the small, de-duplicated taxonomy set directly from PostgreSQL.
/// The previous path transferred every media row and its JSON arrays to Rust
/// before de-duplicating, which does not scale with a large library.
async fn taxonomy_values_for_query(
    state: &ApiState,
    q: &TaxonomyQuery,
    auth: &AuthenticatedUser,
    kind: TaxonomyValueKind,
) -> AppResult<Vec<String>> {
    let cache_kind = match kind {
        TaxonomyValueKind::Genres => "genres",
        TaxonomyValueKind::Studios => "studios",
        TaxonomyValueKind::People => "people",
    };
    let include_types = q.include_item_types.as_deref().map(parse_csv_lowercase);
    let parent_id = resolve_optional_parent_id(&state.inner, q.parent_id.as_deref()).await?;
    let policy_user_id = taxonomy_user_id(auth, q.user_id.as_deref())?;
    let visible = visible_library_ids(state, policy_user_id).await?;
    let mut cache_library_ids = visible.clone();
    cache_library_ids.sort_unstable();
    let mut cache_types = include_types.clone().unwrap_or_default();
    cache_types.sort();
    // Genre and studio aggregation expands every matching JSONB metadata
    // array. The resulting set is small, but the query is O(catalogue size),
    // so cache the complete scoped value set before API paging/search is
    // applied. This mirrors the existing cached People taxonomy path.
    let cache_key = format!(
        "taxonomy-values:{cache_kind}:libraries={}:parent={}:recursive={}:types={}",
        hex::encode(sha2::Sha256::digest(
            cache_library_ids
                .iter()
                .flat_map(|id| id.as_bytes().iter().copied())
                .collect::<Vec<u8>>(),
        )),
        parent_id.map(|id| id.to_string()).unwrap_or_default(),
        q.recursive.unwrap_or(true),
        cache_types.join(","),
    );
    if let Some(values) = cached_taxonomy_values(state, policy_user_id, &cache_key).await {
        return Ok(values);
    }
    let cache_lock = state.media_read_cache_lock(cache_key.clone()).await;
    let _cache_lock_guard = cache_lock.lock().await;
    if let Some(values) = cached_taxonomy_values(state, policy_user_id, &cache_key).await {
        return Ok(values);
    }
    let values = emby_db::repo::taxonomy::list_values(
        &state.db,
        db_taxonomy_kind(kind),
        &video_item_types(),
        &visible,
        include_types.as_deref(),
        parent_id,
        q.recursive.unwrap_or(true),
    )
    .await?;
    state
        .cache_user_media_read_json(
            policy_user_id,
            &cache_key,
            &json!({ "Items": &values }),
            Duration::from_secs(30),
        )
        .await;
    Ok(values)
}

async fn cached_taxonomy_values(
    state: &ApiState,
    user_id: Uuid,
    cache_key: &str,
) -> Option<Vec<String>> {
    state
        .cached_user_media_read_json(user_id, cache_key)
        .await?
        .get("Items")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
}

fn taxonomy_user_id(auth: &AuthenticatedUser, requested: Option<&str>) -> AppResult<Uuid> {
    let policy_user_id = parse_emby_query_user_id(requested)?.unwrap_or(auth.user_id);
    if !auth.is_admin && policy_user_id != auth.user_id {
        return Err(emby_core::error::AppError::Forbidden(
            "Cannot access another user's taxonomy".into(),
        ));
    }
    Ok(policy_user_id)
}

fn has_explicit_query_user_id(query: &TaxonomyQuery) -> bool {
    query
        .user_id
        .as_deref()
        .is_some_and(|value| !value.is_empty())
}

fn taxonomy_result(values: Vec<String>, q: &TaxonomyQuery, kind: &str, server_id: &str) -> Value {
    let page = paged_taxonomy_values(values, q);
    let items: Vec<Value> = page
        .items
        .iter()
        .map(|name| taxonomy_item(kind, name, server_id, has_explicit_query_user_id(q)))
        .collect();
    json!({
        "Items": items,
        "TotalRecordCount": page.total,
    })
}

async fn genre_taxonomy_result(
    state: &ApiState,
    values: Vec<String>,
    q: &TaxonomyQuery,
) -> AppResult<Value> {
    let page = paged_taxonomy_values(values, q);
    let records = ensure_genre_rows(state, &page.items).await?;
    // Generating a composite poster requires scanning candidate artwork and
    // decoding image files.  Do it only when that genre is opened/requested,
    // never in the latency-sensitive taxonomy listing.
    let primary_tags = genre_primary_tags(state, records.iter().map(|record| record.id)).await?;
    let items = records
        .into_iter()
        .map(|record| {
            let mut image_tags = serde_json::Map::new();
            if let Some(tag) = primary_tags.get(&record.id) {
                image_tags.insert("Primary".into(), Value::String(tag.clone()));
            }
            let mut item = json!({
                "Name": record.name,
                "Id": record.id.to_string(),
                "ServerId": state.config.server_id,
                "Type": "Genre",
                "ImageTags": image_tags,
                "BackdropImageTags": [],
            });
            if has_explicit_query_user_id(q) {
                item["UserData"] = default_user_data_json();
            }
            item
        })
        .collect::<Vec<_>>();
    Ok(json!({
        "Items": items,
        "TotalRecordCount": page.total,
    }))
}

async fn ensure_genre_rows(state: &ApiState, names: &[String]) -> AppResult<Vec<GenreRow>> {
    if names.is_empty() {
        return Ok(Vec::new());
    }

    // A genre page commonly contains dozens of names.  Do not turn that
    // read-heavy browse request into one upsert per name (and a pointless
    // update for every existing row).  The UUID is deterministic per
    // case-insensitive genre name, so inserts can be safely coalesced and
    // the follow-up read preserves the requested presentation order.
    let ids: Vec<Uuid> = names.iter().map(|name| genre_owner_id(name)).collect();
    emby_db::repo::taxonomy::ensure_genre_rows(&state.db, &ids, names).await
}

fn genre_owner_id(name: &str) -> Uuid {
    const NAMESPACE: Uuid = Uuid::from_bytes([
        0x47, 0x65, 0x6e, 0x72, 0x65, 0x49, 0x6d, 0x61, 0x67, 0x65, 0x4f, 0x77, 0x6e, 0x65, 0x72,
        0x31,
    ]);
    Uuid::new_v5(&NAMESPACE, name.to_ascii_lowercase().as_bytes())
}

async fn genre_primary_tags<I>(state: &ApiState, ids: I) -> AppResult<HashMap<Uuid, String>>
where
    I: IntoIterator<Item = Uuid>,
{
    let ids = ids.into_iter().collect::<Vec<_>>();
    let rows =
        emby_db::repo::images::list_owner_primary_tags(&state.db, "Genre", &ids, true).await?;
    Ok(rows.into_iter().collect())
}

#[cfg(test)]
fn build_auto_genre_poster(paths: Vec<PathBuf>) -> AppResult<Option<(Vec<u8>, Vec<usize>)>> {
    let mut tiles = Vec::with_capacity(4);
    let mut source_indexes = Vec::with_capacity(4);
    for (index, path) in paths.into_iter().enumerate() {
        let Ok(source) = image::open(path) else {
            continue;
        };
        let source = source.to_rgb8();
        let (width, height) = source.dimensions();
        let side = width.min(height);
        let left = (width - side) / 2;
        let top = (height - side) / 2;
        tiles.push(image::imageops::crop_imm(&source, left, top, side, side).to_image());
        source_indexes.push(index);
        if tiles.len() == 4 {
            break;
        }
    }
    if tiles.is_empty() {
        return Ok(None);
    }

    let mut canvas = image::RgbImage::new(600, 600);
    // Emby keeps a 2x2 genre image even when the library only has one to
    // three suitable posters. Repeat the available artwork in source order;
    // `source_indexes` intentionally stays unique for cache invalidation.
    for index in 0..4 {
        let crop = &tiles[index % tiles.len()];
        let tile = image::imageops::resize(crop, 300, 300, image::imageops::FilterType::Lanczos3);
        let x = if index % 2 == 0 { 0 } else { 300 };
        let y = if index < 2 { 0 } else { 300 };
        image::imageops::replace(&mut canvas, &tile, x, y);
    }
    let mut output = Cursor::new(Vec::new());
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut output, 90)
        .encode_image(&image::DynamicImage::ImageRgb8(canvas))
        .map_err(|error| AppError::InternalError(format!("Cannot encode genre poster: {error}")))?;
    Ok(Some((output.into_inner(), source_indexes)))
}

async fn ensure_visible_genre(
    state: &ApiState,
    auth: &AuthenticatedUser,
    requested_name: &str,
    q: &TaxonomyQuery,
) -> AppResult<GenreRow> {
    let name = taxonomy_values_for_query(state, q, auth, TaxonomyValueKind::Genres)
        .await?
        .into_iter()
        .find(|name| name.eq_ignore_ascii_case(requested_name))
        .ok_or_else(|| AppError::PlainText {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: "Object reference not set to an instance of an object.".into(),
        })?;
    ensure_genre_rows(state, &[name])
        .await?
        .into_iter()
        .next()
        .ok_or_else(|| AppError::InternalError("Genre record was not created".into()))
}

async fn visible_taxonomy_value(
    state: &ApiState,
    auth: &AuthenticatedUser,
    requested_name: &str,
    kind: TaxonomyValueKind,
    q: &TaxonomyQuery,
) -> AppResult<(String, chrono::DateTime<chrono::Utc>)> {
    let include_types = q.include_item_types.as_deref().map(parse_csv_lowercase);
    let parent_id = resolve_optional_parent_id(&state.inner, q.parent_id.as_deref()).await?;
    let visible = visible_library_ids(state, taxonomy_user_id(auth, q.user_id.as_deref())?).await?;
    let found = emby_db::repo::taxonomy::find_visible_value(
        &state.db,
        db_taxonomy_kind(kind),
        &visible,
        &video_item_types(),
        include_types.as_deref(),
        parent_id,
        q.recursive.unwrap_or(true),
        requested_name,
    )
    .await?
    .ok_or_else(taxonomy_detail_not_found)?;
    Ok(found)
}

fn taxonomy_detail_not_found() -> AppError {
    AppError::PlainText {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: "Object reference not set to an instance of an object.".into(),
    }
}

fn taxonomy_detail_etag(kind: &str, name: &str, date_modified: &str) -> String {
    format!(
        "{}{}",
        taxonomy_id(kind, &format!("{name}:{date_modified}:etag")),
        taxonomy_id(kind, &format!("{name}:presentation")),
    )
}

fn taxonomy_detail_item(
    mut item: Value,
    kind: &str,
    name: &str,
    server_id: &str,
    created_at: chrono::DateTime<chrono::Utc>,
    date_modified: chrono::DateTime<chrono::Utc>,
    include_user_data: bool,
) -> Value {
    let created_at = emby_date(created_at);
    let date_modified = emby_date(date_modified);
    let fallback_id = taxonomy_id(kind, name);
    let object = item
        .as_object_mut()
        .expect("taxonomy detail item must be an object");
    let id = object
        .get("Id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .unwrap_or(&fallback_id)
        .to_string();

    object.insert("Name".into(), Value::String(name.to_string()));
    object.insert("Id".into(), Value::String(id.clone()));
    object.insert("ServerId".into(), Value::String(server_id.to_string()));
    object.insert("Type".into(), Value::String(kind.to_string()));
    object.entry("ImageTags").or_insert_with(|| json!({}));
    object
        .entry("BackdropImageTags")
        .or_insert_with(|| json!([]));
    object.insert("CanDelete".into(), Value::Bool(false));
    object.insert("CanDownload".into(), Value::Bool(false));
    object.insert("DateCreated".into(), Value::String(created_at));
    object.insert("DateModified".into(), Value::String(date_modified.clone()));
    object.insert(
        "DisplayPreferencesId".into(),
        Value::String(format!(
            "{}{}",
            taxonomy_id(kind, &id),
            taxonomy_id(kind, "display")
        )),
    );
    object.insert(
        "PresentationUniqueKey".into(),
        Value::String(format!(
            "{}{}",
            taxonomy_id(kind, &format!("{name}:presentation")),
            taxonomy_id(kind, &id)
        )),
    );
    object.insert(
        "Etag".into(),
        Value::String(taxonomy_detail_etag(kind, name, &date_modified)),
    );
    object.insert("ForcedSortName".into(), Value::String(name.to_string()));
    object.insert("SortName".into(), Value::String(name.to_string()));
    object.insert("LockData".into(), Value::Bool(false));
    object.insert("LockedFields".into(), json!([]));
    object.entry("ProviderIds").or_insert_with(|| json!({}));
    object.entry("ExternalUrls").or_insert_with(|| json!([]));
    object.entry("RemoteTrailers").or_insert_with(|| json!([]));
    object.entry("Taglines").or_insert_with(|| json!([]));
    if include_user_data {
        object.insert("UserData".into(), default_user_data_json());
    } else {
        object.remove("UserData");
    }
    object.remove("SupportsSync");

    const COMMON_KEYS: &[&str] = &[
        "BackdropImageTags",
        "CanDelete",
        "CanDownload",
        "DateCreated",
        "DateModified",
        "DisplayPreferencesId",
        "Etag",
        "ExternalUrls",
        "ForcedSortName",
        "Id",
        "ImageTags",
        "LockData",
        "LockedFields",
        "Name",
        "PresentationUniqueKey",
        "ProviderIds",
        "RemoteTrailers",
        "ServerId",
        "SortName",
        "Taglines",
        "Type",
        "UserData",
    ];
    const PERSON_KEYS: &[&str] = &[
        "Overview",
        "PremiereDate",
        "PrimaryImageAspectRatio",
        "ProductionLocations",
        "ProductionYear",
    ];
    object.retain(|key, _| {
        COMMON_KEYS.contains(&key.as_str())
            || (kind == "Person" && PERSON_KEYS.contains(&key.as_str()))
    });
    item
}

pub(crate) async fn genre_owner_by_id(state: &ApiState, id: Uuid) -> AppResult<Option<String>> {
    emby_db::repo::taxonomy::get_genre_name_by_id(&state.db, id).await
}

pub(crate) async fn clear_genre_auto_primary(state: &ApiState, id: Uuid) -> AppResult<()> {
    emby_db::repo::taxonomy::clear_genre_auto_primary(&state.db, id).await
}

fn paged_taxonomy_values(values: Vec<String>, q: &TaxonomyQuery) -> PagedTaxonomyValues {
    let search = q
        .search_term
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_ascii_lowercase);
    let mut unique = BTreeMap::<String, String>::new();
    for value in values {
        let value = value.trim();
        if value.is_empty() {
            continue;
        }
        if search
            .as_ref()
            .is_some_and(|term| !value.to_ascii_lowercase().contains(term))
        {
            continue;
        }
        unique
            .entry(value.to_ascii_lowercase())
            .or_insert_with(|| value.to_string());
    }
    let mut all_values: Vec<String> = unique.into_values().collect();
    if SortDirection::parse_first(q.sort_order.as_deref()).is_descending() {
        all_values.reverse();
    }
    let total = all_values.len();
    let start = q.start_index.unwrap_or(0).max(0) as usize;
    let limit = q
        .limit
        .unwrap_or_else(|| all_values.len().saturating_sub(start) as i64)
        .max(0) as usize;
    PagedTaxonomyValues {
        items: all_values.into_iter().skip(start).take(limit).collect(),
        total,
    }
}

/// Page the high-cardinality People taxonomy in PostgreSQL. Other taxonomy
/// kinds are intentionally kept on the small shared helper above, while an
/// actor list can contain tens of thousands of names even when a client asks
/// for a single page.
async fn person_taxonomy_page_for_query(
    state: &ApiState,
    q: &TaxonomyQuery,
    auth: &AuthenticatedUser,
) -> AppResult<PagedTaxonomyValues> {
    let include_types = q.include_item_types.as_deref().map(parse_csv_lowercase);
    let parent_id = resolve_optional_parent_id(&state.inner, q.parent_id.as_deref()).await?;
    let user_id = taxonomy_user_id(auth, q.user_id.as_deref())?;
    let visible = visible_library_ids(state, user_id).await?;
    let search = q
        .search_term
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_ascii_lowercase);
    let start = q.start_index.unwrap_or(0).max(0);
    let limit = q.limit.unwrap_or(i64::MAX).max(0);
    let descending = SortDirection::parse_first(q.sort_order.as_deref()).is_descending();
    let mut cache_library_ids = visible.clone();
    cache_library_ids.sort_unstable();
    let mut cache_types = include_types.clone().unwrap_or_default();
    cache_types.sort();
    let cache_key = format!(
        "person-taxonomy:libraries={}:parent={}:recursive={}:types={}:search={}:desc={descending}:start={start}:limit={limit}",
        hex::encode(sha2::Sha256::digest(
            cache_library_ids
                .iter()
                .flat_map(|id| id.as_bytes().iter().copied())
                .collect::<Vec<u8>>(),
        )),
        parent_id.map(|id| id.to_string()).unwrap_or_default(),
        q.recursive.unwrap_or(true),
        cache_types.join(","),
        search.as_deref().unwrap_or_default(),
    );
    if let Some(value) = state.cached_user_media_read_json(user_id, &cache_key).await {
        let items = value
            .get("Items")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        if let Some(total) = value.get("TotalRecordCount").and_then(Value::as_u64) {
            return Ok(PagedTaxonomyValues {
                items,
                total: total as usize,
            });
        }
    }
    // A people page can aggregate tens of thousands of credits.  Coalesce a
    // cold shared-cache miss so concurrent browse clients do not all execute
    // the same DISTINCT/materialized taxonomy query.
    let cache_lock = state.media_read_cache_lock(cache_key.clone()).await;
    let _cache_lock_guard = cache_lock.lock().await;
    if let Some(value) = state.cached_user_media_read_json(user_id, &cache_key).await {
        let items = value
            .get("Items")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        if let Some(total) = value.get("TotalRecordCount").and_then(Value::as_u64) {
            return Ok(PagedTaxonomyValues {
                items,
                total: total as usize,
            });
        }
    }
    let rows = emby_db::repo::taxonomy::list_person_page(
        &state.db,
        &video_item_types(),
        &visible,
        include_types.as_deref(),
        parent_id,
        q.recursive.unwrap_or(true),
        search.as_deref(),
        descending,
        start,
        limit,
    )
    .await?;
    let total = rows.first().map(|(_, total)| *total as usize).unwrap_or(0);
    let page = PagedTaxonomyValues {
        items: rows.into_iter().filter_map(|(name, _)| name).collect(),
        total,
    };
    let cached = json!({
        "Items": &page.items,
        "TotalRecordCount": page.total,
    });
    state
        .cache_user_media_read_json(user_id, &cache_key, &cached, Duration::from_secs(30))
        .await;
    Ok(page)
}

fn video_item_types() -> Vec<&'static str> {
    vec!["Movie", "Series", "Season", "Episode", "Video", "Trailer"]
}

fn parse_csv_lowercase(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_ascii_lowercase)
        .collect()
}

async fn list_genres(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(q): Query<TaxonomyQuery>,
) -> AppResult<impl IntoResponse> {
    if taxonomy_requested_is_favorite(&q) == Some(true) {
        let _ = taxonomy_user_id(&auth, q.user_id.as_deref())?;
        return Ok(Json(json!({ "Items": [], "TotalRecordCount": 0 })));
    }
    let values = taxonomy_values_for_query(&state, &q, &auth, TaxonomyValueKind::Genres).await?;
    Ok(Json(genre_taxonomy_result(&state, values, &q).await?))
}

async fn get_genre(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(name): Path<String>,
    Query(q): Query<TaxonomyQuery>,
) -> AppResult<impl IntoResponse> {
    let row = ensure_visible_genre(&state, &auth, &name, &q).await?;
    let primary_tags = genre_primary_tags(&state, [row.id]).await?;
    let mut image_tags = serde_json::Map::new();
    if let Some(tag) = primary_tags.get(&row.id) {
        image_tags.insert("Primary".into(), Value::String(tag.clone()));
    }
    let genre_name = row.name.clone();
    let item = json!({
        "Name": genre_name,
        "Id": row.id.to_string(),
        "ServerId": state.config.server_id,
        "Type": "Genre",
        "ImageTags": image_tags,
        "BackdropImageTags": [],
    });
    Ok(Json(taxonomy_detail_item(
        item,
        "Genre",
        &row.name,
        &state.config.server_id,
        row.created_at,
        row.date_modified,
        has_explicit_query_user_id(&q),
    )))
}

async fn get_genre_image(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((name, image_type)): Path<(String, String)>,
    Query(q): Query<ImageQuery>,
    headers: HeaderMap,
) -> Response {
    serve_genre_image(&state, &auth, &name, &image_type, 0, true, q, &headers).await
}

async fn head_genre_image(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((name, image_type)): Path<(String, String)>,
    Query(q): Query<ImageQuery>,
    headers: HeaderMap,
) -> Response {
    serve_genre_image(&state, &auth, &name, &image_type, 0, false, q, &headers).await
}

async fn get_genre_image_by_index(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((name, image_type, index)): Path<(String, String, i32)>,
    Query(q): Query<ImageQuery>,
    headers: HeaderMap,
) -> Response {
    serve_genre_image(&state, &auth, &name, &image_type, index, true, q, &headers).await
}

async fn head_genre_image_by_index(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((name, image_type, index)): Path<(String, String, i32)>,
    Query(q): Query<ImageQuery>,
    headers: HeaderMap,
) -> Response {
    serve_genre_image(&state, &auth, &name, &image_type, index, false, q, &headers).await
}

async fn list_persons(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(q): Query<TaxonomyQuery>,
) -> AppResult<impl IntoResponse> {
    let user_id = taxonomy_user_id(&auth, q.user_id.as_deref())?;
    let favorite_filter = taxonomy_requested_is_favorite(&q);
    if let Some(is_favorite) = favorite_filter {
        let visible_libraries = visible_library_ids(&state, user_id).await?;
        let search_term = q
            .search_term
            .as_deref()
            .map(str::trim)
            .filter(|term| !term.is_empty());
        let sort_spec = SortSpec::parse(q.sort_by.as_deref(), q.sort_order.as_deref());
        let rows = emby_db::repo::people::list_page_by_favorite_in_libraries(
            &state.db,
            user_id,
            is_favorite,
            &visible_libraries,
            search_term,
            sort_spec.is_primary_date_created(),
            sort_spec.primary_direction.is_descending(),
            q.start_index.unwrap_or(0),
            q.limit.unwrap_or(i64::MAX),
        )
        .await?;
        let total = emby_db::repo::people::count_by_favorite_in_libraries(
            &state.db,
            user_id,
            is_favorite,
            &visible_libraries,
            search_term,
        )
        .await?;
        let mut items = rows
            .into_iter()
            .map(person_record_from_stored)
            .map(|person| person_record_to_dto(person, Some(state.config.server_id.as_str())))
            .map(|person| {
                project_item_dto(person, ItemProjection::Person, q.fields.as_deref(), None)
            })
            .map(|mut person| {
                if has_explicit_query_user_id(&q) {
                    person["UserData"] = json!({
                        "PlaybackPositionTicks": 0,
                        "PlayCount": 0,
                        "IsFavorite": is_favorite,
                        "Played": false,
                    });
                }
                person
            })
            .collect::<Vec<_>>();
        // The page size and count are already SQL-scoped. Preserve Emby's
        // empty-page total convention used by the other taxonomy endpoints.
        if q.limit == Some(0) {
            items.clear();
        }
        return Ok(Json(json!({
            "Items": items,
            "TotalRecordCount": total,
        })));
    }
    let names = person_taxonomy_page_for_query(&state, &q, &auth).await?;
    let total = names.total;
    let visible_libraries = visible_library_ids(&state, user_id).await?;
    let stored_people = emby_db::repo::people::get_by_names_in_libraries(
        &state.db,
        &names.items,
        &visible_libraries,
    )
    .await?
    .into_iter()
    .map(|person| {
        (
            person.name.to_ascii_lowercase(),
            person_record_to_dto(
                person_record_from_stored(person),
                Some(state.config.server_id.as_str()),
            ),
        )
    })
    .collect::<HashMap<_, _>>();

    let favorite_person_ids = if has_explicit_query_user_id(&q) {
        let public_ids = stored_people
            .values()
            .filter_map(|person| person.id.as_deref()?.parse::<i64>().ok())
            .collect::<Vec<_>>();
        emby_db::repo::people::favorite_public_ids(&state.db, user_id, &public_ids).await?
    } else {
        Default::default()
    };
    let mut items = Vec::new();
    for name in &names.items {
        if let Some(person) = stored_people.get(&name.to_ascii_lowercase()).cloned() {
            let mut item =
                project_item_dto(person, ItemProjection::Person, q.fields.as_deref(), None);
            if has_explicit_query_user_id(&q) {
                item["UserData"] = json!({
                    "PlaybackPositionTicks": 0,
                    "PlayCount": 0,
                    "IsFavorite": item.get("Id").and_then(Value::as_str).and_then(|id| id.parse::<i64>().ok()).is_some_and(|id| favorite_person_ids.contains(&id)),
                    "Played": false,
                });
            }
            items.push(item);
        } else {
            let mut item = json!({
                "Name": name,
                "Type": "Person",
                "ImageTags": {},
                "BackdropImageTags": [],
                "ServerId": &state.config.server_id,
            });
            if has_explicit_query_user_id(&q) {
                item["UserData"] = default_user_data_json();
            }
            items.push(item);
        }
    }
    Ok(Json(json!({
        "Items": items,
        "TotalRecordCount": total
    })))
}

fn taxonomy_requested_is_favorite(q: &TaxonomyQuery) -> Option<bool> {
    q.is_favorite.or_else(|| {
        q.filters.as_deref().and_then(|filters| {
            filters
                .split(',')
                .map(str::trim)
                .any(|filter| filter.eq_ignore_ascii_case("IsFavorite"))
                .then_some(true)
        })
    })
}

async fn get_person(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(name): Path<String>,
    Query(q): Query<TaxonomyQuery>,
) -> AppResult<impl IntoResponse> {
    let user_id = taxonomy_user_id(&auth, q.user_id.as_deref())?;
    let (canonical_name, date_created) =
        visible_taxonomy_value(&state, &auth, &name, TaxonomyValueKind::People, &q).await?;
    let mut person = find_person_item_dto_for_user(&state, user_id, &canonical_name)
        .await?
        .ok_or_else(taxonomy_detail_not_found)?;
    if has_explicit_query_user_id(&q) {
        attach_user_data(&state, &mut person, user_id).await?;
    }
    let item = serde_json::to_value(person).map_err(|error| {
        AppError::InternalError(format!("Cannot serialize person detail: {error}"))
    })?;
    Ok(Json(taxonomy_detail_item(
        item,
        "Person",
        &canonical_name,
        &state.config.server_id,
        date_created,
        date_created,
        has_explicit_query_user_id(&q),
    )))
}

async fn get_person_image(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((name, image_type)): Path<(String, String)>,
    Query(q): Query<ImageQuery>,
    headers: HeaderMap,
) -> Response {
    if !image_type.eq_ignore_ascii_case("Primary") {
        return StatusCode::NOT_FOUND.into_response();
    }
    serve_person_image(&state, auth.user_id, &name, true, &q, &headers).await
}

async fn head_person_image(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((name, image_type)): Path<(String, String)>,
    Query(q): Query<ImageQuery>,
    headers: HeaderMap,
) -> Response {
    if !image_type.eq_ignore_ascii_case("Primary") {
        return StatusCode::NOT_FOUND.into_response();
    }
    serve_person_image(&state, auth.user_id, &name, false, &q, &headers).await
}

async fn get_person_image_by_index(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((name, image_type, index)): Path<(String, String, i32)>,
    Query(q): Query<ImageQuery>,
    headers: HeaderMap,
) -> Response {
    if index != 0 || !image_type.eq_ignore_ascii_case("Primary") {
        return StatusCode::NOT_FOUND.into_response();
    }
    serve_person_image(&state, auth.user_id, &name, true, &q, &headers).await
}

async fn head_person_image_by_index(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((name, image_type, index)): Path<(String, String, i32)>,
    Query(q): Query<ImageQuery>,
    headers: HeaderMap,
) -> Response {
    if index != 0 || !image_type.eq_ignore_ascii_case("Primary") {
        return StatusCode::NOT_FOUND.into_response();
    }
    serve_person_image(&state, auth.user_id, &name, false, &q, &headers).await
}

async fn list_studios(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(q): Query<TaxonomyQuery>,
) -> AppResult<impl IntoResponse> {
    if taxonomy_requested_is_favorite(&q) == Some(true) {
        let _ = taxonomy_user_id(&auth, q.user_id.as_deref())?;
        return Ok(Json(json!({ "Items": [], "TotalRecordCount": 0 })));
    }
    let values = taxonomy_values_for_query(&state, &q, &auth, TaxonomyValueKind::Studios).await?;
    Ok(Json(taxonomy_result(
        values,
        &q,
        "Studio",
        &state.config.server_id,
    )))
}

async fn get_studio(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(name): Path<String>,
    Query(q): Query<TaxonomyQuery>,
) -> AppResult<impl IntoResponse> {
    let (canonical_name, date_created) =
        visible_taxonomy_value(&state, &auth, &name, TaxonomyValueKind::Studios, &q).await?;
    Ok(Json(taxonomy_detail_item(
        taxonomy_item("Studio", &canonical_name, &state.config.server_id, false),
        "Studio",
        &canonical_name,
        &state.config.server_id,
        date_created,
        date_created,
        has_explicit_query_user_id(&q),
    )))
}

async fn get_studio_image(
    State(state): State<ApiState>,
    Extension(_auth): Extension<AuthenticatedUser>,
    Path((name, image_type)): Path<(String, String)>,
) -> Response {
    serve_taxonomy_image(&state, None, "Studio", &name, &image_type, 0, true).await
}

async fn head_studio_image(
    State(state): State<ApiState>,
    Extension(_auth): Extension<AuthenticatedUser>,
    Path((name, image_type)): Path<(String, String)>,
) -> Response {
    serve_taxonomy_image(&state, None, "Studio", &name, &image_type, 0, false).await
}

async fn get_studio_image_by_index(
    State(state): State<ApiState>,
    Extension(_auth): Extension<AuthenticatedUser>,
    Path((name, image_type, index)): Path<(String, String, i32)>,
) -> Response {
    serve_taxonomy_image(&state, None, "Studio", &name, &image_type, index, true).await
}

async fn head_studio_image_by_index(
    State(state): State<ApiState>,
    Extension(_auth): Extension<AuthenticatedUser>,
    Path((name, image_type, index)): Path<(String, String, i32)>,
) -> Response {
    serve_taxonomy_image(&state, None, "Studio", &name, &image_type, index, false).await
}

async fn list_official_ratings(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(q): Query<TaxonomyQuery>,
) -> AppResult<impl IntoResponse> {
    let policy_user_id = taxonomy_user_id(&auth, q.user_id.as_deref())?;
    if taxonomy_requested_is_favorite(&q) == Some(true) {
        return Ok(Json(json!({ "Items": [], "TotalRecordCount": 0 })));
    }
    let visible_libraries = visible_library_ids(&state, policy_user_id).await?;
    let include_types = q.include_item_types.as_deref().map(parse_csv_lowercase);
    let parent_id = resolve_optional_parent_id(&state.inner, q.parent_id.as_deref()).await?;
    let rows = emby_db::repo::taxonomy::list_official_ratings(
        &state.db,
        &visible_libraries,
        include_types.as_deref(),
        parent_id,
        q.recursive.unwrap_or(true),
    )
    .await?;
    let page = paged_taxonomy_values(rows, &q);
    let ratings: Vec<Value> = page.items.iter().map(|r| json!({ "Name": r })).collect();
    Ok(Json(json!({
        "Items": ratings,
        "TotalRecordCount": page.total
    })))
}

async fn serve_genre_image(
    state: &ApiState,
    auth: &AuthenticatedUser,
    name: &str,
    image_type: &str,
    index: i32,
    include_body: bool,
    q: ImageQuery,
    request_headers: &HeaderMap,
) -> Response {
    let q = q.normalized();
    if !known_image_type(image_type) {
        return AppError::PlainText {
            status: StatusCode::BAD_REQUEST,
            message: format!("Requested value '{image_type}' was not found."),
        }
        .into_response();
    }
    let taxonomy_query = TaxonomyQuery::default();
    let genre = match ensure_visible_genre(state, auth, name, &taxonomy_query).await {
        Ok(genre) => genre,
        Err(error) => return error.into_response(),
    };
    let row = match emby_db::repo::images::get_owner_image(
        &state.db, "Genre", genre.id, image_type, index,
    )
    .await
    {
        Ok(row) => row,
        Err(error) => return error.into_response(),
    };
    let Some(img) = row else {
        return missing_genre_image_response(name, image_type, include_body);
    };
    let (path, tag, format, size) = (img.path, img.tag, img.format, img.size);
    if let Some(response) = not_modified_image_response(request_headers, &tag) {
        return response;
    }
    let source_mime = format
        .as_deref()
        .map(format_to_mime)
        .unwrap_or("image/jpeg");
    let data = if include_body || q.needs_render() {
        match read_image_source_for_render(std::path::Path::new(&path)).await {
            Ok(data) => {
                match render_cached_stored_image(state, &tag, data, source_mime, &q).await {
                    Ok(data) => Some(data),
                    Err(error) => {
                        tracing::warn!(path = %path, %error, "Cannot render stored genre image");
                        return (StatusCode::INTERNAL_SERVER_ERROR, "Failed to render image")
                            .into_response();
                    }
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if let Err(db_error) = emby_db::repo::images::delete_owner_images(
                    &state.db,
                    "Genre",
                    genre.id,
                    image_type,
                    Some(index),
                )
                .await
                {
                    tracing::warn!(genre_id = %genre.id, %db_error, "Cannot remove stale genre image row");
                }
                return missing_genre_image_response(name, image_type, true);
            }
            Err(error) => {
                tracing::warn!(path = %path, kind = ?error.kind(), %error, "Cannot read stored genre image");
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            }
        }
    } else {
        match tokio::fs::metadata(&path).await {
            Ok(metadata) if metadata.is_file() => None,
            Ok(_) => return missing_genre_image_response(name, image_type, false),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return missing_genre_image_response(name, image_type, false);
            }
            Err(error) => {
                tracing::warn!(path = %path, kind = ?error.kind(), %error, "Cannot inspect stored genre image metadata");
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Image temporarily unavailable",
                )
                    .into_response();
            }
        }
    };
    let (data, mime) = data
        .map(|(data, mime)| (Some(data), mime))
        .unwrap_or((None, source_mime.to_string()));
    let content_length = data
        .as_ref()
        .map(|data| data.len() as i64)
        .or(size)
        .unwrap_or(0);
    let builder = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, mime)
        .header(header::ETAG, quoted_etag(&tag))
        .header(header::CACHE_CONTROL, "public")
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_LENGTH, content_length.to_string());
    match data {
        Some(data) => builder
            .body(Body::from(data))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()),
        None => builder
            .body(Body::empty())
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()),
    }
}

fn known_image_type(image_type: &str) -> bool {
    matches!(
        image_type.to_ascii_lowercase().as_str(),
        "primary"
            | "art"
            | "backdrop"
            | "banner"
            | "box"
            | "boxrear"
            | "chapter"
            | "disc"
            | "logo"
            | "menu"
            | "profile"
            | "screenshot"
            | "thumb"
    )
}

fn missing_genre_image_response(name: &str, image_type: &str, include_body: bool) -> Response {
    let message = format!("{name} does not have an image of type {image_type}");
    let builder = Response::builder()
        .status(StatusCode::NOT_FOUND)
        .header(header::CONTENT_TYPE, "text/plain")
        .header(header::CONTENT_LENGTH, message.len().to_string());
    if include_body {
        builder
            .body(Body::from(message))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
    } else {
        builder
            .body(Body::empty())
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
    }
}

async fn serve_taxonomy_image(
    _state: &ApiState,
    _user_id: Option<Uuid>,
    _kind: &str,
    _name: &str,
    _image_type: &str,
    _index: i32,
    _include_body: bool,
) -> Response {
    StatusCode::NOT_FOUND.into_response()
}

#[cfg(test)]
mod tests {
    use super::{
        TaxonomyQuery, build_auto_genre_poster, default_user_data_json, genre_owner_id,
        taxonomy_detail_item, taxonomy_requested_is_favorite,
    };
    use chrono::TimeZone;
    use image::{GenericImageView, Rgb, RgbImage};
    use serde_json::json;
    use std::{
        fs,
        time::{SystemTime, UNIX_EPOCH},
    };

    #[test]
    fn genre_owner_id_is_stable_and_case_insensitive() {
        assert_eq!(genre_owner_id("Action"), genre_owner_id("action"));
        assert_ne!(genre_owner_id("Action"), genre_owner_id("Adventure"));
    }

    #[test]
    fn persons_favorite_filter_matches_emby_spelling() {
        assert_eq!(
            taxonomy_requested_is_favorite(&TaxonomyQuery {
                filters: Some("IsFavorite".into()),
                ..Default::default()
            }),
            Some(true)
        );
        assert_eq!(
            taxonomy_requested_is_favorite(&TaxonomyQuery {
                filters: Some("IsPlayed,IsFavorite".into()),
                ..Default::default()
            }),
            Some(true)
        );
        assert_eq!(
            taxonomy_requested_is_favorite(&TaxonomyQuery::default()),
            None
        );
    }

    #[test]
    fn taxonomy_detail_uses_emby_entity_fields_without_media_fields() {
        let timestamp = chrono::Utc.with_ymd_and_hms(2026, 7, 29, 12, 0, 0).unwrap();
        let detail = taxonomy_detail_item(
            json!({
                "Id": "person-id",
                "ImageTags": { "Primary": "image-tag" },
                "MediaStreams": [],
                "Path": "/private/media.mkv",
                "UserData": { "Played": false },
                "ProductionYear": 1984,
            }),
            "Person",
            "Example Person",
            "server-id",
            timestamp,
            timestamp,
            false,
        );

        assert_eq!(detail["Type"], "Person");
        assert_eq!(detail["CanDelete"], false);
        assert_eq!(detail["CanDownload"], false);
        assert_eq!(detail["ProviderIds"], json!({}));
        assert_eq!(detail["ProductionYear"], 1984);
        assert!(detail.get("DateCreated").is_some());
        assert!(detail.get("DateModified").is_some());
        assert!(detail.get("MediaStreams").is_none());
        assert!(detail.get("Path").is_none());
        assert!(detail.get("UserData").is_none());
    }

    #[test]
    fn taxonomy_detail_adds_emby_user_fields_only_for_explicit_user_queries() {
        let timestamp = chrono::Utc.with_ymd_and_hms(2026, 7, 29, 12, 0, 0).unwrap();
        let detail = taxonomy_detail_item(
            json!({}),
            "Genre",
            "Example Genre",
            "server-id",
            timestamp,
            timestamp,
            true,
        );

        assert!(detail.get("SupportsSync").is_none());
        assert_eq!(detail["UserData"], default_user_data_json());
    }

    #[test]
    fn automatic_genre_poster_is_a_square_four_tile_jpeg() {
        let dir = std::env::temp_dir().join(format!(
            "linger-genre-poster-test-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let colors = [[255, 0, 0], [0, 255, 0], [0, 0, 255], [255, 255, 0]];
        let paths = colors
            .iter()
            .enumerate()
            .map(|(index, color)| {
                let path = dir.join(format!("{index}.png"));
                RgbImage::from_pixel(400, 600, Rgb(*color))
                    .save(&path)
                    .unwrap();
                path
            })
            .collect::<Vec<_>>();

        let (poster, source_indexes) = build_auto_genre_poster(paths).unwrap().unwrap();
        let decoded = image::load_from_memory(&poster).unwrap();
        assert_eq!(decoded.dimensions(), (600, 600));
        assert!(poster.starts_with(&[0xff, 0xd8, 0xff]));
        assert_eq!(source_indexes, vec![0, 1, 2, 3]);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn automatic_genre_poster_skips_an_unreadable_source_image() {
        let dir = std::env::temp_dir().join(format!(
            "linger-genre-poster-invalid-source-test-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let mut paths = Vec::new();
        for index in 0..5 {
            let path = dir.join(format!("{index}.png"));
            if index == 1 {
                fs::write(&path, b"not a valid image").unwrap();
            } else {
                RgbImage::from_pixel(400, 600, Rgb([index as u8, 64, 192]))
                    .save(&path)
                    .unwrap();
            }
            paths.push(path);
        }

        let (poster, source_indexes) = build_auto_genre_poster(paths).unwrap().unwrap();
        assert!(poster.starts_with(&[0xff, 0xd8, 0xff]));
        assert_eq!(source_indexes, vec![0, 2, 3, 4]);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn automatic_genre_poster_repeats_available_source_tiles() {
        let dir = std::env::temp_dir().join(format!(
            "linger-genre-poster-repeat-test-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let first = dir.join("first.png");
        let second = dir.join("second.png");
        RgbImage::from_pixel(400, 600, Rgb([255, 0, 0]))
            .save(&first)
            .unwrap();
        RgbImage::from_pixel(400, 600, Rgb([0, 255, 0]))
            .save(&second)
            .unwrap();

        let (poster, source_indexes) = build_auto_genre_poster(vec![first, second])
            .unwrap()
            .unwrap();
        let decoded = image::load_from_memory(&poster).unwrap().to_rgb8();
        assert_eq!(source_indexes, vec![0, 1]);
        for (x, y, expected_channel) in [(150, 150, 0), (450, 150, 1), (150, 450, 0), (450, 450, 1)]
        {
            let pixel = decoded.get_pixel(x, y);
            assert!(
                pixel[expected_channel] > 180,
                "tile at ({x}, {y}) was {pixel:?}"
            );
        }
        fs::remove_dir_all(dir).unwrap();
    }
}
