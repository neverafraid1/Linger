//! GenresService + PersonsService + StudiosService + OfficialRatingService route handlers.

use axum::{
    Json, Router,
    body::Body,
    extract::{Extension, Path, Query, State},
    http::{HeaderMap, Method, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use emby_core::error::{AppError, AppResult};
use emby_db::repo::items::{SortDirection, SortSpec};
use emby_db::repo::taxonomy::{GenreRow, TaxonomyKind};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

use crate::middleware::auth::AuthenticatedUser;
use crate::resource_ids::parse_optional_parent_id;
use crate::routes::access::{emby_object_ref_error, parse_emby_query_user_id};
use crate::routes::images::{
    ImageQuery, StoredImageOutcome, serve_person_image, serve_stored_image_row,
};
use crate::routes::items::{
    ItemProjection, attach_user_data, catalog_cache_key_fragment, default_user_data_json,
    default_user_data_with_favorite, empty_items_value, favorite_filter,
    find_person_item_dto_for_user, person_record_from_stored, person_record_to_dto,
    project_item_dto,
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
            get(get_genre_image).head(get_genre_image),
        )
        .route(
            "/Genres/{name}/Images/{image_type}/{index}",
            get(get_genre_image_by_index).head(get_genre_image_by_index),
        )
        .route("/Persons", get(list_persons))
        .route("/Persons/{name}", get(get_person))
        .route(
            "/Persons/{name}/Images/{image_type}",
            get(get_person_image).head(get_person_image),
        )
        .route(
            "/Persons/{name}/Images/{image_type}/{index}",
            get(get_person_image_by_index).head(get_person_image_by_index),
        )
        .route("/Studios", get(list_studios))
        .route("/Studios/{name}", get(get_studio))
        .route(
            "/Studios/{name}/Images/{image_type}",
            get(studio_image_not_found).head(studio_image_not_found),
        )
        .route(
            "/Studios/{name}/Images/{image_type}/{index}",
            get(studio_image_not_found).head(studio_image_not_found),
        )
        .route("/OfficialRatings", get(list_official_ratings))
}

const PERSON_TAXONOMY_CACHE_TTL: Duration = Duration::from_secs(300);

fn optional_bool_ci<'de, D>(deserializer: D) -> Result<Option<bool>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = Option::<String>::deserialize(deserializer)?;
    let Some(value) = raw
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return Ok(None);
    };
    if value.eq_ignore_ascii_case("true") {
        Ok(Some(true))
    } else if value.eq_ignore_ascii_case("false") {
        Ok(Some(false))
    } else {
        Err(serde::de::Error::custom(format!(
            "String '{value}' was not recognized as a valid Boolean."
        )))
    }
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
    #[serde(
        alias = "enableTotalRecordCount",
        alias = "enabletotalrecordcount",
        deserialize_with = "optional_bool_ci"
    )]
    enable_total_record_count: Option<bool>,
}

pub(crate) fn taxonomy_id(kind: &str, name: &str) -> String {
    let mut hash = 0xcbf29ce484222325u64;
    for byte in kind.bytes().chain(*b":").chain(name.bytes()) {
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

struct PagedTaxonomyValues {
    items: Vec<String>,
    total: usize,
}

struct ResolvedTaxonomyScope {
    access: crate::routes::access::UserAccessContext,
    parent_id: Option<i64>,
    include_types: Option<Vec<String>>,
    scoped_entity_ids: Option<Vec<i64>>,
    force_empty: bool,
}

async fn resolve_taxonomy_scope(
    state: &ApiState,
    access: crate::routes::access::UserAccessContext,
    viewer_user_id: Uuid,
    parent_id: Option<i64>,
    include_types: Option<Vec<String>>,
) -> AppResult<ResolvedTaxonomyScope> {
    if let Some(vscope) = crate::routes::virtual_libraries::resolve_virtual_library_matched_scope(
        state,
        parent_id,
        &access,
        viewer_user_id,
        include_types.clone(),
    )
    .await?
    {
        let mut effective_access = access;
        effective_access.visible_library_ids = vscope.effective_library_ids;
        let force_empty = effective_access.visible_library_ids.is_empty()
            || vscope.allowed_lowercase_types.is_empty()
            || vscope.matched_entity_ids.is_empty();
        return Ok(ResolvedTaxonomyScope {
            access: effective_access,
            parent_id: None,
            include_types: Some(vscope.allowed_lowercase_types),
            scoped_entity_ids: Some(vscope.matched_entity_ids),
            force_empty,
        });
    }
    Ok(ResolvedTaxonomyScope {
        access,
        parent_id,
        include_types,
        scoped_entity_ids: None,
        force_empty: false,
    })
}

/// Return the small, de-duplicated taxonomy set directly from PostgreSQL.
/// The previous path transferred every media row and its JSON arrays to Rust
/// before de-duplicating, which does not scale with a large library.
async fn taxonomy_values_for_query(
    state: &ApiState,
    q: &TaxonomyQuery,
    auth: &AuthenticatedUser,
    kind: TaxonomyKind,
) -> AppResult<Vec<String>> {
    let cache_kind = match kind {
        TaxonomyKind::Genres => "genres",
        TaxonomyKind::Studios => "studios",
        TaxonomyKind::People => "people",
    };
    let include_types = q.include_item_types.as_deref().map(parse_csv_lowercase);
    let parent_id = parse_optional_parent_id(q.parent_id.as_deref())?;
    let policy_user_id = taxonomy_user_id(auth, q.user_id.as_deref())?;
    let access = crate::routes::access::UserAccessContext::load(state, policy_user_id).await?;
    let resolved =
        resolve_taxonomy_scope(state, access, policy_user_id, parent_id, include_types).await?;
    if resolved.force_empty {
        return Ok(Vec::new());
    }
    let recursive = q.recursive.unwrap_or(true);
    if state.redis.is_none() || resolved.scoped_entity_ids.is_some() {
        return emby_db::repo::taxonomy::list_values_scoped(
            &state.db,
            kind,
            &video_item_types(),
            &resolved.access.visible_library_ids,
            resolved.include_types.as_deref(),
            resolved.parent_id,
            recursive,
            resolved.access.parental_rating_limit,
            resolved.access.policy_tags(),
            resolved.access.policy_inclusive(),
            resolved.scoped_entity_ids.as_deref(),
        )
        .await;
    }
    let scope = catalog_cache_key_fragment(
        &resolved.access,
        resolved.parent_id,
        recursive,
        resolved.include_types.as_deref(),
    );
    // Genre and studio aggregation expands every matching JSONB metadata
    // array. The resulting set is small, but the query is O(catalogue size),
    // so cache the complete scoped value set before API paging/search is
    // applied. This mirrors the existing cached People taxonomy path.
    let cache_key = || format!("taxonomy-values:{cache_kind}:{scope}");
    let value = state
        .get_or_compute_media_read_json(cache_key, Duration::from_secs(30), || async {
            let values = emby_db::repo::taxonomy::list_values(
                &state.db,
                kind,
                &video_item_types(),
                &resolved.access.visible_library_ids,
                resolved.include_types.as_deref(),
                resolved.parent_id,
                recursive,
                resolved.access.parental_rating_limit,
                resolved.access.policy_tags(),
                resolved.access.policy_inclusive(),
            )
            .await?;
            Ok(json!({ "Items": values }))
        })
        .await?;
    Ok(value
        .get("Items")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default())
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

fn taxonomy_result(
    values: Vec<String>,
    q: &TaxonomyQuery,
    kind: &str,
    server_id: &str,
    enable_chinese_search: bool,
) -> Value {
    let page = paged_taxonomy_values(values, q, enable_chinese_search);
    let items: Vec<Value> = page
        .items
        .iter()
        .map(|name| taxonomy_item(kind, name, server_id, has_explicit_query_user_id(q)))
        .collect();
    let total = if q.enable_total_record_count == Some(false) {
        0
    } else {
        page.total
    };
    json!({
        "Items": items,
        "TotalRecordCount": total,
    })
}

async fn genre_taxonomy_result(
    state: &ApiState,
    values: Vec<String>,
    q: &TaxonomyQuery,
) -> AppResult<Value> {
    let enable_chinese_search = state.search_sort_flags().await.enable_chinese_search;
    let page = paged_taxonomy_values(values, q, enable_chinese_search);
    let records = ensure_genre_rows(state, &page.items).await?;
    // Generating a composite poster requires scanning candidate artwork and
    // decoding image files.  Do it only when that genre is opened/requested,
    // never in the latency-sensitive taxonomy listing.
    let primary_tags = genre_primary_tags(state, records.iter().map(|record| record.id)).await?;
    let items = records
        .into_iter()
        .map(|record| {
            let mut item = genre_base_item(&state.config.server_id, &record, &primary_tags);
            if has_explicit_query_user_id(q) {
                item["UserData"] = default_user_data_json();
            }
            item
        })
        .collect::<Vec<_>>();
    let total = if q.enable_total_record_count == Some(false) {
        0
    } else {
        page.total
    };
    Ok(json!({
        "Items": items,
        "TotalRecordCount": total,
    }))
}

async fn ensure_genre_rows(state: &ApiState, names: &[String]) -> AppResult<Vec<GenreRow>> {
    emby_db::repo::taxonomy::ensure_genre_rows(&state.db, names).await
}

async fn genre_primary_tags<I>(state: &ApiState, ids: I) -> AppResult<HashMap<i64, String>>
where
    I: IntoIterator<Item = i64>,
{
    let ids = ids.into_iter().collect::<Vec<_>>();
    let rows =
        emby_db::repo::images::list_owner_primary_tags(&state.db, "Genre", &ids, true).await?;
    Ok(rows.into_iter().collect())
}

async fn ensure_visible_genre(
    state: &ApiState,
    auth: &AuthenticatedUser,
    requested_name: &str,
    q: &TaxonomyQuery,
) -> AppResult<GenreRow> {
    let name = taxonomy_values_for_query(state, q, auth, TaxonomyKind::Genres)
        .await?
        .into_iter()
        .find(|name| name.eq_ignore_ascii_case(requested_name))
        .ok_or_else(emby_object_ref_error)?;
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
    kind: TaxonomyKind,
    q: &TaxonomyQuery,
) -> AppResult<(String, chrono::DateTime<chrono::Utc>)> {
    let include_types = q.include_item_types.as_deref().map(parse_csv_lowercase);
    let parent_id = parse_optional_parent_id(q.parent_id.as_deref())?;
    let viewer_user_id = taxonomy_user_id(auth, q.user_id.as_deref())?;
    let access = crate::routes::access::UserAccessContext::load(state, viewer_user_id).await?;
    let resolved =
        resolve_taxonomy_scope(state, access, viewer_user_id, parent_id, include_types).await?;
    if resolved.force_empty {
        return Err(emby_object_ref_error());
    }
    let found = emby_db::repo::taxonomy::find_visible_value_scoped(
        &state.db,
        kind,
        &resolved.access.visible_library_ids,
        &video_item_types(),
        resolved.include_types.as_deref(),
        resolved.parent_id,
        q.recursive.unwrap_or(true),
        requested_name,
        resolved.access.parental_rating_limit,
        resolved.access.policy_tags(),
        resolved.access.policy_inclusive(),
        resolved.scoped_entity_ids.as_deref(),
    )
    .await?
    .ok_or_else(emby_object_ref_error)?;
    Ok(found)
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
    let object = super::ensure_json_object(&mut item);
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
        object
            .entry("UserData")
            .or_insert_with(default_user_data_json);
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

pub(crate) async fn genre_detail_item_by_id(
    state: &ApiState,
    id: i64,
    include_user_data: bool,
) -> AppResult<Option<Value>> {
    let Some(row) = emby_db::repo::taxonomy::get_genre_by_id(&state.db, id).await? else {
        return Ok(None);
    };
    Ok(Some(
        genre_detail_item(state, row, include_user_data).await?,
    ))
}

fn genre_base_item(server_id: &str, row: &GenreRow, primary_tags: &HashMap<i64, String>) -> Value {
    let mut image_tags = serde_json::Map::new();
    if let Some(tag) = primary_tags.get(&row.id) {
        image_tags.insert("Primary".into(), Value::String(tag.clone()));
    }
    json!({
        "Name": row.name,
        "Id": row.id.to_string(),
        "ServerId": server_id,
        "Type": "Genre",
        "ImageTags": image_tags,
        "BackdropImageTags": [],
    })
}

async fn genre_detail_item(
    state: &ApiState,
    row: GenreRow,
    include_user_data: bool,
) -> AppResult<Value> {
    let primary_tags = genre_primary_tags(state, [row.id]).await?;
    Ok(taxonomy_detail_item(
        genre_base_item(&state.config.server_id, &row, &primary_tags),
        "Genre",
        &row.name,
        &state.config.server_id,
        row.created_at,
        row.date_modified,
        include_user_data,
    ))
}

pub(crate) async fn clear_genre_auto_primary(state: &ApiState, id: i64) -> AppResult<()> {
    emby_db::repo::taxonomy::clear_genre_auto_primary(&state.db, id).await
}

fn paged_taxonomy_values(
    values: Vec<String>,
    q: &TaxonomyQuery,
    enable_chinese_search: bool,
) -> PagedTaxonomyValues {
    let search = q
        .search_term
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let mut unique = BTreeMap::<String, String>::new();
    for value in values {
        let value = value.trim();
        if value.is_empty() {
            continue;
        }
        if search.is_some_and(|term| {
            if enable_chinese_search {
                !emby_core::chinese::matches_chinese_search(&[Some(value)], term)
            } else {
                !value.to_lowercase().contains(&term.to_lowercase())
            }
        }) {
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

fn json_string_items(value: &Value) -> Vec<String> {
    value
        .get("Items")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

enum PersonTaxonomyPage {
    FastRows {
        rows: Vec<emby_db::repo::people::PersonRow>,
        total: usize,
    },
    Names {
        page: PagedTaxonomyValues,
        access: crate::routes::access::UserAccessContext,
    },
}

async fn cached_fast_person_taxonomy_rows_page(
    state: &ApiState,
    scope: impl FnOnce() -> String + Send + Sync,
    visible_library_ids: &[i64],
    descending: bool,
    start: i64,
    limit: i64,
    include_total: bool,
) -> AppResult<PersonTaxonomyPage> {
    let scope = std::sync::LazyLock::new(scope);
    let page_fut = async {
        let page_cache_key = || {
            format!(
                "person-taxonomy-rows-page:{}:desc={descending}:start={start}:limit={limit}",
                scope.as_str()
            )
        };
        let mut page_value = state
            .get_or_compute_media_read_json(page_cache_key, PERSON_TAXONOMY_CACHE_TTL, || async {
                let rows = emby_db::repo::taxonomy::list_person_rows_page_fast(
                    &state.db,
                    visible_library_ids,
                    descending,
                    start,
                    limit,
                )
                .await?;
                Ok(json!({ "Items": rows }))
            })
            .await?;
        let rows: Vec<emby_db::repo::people::PersonRow> = page_value
            .get_mut("Items")
            .map(Value::take)
            .and_then(|items| serde_json::from_value(items).ok())
            .unwrap_or_default();
        Ok::<_, AppError>(rows)
    };
    let total_fut = async {
        let total_cache_key = || format!("person-taxonomy-total:{}", scope.as_str());
        let total_value = state
            .get_or_compute_media_read_json(total_cache_key, PERSON_TAXONOMY_CACHE_TTL, || async {
                let total = emby_db::repo::taxonomy::count_person_taxonomy_fast(
                    &state.db,
                    visible_library_ids,
                )
                .await?;
                Ok(json!({ "TotalRecordCount": total }))
            })
            .await?;
        Ok::<_, AppError>(
            total_value
                .get("TotalRecordCount")
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize,
        )
    };

    if !include_total {
        let rows = page_fut.await?;
        return Ok(PersonTaxonomyPage::FastRows { rows, total: 0 });
    }
    if start > 0 || limit <= 500 {
        let (rows, total) = tokio::try_join!(page_fut, total_fut)?;
        return Ok(PersonTaxonomyPage::FastRows { rows, total });
    }

    let rows = page_fut.await?;
    let total = if (rows.len() as i64) < limit {
        // Exhaustive first page on unbounded/wide limit: no additional visible
        // people can exist beyond what was just returned.
        rows.len()
    } else {
        total_fut.await?
    };
    Ok(PersonTaxonomyPage::FastRows { rows, total })
}

/// Page the high-cardinality People taxonomy in PostgreSQL. Other taxonomy
/// kinds are intentionally kept on the small shared helper above, while an
/// actor list can contain tens of thousands of names even when a client asks
/// for a single page.
async fn person_taxonomy_page_for_query(
    state: &ApiState,
    q: &TaxonomyQuery,
    auth: &AuthenticatedUser,
) -> AppResult<PersonTaxonomyPage> {
    let include_types = q.include_item_types.as_deref().map(parse_csv_lowercase);
    let parent_id = parse_optional_parent_id(q.parent_id.as_deref())?;
    let user_id = taxonomy_user_id(auth, q.user_id.as_deref())?;
    let access = crate::routes::access::UserAccessContext::load(state, user_id).await?;
    let resolved = resolve_taxonomy_scope(state, access, user_id, parent_id, include_types).await?;
    if resolved.force_empty {
        return Ok(PersonTaxonomyPage::FastRows {
            rows: Vec::new(),
            total: 0,
        });
    }
    let recursive = q.recursive.unwrap_or(true);
    let search = q
        .search_term
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_lowercase);
    let enable_chinese_search = state.search_sort_flags().await.enable_chinese_search;
    let start = q.start_index.unwrap_or(0).max(0);
    let limit = q.limit.unwrap_or(i64::MAX).max(0);
    let descending = SortDirection::parse_first(q.sort_order.as_deref()).is_descending();
    let include_total = q.enable_total_record_count != Some(false);
    let video_types = video_item_types();
    if let Some(scoped_ids) = resolved.scoped_entity_ids.as_deref() {
        let rows = emby_db::repo::taxonomy::list_person_page_scoped(
            &state.db,
            &video_types,
            &resolved.access.visible_library_ids,
            resolved.include_types.as_deref(),
            resolved.parent_id,
            recursive,
            resolved.access.parental_rating_limit,
            resolved.access.policy_tags(),
            resolved.access.policy_inclusive(),
            Some(scoped_ids),
            search.as_deref(),
            enable_chinese_search,
            descending,
            start,
            limit,
        )
        .await?;
        let total = if include_total {
            rows.first().map(|(_, total)| *total as usize).unwrap_or(0)
        } else {
            0
        };
        let items: Vec<String> = rows.into_iter().filter_map(|(name, _)| name).collect();
        return Ok(PersonTaxonomyPage::Names {
            page: PagedTaxonomyValues { items, total },
            access: resolved.access,
        });
    }
    let scope = || {
        catalog_cache_key_fragment(
            &resolved.access,
            resolved.parent_id,
            resolved.parent_id.is_none() || recursive,
            resolved.include_types.as_deref(),
        )
    };
    if emby_db::repo::taxonomy::can_use_fast_person_taxonomy(
        &video_types,
        resolved.include_types.as_deref(),
        resolved.parent_id,
        resolved.access.parental_rating_limit,
        resolved.access.policy_tags(),
        resolved.scoped_entity_ids.as_deref(),
        search.as_deref(),
    ) {
        return cached_fast_person_taxonomy_rows_page(
            state,
            scope,
            &resolved.access.visible_library_ids,
            descending,
            start,
            limit,
            include_total,
        )
        .await;
    }
    let cache_key = || {
        format!(
            "person-taxonomy:{}:search={}:zh={enable_chinese_search}:desc={descending}:start={start}:limit={limit}",
            scope(),
            search.as_deref().unwrap_or_default(),
        )
    };
    // A people page can aggregate tens of thousands of credits. Coalesce a
    // cold shared-cache miss so concurrent browse clients do not all execute
    // the same DISTINCT/materialized taxonomy query.
    let value = state
        .get_or_compute_media_read_json(cache_key, PERSON_TAXONOMY_CACHE_TTL, || async {
            let rows = emby_db::repo::taxonomy::list_person_page(
                &state.db,
                &video_types,
                &resolved.access.visible_library_ids,
                resolved.include_types.as_deref(),
                resolved.parent_id,
                recursive,
                resolved.access.parental_rating_limit,
                resolved.access.policy_tags(),
                resolved.access.policy_inclusive(),
                search.as_deref(),
                enable_chinese_search,
                descending,
                start,
                limit,
            )
            .await?;
            let total = rows.first().map(|(_, total)| *total as usize).unwrap_or(0);
            let items: Vec<String> = rows.into_iter().filter_map(|(name, _)| name).collect();
            Ok(json!({
                "Items": items,
                "TotalRecordCount": total,
            }))
        })
        .await?;
    let items = json_string_items(&value);
    let total = if include_total {
        value
            .get("TotalRecordCount")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize
    } else {
        0
    };
    Ok(PersonTaxonomyPage::Names {
        page: PagedTaxonomyValues { items, total },
        access: resolved.access,
    })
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
        return Ok(Json(empty_items_value()));
    }
    let values = taxonomy_values_for_query(&state, &q, &auth, TaxonomyKind::Genres).await?;
    Ok(Json(genre_taxonomy_result(&state, values, &q).await?))
}

async fn get_genre(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(name): Path<String>,
    Query(q): Query<TaxonomyQuery>,
) -> AppResult<impl IntoResponse> {
    let row = ensure_visible_genre(&state, &auth, &name, &q).await?;
    Ok(Json(
        genre_detail_item(&state, row, has_explicit_query_user_id(&q)).await?,
    ))
}

async fn get_genre_image(
    method: Method,
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((name, image_type)): Path<(String, String)>,
    Query(q): Query<ImageQuery>,
    headers: HeaderMap,
) -> Response {
    serve_genre_image(
        &state,
        &auth,
        &name,
        &image_type,
        0,
        method != Method::HEAD,
        q,
        &headers,
    )
    .await
}

async fn get_genre_image_by_index(
    method: Method,
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((name, image_type, index)): Path<(String, String, i32)>,
    Query(q): Query<ImageQuery>,
    headers: HeaderMap,
) -> Response {
    serve_genre_image(
        &state,
        &auth,
        &name,
        &image_type,
        index,
        method != Method::HEAD,
        q,
        &headers,
    )
    .await
}

async fn list_favorite_persons(
    state: &ApiState,
    q: &TaxonomyQuery,
    user_id: Uuid,
    is_favorite: bool,
) -> AppResult<Value> {
    let access = crate::routes::access::UserAccessContext::load(state, user_id).await?;
    let include_types = q.include_item_types.as_deref().map(parse_csv_lowercase);
    let parent_id = parse_optional_parent_id(q.parent_id.as_deref())?;
    let resolved = resolve_taxonomy_scope(state, access, user_id, parent_id, include_types).await?;
    if resolved.force_empty {
        return Ok(empty_items_value());
    }
    let policy = resolved.access.visibility_policy();
    let recursive = q.recursive.unwrap_or(true);
    let search_term = q
        .search_term
        .as_deref()
        .map(str::trim)
        .filter(|term| !term.is_empty());
    let sort_spec = SortSpec::parse(q.sort_by.as_deref(), q.sort_order.as_deref());
    let enable_chinese_search = state.search_sort_flags().await.enable_chinese_search;
    let filter = emby_db::repo::people::PeopleFavoriteFilter {
        user_id,
        is_favorite,
        include_item_types: resolved.include_types.as_deref(),
        parent_id: resolved.parent_id,
        recursive,
        entity_ids: resolved.scoped_entity_ids.as_deref(),
    };
    let (rows, total) = emby_db::repo::people::people_page(
        &state.db,
        &resolved.access.visible_library_ids,
        policy,
        Some(&filter),
        search_term,
        enable_chinese_search,
        sort_spec.is_primary_date_created(),
        sort_spec.primary_direction.is_descending(),
        false,
        q.start_index.unwrap_or(0),
        q.limit.unwrap_or(i64::MAX),
        q.enable_total_record_count != Some(false),
    )
    .await?;
    let include_user_data = has_explicit_query_user_id(q);
    let mut items = rows
        .into_iter()
        .map(person_record_from_stored)
        .map(|person| person_record_to_dto(person, Some(state.config.server_id.as_str())))
        .map(|person| project_item_dto(person, ItemProjection::Person, q.fields.as_deref(), None))
        .map(|mut person| {
            if include_user_data {
                person["UserData"] = default_user_data_with_favorite(is_favorite);
            }
            person
        })
        .collect::<Vec<_>>();
    // The page size and count are already SQL-scoped. Preserve Emby's
    // empty-page total convention used by the other taxonomy endpoints.
    if q.limit == Some(0) {
        items.clear();
    }
    Ok(json!({
        "Items": items,
        "TotalRecordCount": total,
    }))
}

async fn person_rows_to_taxonomy_items(
    state: &ApiState,
    q: &TaxonomyQuery,
    user_id: Uuid,
    rows: Vec<emby_db::repo::people::PersonRow>,
) -> AppResult<Vec<Value>> {
    let include_user_data = has_explicit_query_user_id(q);
    let favorite_person_ids = if include_user_data && !rows.is_empty() {
        let person_ids: Vec<i64> = rows.iter().map(|person| person.id).collect();
        emby_db::repo::people::favorite_ids(&state.db, user_id, &person_ids).await?
    } else {
        Default::default()
    };
    let server_id = Some(state.config.server_id.as_str());
    let mut items = Vec::with_capacity(rows.len());
    for row in rows {
        let person_id = row.id;
        let dto = person_record_to_dto(person_record_from_stored(row), server_id);
        let mut item = project_item_dto(dto, ItemProjection::Person, q.fields.as_deref(), None);
        if include_user_data {
            item["UserData"] =
                default_user_data_with_favorite(favorite_person_ids.contains(&person_id));
        }
        items.push(item);
    }
    Ok(items)
}

async fn person_names_to_taxonomy_items(
    state: &ApiState,
    q: &TaxonomyQuery,
    user_id: Uuid,
    names: &[String],
    access: &crate::routes::access::UserAccessContext,
) -> AppResult<Vec<Value>> {
    if names.is_empty() {
        return Ok(Vec::new());
    }
    let stored_people = emby_db::repo::people::get_by_names_in_libraries(
        &state.db,
        names,
        &access.visible_library_ids,
        access.visibility_policy(),
    )
    .await?
    .into_iter()
    .map(|person| {
        (
            person.name.to_lowercase(),
            person_record_to_dto(
                person_record_from_stored(person),
                Some(state.config.server_id.as_str()),
            ),
        )
    })
    .collect::<HashMap<_, _>>();

    let include_user_data = has_explicit_query_user_id(q);
    let favorite_person_ids = if include_user_data {
        let person_ids = stored_people
            .values()
            .filter_map(|person| person.id.as_deref()?.parse::<i64>().ok())
            .collect::<Vec<_>>();
        emby_db::repo::people::favorite_ids(&state.db, user_id, &person_ids).await?
    } else {
        Default::default()
    };

    let mut items = Vec::with_capacity(names.len());
    for name in names {
        if let Some(person) = stored_people.get(&name.to_lowercase()).cloned() {
            let mut item =
                project_item_dto(person, ItemProjection::Person, q.fields.as_deref(), None);
            if include_user_data {
                let is_favorite = item
                    .get("Id")
                    .and_then(Value::as_str)
                    .and_then(|id| id.parse::<i64>().ok())
                    .is_some_and(|id| favorite_person_ids.contains(&id));
                item["UserData"] = default_user_data_with_favorite(is_favorite);
            }
            items.push(item);
        } else {
            let mut item = json!({
                "Name": name,
                "Id": taxonomy_id("Person", name),
                "Type": "Person",
                "ImageTags": {},
                "BackdropImageTags": [],
                "ServerId": &state.config.server_id,
            });
            if include_user_data {
                item["UserData"] = default_user_data_json();
            }
            items.push(item);
        }
    }
    Ok(items)
}

async fn list_persons(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(q): Query<TaxonomyQuery>,
) -> AppResult<impl IntoResponse> {
    let user_id = taxonomy_user_id(&auth, q.user_id.as_deref())?;
    if let Some(is_favorite) = taxonomy_requested_is_favorite(&q) {
        return Ok(Json(
            list_favorite_persons(&state, &q, user_id, is_favorite).await?,
        ));
    }
    let (items, total) = match person_taxonomy_page_for_query(&state, &q, &auth).await? {
        PersonTaxonomyPage::FastRows { rows, total } => (
            person_rows_to_taxonomy_items(&state, &q, user_id, rows).await?,
            total,
        ),
        PersonTaxonomyPage::Names { page, access } => (
            person_names_to_taxonomy_items(&state, &q, user_id, &page.items, &access).await?,
            page.total,
        ),
    };
    Ok(Json(json!({
        "Items": items,
        "TotalRecordCount": total
    })))
}

fn taxonomy_requested_is_favorite(q: &TaxonomyQuery) -> Option<bool> {
    favorite_filter(q.is_favorite, q.filters.as_deref())
}

async fn get_person(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(name): Path<String>,
    Query(q): Query<TaxonomyQuery>,
) -> AppResult<impl IntoResponse> {
    let user_id = taxonomy_user_id(&auth, q.user_id.as_deref())?;
    let (canonical_name, date_created) =
        visible_taxonomy_value(&state, &auth, &name, TaxonomyKind::People, &q).await?;
    let mut person = find_person_item_dto_for_user(&state, user_id, &canonical_name)
        .await?
        .ok_or_else(emby_object_ref_error)?;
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
    method: Method,
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((name, image_type)): Path<(String, String)>,
    Query(q): Query<ImageQuery>,
    headers: HeaderMap,
) -> Response {
    if !image_type.eq_ignore_ascii_case("Primary") {
        return StatusCode::NOT_FOUND.into_response();
    }
    serve_person_image(
        &state,
        auth.user_id,
        &name,
        method != Method::HEAD,
        &q.normalized(),
        &headers,
    )
    .await
}

async fn get_person_image_by_index(
    method: Method,
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((name, image_type, index)): Path<(String, String, i32)>,
    Query(q): Query<ImageQuery>,
    headers: HeaderMap,
) -> Response {
    if index != 0 || !image_type.eq_ignore_ascii_case("Primary") {
        return StatusCode::NOT_FOUND.into_response();
    }
    serve_person_image(
        &state,
        auth.user_id,
        &name,
        method != Method::HEAD,
        &q.normalized(),
        &headers,
    )
    .await
}

async fn list_studios(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(q): Query<TaxonomyQuery>,
) -> AppResult<impl IntoResponse> {
    if taxonomy_requested_is_favorite(&q) == Some(true) {
        let _ = taxonomy_user_id(&auth, q.user_id.as_deref())?;
        return Ok(Json(empty_items_value()));
    }
    let values = taxonomy_values_for_query(&state, &q, &auth, TaxonomyKind::Studios).await?;
    let enable_chinese_search = state.search_sort_flags().await.enable_chinese_search;
    Ok(Json(taxonomy_result(
        values,
        &q,
        "Studio",
        &state.config.server_id,
        enable_chinese_search,
    )))
}

async fn get_studio(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(name): Path<String>,
    Query(q): Query<TaxonomyQuery>,
) -> AppResult<impl IntoResponse> {
    let (canonical_name, date_created) =
        visible_taxonomy_value(&state, &auth, &name, TaxonomyKind::Studios, &q).await?;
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

async fn studio_image_not_found(Extension(_auth): Extension<AuthenticatedUser>) -> Response {
    StatusCode::NOT_FOUND.into_response()
}

async fn list_official_ratings(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(q): Query<TaxonomyQuery>,
) -> AppResult<impl IntoResponse> {
    let policy_user_id = taxonomy_user_id(&auth, q.user_id.as_deref())?;
    if taxonomy_requested_is_favorite(&q) == Some(true) {
        return Ok(Json(empty_items_value()));
    }
    let access = crate::routes::access::UserAccessContext::load(&state, policy_user_id).await?;
    let include_types = q.include_item_types.as_deref().map(parse_csv_lowercase);
    let parent_id = parse_optional_parent_id(q.parent_id.as_deref())?;
    let resolved =
        resolve_taxonomy_scope(&state, access, policy_user_id, parent_id, include_types).await?;
    if resolved.force_empty {
        return Ok(Json(empty_items_value()));
    }
    let rows = emby_db::repo::taxonomy::list_official_ratings_scoped(
        &state.db,
        &resolved.access.visible_library_ids,
        resolved.include_types.as_deref(),
        resolved.parent_id,
        q.recursive.unwrap_or(true),
        resolved.access.parental_rating_limit,
        resolved.access.policy_tags(),
        resolved.access.policy_inclusive(),
        resolved.scoped_entity_ids.as_deref(),
    )
    .await?;
    let enable_chinese_search = state.search_sort_flags().await.enable_chinese_search;
    let page = paged_taxonomy_values(rows, &q, enable_chinese_search);
    let ratings: Vec<Value> = page.items.iter().map(|r| json!({ "Name": r })).collect();
    let total = if q.enable_total_record_count == Some(false) {
        0
    } else {
        page.total
    };
    Ok(Json(json!({
        "Items": ratings,
        "TotalRecordCount": total
    })))
}

#[allow(clippy::too_many_arguments)]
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
    let image_type = emby_app::image_store::canonical_image_type(image_type);
    let taxonomy_query = TaxonomyQuery::default();
    let genre = match ensure_visible_genre(state, auth, name, &taxonomy_query).await {
        Ok(genre) => genre,
        Err(error) => return error.into_response(),
    };
    let row = match emby_db::repo::images::get_owner_image(
        &state.db,
        "Genre",
        genre.id,
        &image_type,
        index,
    )
    .await
    {
        Ok(row) => row,
        Err(error) => return error.into_response(),
    };
    let Some(img) = row else {
        return missing_genre_image_response(name, &image_type, include_body);
    };
    if let StoredImageOutcome::Served(response) =
        serve_stored_image_row(state, auth.user_id, &img, &q, request_headers, include_body).await
    {
        return response;
    }

    // An upload can reuse both the slot and the row ID. Only prune the exact
    // path observed missing, and leave any replacement's metadata untouched.
    match emby_db::repo::images::delete_missing_file_record(
        &state.db, img.id, &img.path, "Genre", genre.id,
    )
    .await
    {
        Ok(true) => state.invalidate_media_read_cache().await,
        Ok(false) => {}
        Err(error) => {
            tracing::warn!(
                genre_id = genre.id,
                image_id = img.id,
                %error,
                "Cannot remove stale genre image row"
            );
        }
    }
    missing_genre_image_response(name, &image_type, include_body)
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

#[cfg(test)]
mod tests {
    use super::{
        TaxonomyQuery, default_user_data_json, taxonomy_detail_item, taxonomy_requested_is_favorite,
    };
    use chrono::TimeZone;
    use serde_json::json;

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
    fn taxonomy_query_parses_enable_total_record_count_case_insensitively() {
        let omitted = serde_urlencoded::from_str::<TaxonomyQuery>("");
        assert_eq!(omitted.ok().and_then(|q| q.enable_total_record_count), None);

        let lower_false =
            serde_urlencoded::from_str::<TaxonomyQuery>("EnableTotalRecordCount=false");
        assert_eq!(
            lower_false.ok().and_then(|q| q.enable_total_record_count),
            Some(false)
        );

        let mixed_false =
            serde_urlencoded::from_str::<TaxonomyQuery>("enableTotalRecordCount=False");
        assert_eq!(
            mixed_false.ok().and_then(|q| q.enable_total_record_count),
            Some(false)
        );

        let upper_true = serde_urlencoded::from_str::<TaxonomyQuery>("enabletotalrecordcount=TRUE");
        assert_eq!(
            upper_true.ok().and_then(|q| q.enable_total_record_count),
            Some(true)
        );

        let invalid = serde_urlencoded::from_str::<TaxonomyQuery>("EnableTotalRecordCount=maybe");
        assert!(invalid.is_err());
    }
}
