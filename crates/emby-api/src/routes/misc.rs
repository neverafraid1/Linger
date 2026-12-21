//! BrandingService + WebAppService + OpenApiService + NotificationsService + misc route handlers.

use axum::{
    Json, Router,
    body::Body,
    extract::{Extension, Query, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use emby_core::error::{AppError, AppResult};
use emby_db::repo::items::SortDirection;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::OnceLock;
use uuid::Uuid;

use crate::middleware::auth::AuthenticatedUser;
use crate::middleware::public_ids::resolve_optional_parent_id;
use crate::routes::access::{
    apply_tag_visibility_policy, parental_rating_limit, visible_library_ids,
};
use crate::state::ApiState;

const OPENAPI_SOURCE: &str =
    include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../openapi.json"));
const OPENAPI_EXCLUDED_PATHS: [&str; 6] = [
    "/Items/{Id}/ClearChapterImage",
    "/Items/{Id}/ClearIntro",
    "/Items/{Id}/ClearMediaInfo",
    "/Items/{Id}/DeletePerson",
    "/Items/{ItemId}/Lock",
    "/Library/VirtualFolders/Copy",
];

fn openapi_document() -> &'static str {
    static DOCUMENT: OnceLock<String> = OnceLock::new();
    DOCUMENT.get_or_init(|| {
        let mut document: Value = serde_json::from_str(OPENAPI_SOURCE)
            .expect("checked-in OpenAPI document must be valid JSON");
        if let Some(paths) = document.get_mut("paths").and_then(Value::as_object_mut) {
            for path in OPENAPI_EXCLUDED_PATHS {
                paths.remove(path);
            }
        }
        serde_json::to_string(&document).expect("OpenAPI document must serialize")
    })
}

pub fn router() -> Router<ApiState> {
    Router::new()
        // Branding
        .route("/Branding/Configuration", get(get_branding_config))
        .route("/Branding/Css", get(get_branding_css))
        .route("/Branding/Css.css", get(get_branding_css))
        // OpenAPI
        .route("/openapi", get(serve_openapi))
        .route("/openapi.json", get(serve_openapi))
        .route("/swagger", get(serve_openapi))
        .route("/swagger.json", get(serve_openapi))
        // Item types
        .route("/ItemTypes", get(list_item_types))
        // Query dictionaries used by filters/search UI
        .route("/Tags", get(list_tags))
        .route("/VideoCodecs", get(list_video_codecs))
        .route("/Containers", get(list_containers))
        .route("/StreamLanguages", get(list_stream_languages))
        .route("/SubtitleCodecs", get(list_subtitle_codecs))
        .route("/ExtendedVideoTypes", get(list_extended_video_types))
        .route("/Years", get(list_years))
        // Trailers
        .route("/Trailers", get(find_trailers))
        // Localization
        .route("/Localization/Countries", get(list_countries))
        .route("/Localization/Cultures", get(list_cultures))
        .route("/Localization/Options", get(list_localization_options))
        .route("/Localization/ParentalRatings", get(list_parental_ratings))
        // Features
        .route("/Features", get(list_features))
        // Web
        .route("/web/ConfigurationPage", get(web_config_page))
        .route("/web/ConfigurationPages", get(web_config_pages))
        .route("/web/strings", get(web_strings))
        .route("/web/stringset", get(web_stringset))
}

async fn get_branding_config() -> Response {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json; charset=utf-8")],
        r#"{"LoginDisclaimer":"","CustomCss":""}"#,
    )
        .into_response()
}

async fn get_branding_css() -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/css")
        .body(Body::empty())
        .unwrap()
}

async fn serve_openapi() -> Response {
    // The client-visible contract must not depend on the container working
    // directory. Embedding the checked-in specification also avoids a disk
    // read for this public endpoint.
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(openapi_document()))
        .unwrap()
}

async fn list_item_types(Extension(_auth): Extension<AuthenticatedUser>) -> impl IntoResponse {
    let items = json!([
        { "Name": "UserView" },
        { "Name": "Folder" }
    ]);
    Json(json!({
        "Items": items,
        "TotalRecordCount": 2
    }))
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct TagQuery {
    #[serde(alias = "userId", alias = "userid", alias = "UserID")]
    user_id: Option<String>,
    #[serde(alias = "parentId", alias = "parentid", alias = "ParentID")]
    parent_id: Option<String>,
    #[serde(alias = "includeItemTypes", alias = "includeitemtypes")]
    include_item_types: Option<String>,
    #[serde(alias = "recursive")]
    recursive: Option<bool>,
    #[serde(alias = "startIndex", alias = "startindex")]
    #[serde(deserialize_with = "crate::query::empty_i64_as_none")]
    start_index: Option<i64>,
    #[serde(alias = "limit")]
    #[serde(deserialize_with = "crate::query::empty_i64_as_none")]
    limit: Option<i64>,
    #[serde(alias = "sortBy", alias = "sortby")]
    sort_by: Option<String>,
    #[serde(alias = "sortOrder", alias = "sortorder")]
    sort_order: Option<String>,
}

type DictionaryMediaRow = emby_db::repo::taxonomy::DictionaryMediaRow;

enum DictionaryKind {
    Tags,
    VideoCodecs,
    Containers,
    StreamLanguages,
    SubtitleCodecs,
    ExtendedVideoTypes,
    Years,
}

async fn list_tags(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(q): Query<TagQuery>,
) -> AppResult<impl IntoResponse> {
    list_tag_dictionary(state, auth, q, DictionaryKind::Tags).await
}

async fn list_video_codecs(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(q): Query<TagQuery>,
) -> AppResult<impl IntoResponse> {
    list_tag_dictionary(state, auth, q, DictionaryKind::VideoCodecs).await
}

async fn list_containers(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(q): Query<TagQuery>,
) -> AppResult<impl IntoResponse> {
    list_tag_dictionary(state, auth, q, DictionaryKind::Containers).await
}

async fn list_stream_languages(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(q): Query<TagQuery>,
) -> AppResult<impl IntoResponse> {
    list_tag_dictionary(state, auth, q, DictionaryKind::StreamLanguages).await
}

async fn list_subtitle_codecs(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(q): Query<TagQuery>,
) -> AppResult<impl IntoResponse> {
    list_tag_dictionary(state, auth, q, DictionaryKind::SubtitleCodecs).await
}

async fn list_extended_video_types(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(q): Query<TagQuery>,
) -> AppResult<impl IntoResponse> {
    list_tag_dictionary(state, auth, q, DictionaryKind::ExtendedVideoTypes).await
}

async fn list_years(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(q): Query<TagQuery>,
) -> AppResult<impl IntoResponse> {
    list_tag_dictionary(state, auth, q, DictionaryKind::Years).await
}

async fn list_tag_dictionary(
    state: ApiState,
    auth: AuthenticatedUser,
    q: TagQuery,
    kind: DictionaryKind,
) -> AppResult<impl IntoResponse> {
    let user_id = requested_user_id(&auth, q.user_id.as_deref())?;
    let visible_libraries = visible_library_ids(&state, user_id).await?;
    let projection = match &kind {
        DictionaryKind::Tags => emby_db::repo::taxonomy::DictionaryProjection::Tags,
        DictionaryKind::Years => emby_db::repo::taxonomy::DictionaryProjection::Years,
        _ => emby_db::repo::taxonomy::DictionaryProjection::Full,
    };
    let include_types = q.include_item_types.as_deref().map(parse_csv_lowercase);
    let parent_id = resolve_optional_parent_id(&state.inner, q.parent_id.as_deref()).await?;
    let recursive = q.recursive.unwrap_or(true);
    let rows = emby_db::repo::taxonomy::list_dictionary_media_rows(
        &state.db,
        projection,
        &video_item_types(),
        &visible_libraries,
        include_types.as_deref(),
        parent_id,
        recursive,
    )
    .await?;

    let mut values = Vec::new();
    for row in rows {
        collect_dictionary_values(&row, &kind, &mut values);
    }

    Ok(Json(tag_result(values, &q, &kind)))
}

fn video_item_types() -> Vec<&'static str> {
    vec!["Movie", "Series", "Season", "Episode", "Video", "Trailer"]
}

fn parse_csv_lowercase(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase)
        .collect()
}

fn collect_dictionary_values(
    row: &DictionaryMediaRow,
    kind: &DictionaryKind,
    values: &mut Vec<String>,
) {
    match kind {
        DictionaryKind::Tags => {
            if let Some(tags) = row.tags.as_array() {
                values.extend(tags.iter().filter_map(json_string_value));
            }
        }
        DictionaryKind::VideoCodecs => {
            push_optional_value(values, row.video_codec.as_deref());
            for stream in media_stream_objects(&row.media_streams) {
                if stream_type(stream).is_some_and(|kind| kind.eq_ignore_ascii_case("Video")) {
                    push_optional_value(values, stream.get("Codec").and_then(Value::as_str));
                }
            }
        }
        DictionaryKind::Containers => {
            if let Some(container) = row.container.as_deref() {
                for part in container.split([',', ';', '|']) {
                    push_optional_value(values, Some(part));
                }
            }
        }
        DictionaryKind::StreamLanguages => {
            for stream in media_stream_objects(&row.media_streams) {
                push_optional_value(values, stream.get("Language").and_then(Value::as_str));
            }
        }
        DictionaryKind::SubtitleCodecs => {
            for stream in media_stream_objects(&row.media_streams) {
                if stream_type(stream).is_some_and(|kind| kind.eq_ignore_ascii_case("Subtitle")) {
                    push_optional_value(values, stream.get("Codec").and_then(Value::as_str));
                }
            }
        }
        DictionaryKind::ExtendedVideoTypes => {
            for stream in media_stream_objects(&row.media_streams) {
                if !stream_type(stream).is_some_and(|kind| kind.eq_ignore_ascii_case("Video")) {
                    continue;
                }
                push_optional_value(
                    values,
                    stream
                        .get("ExtendedVideoType")
                        .and_then(Value::as_str)
                        .or_else(|| stream.get("VideoRangeType").and_then(Value::as_str))
                        .or_else(|| stream.get("VideoRange").and_then(Value::as_str)),
                );
            }
        }
        DictionaryKind::Years => {
            if let Some(year) = row.production_year {
                values.push(year.to_string());
            }
        }
    }
}

fn media_stream_objects(
    media_streams: &Value,
) -> impl Iterator<Item = &serde_json::Map<String, Value>> {
    media_streams
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
}

fn stream_type(stream: &serde_json::Map<String, Value>) -> Option<&str> {
    stream
        .get("Type")
        .or_else(|| stream.get("StreamType"))
        .and_then(Value::as_str)
}

fn json_string_value(value: &Value) -> Option<String> {
    value
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn push_optional_value(values: &mut Vec<String>, value: Option<&str>) {
    if let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) {
        values.push(value.to_string());
    }
}

fn tag_result(values: Vec<String>, q: &TagQuery, kind: &DictionaryKind) -> Value {
    let mut unique = BTreeMap::<String, String>::new();
    for value in values {
        let value = value.trim();
        if value.is_empty() {
            continue;
        }
        unique
            .entry(value.to_ascii_lowercase())
            .or_insert_with(|| value.to_string());
    }
    let mut all_values: Vec<String> = unique.into_values().collect();
    if matches!(kind, DictionaryKind::Years) {
        all_values.sort_by(
            |left, right| match (left.parse::<i32>(), right.parse::<i32>()) {
                (Ok(a), Ok(b)) => a.cmp(&b),
                _ => left.cmp(right),
            },
        );
    }
    let _ = &q.sort_by;
    if SortDirection::parse_first(q.sort_order.as_deref()).is_descending() {
        all_values.reverse();
    }
    let total = all_values.len();
    let start = q.start_index.unwrap_or(0).max(0) as usize;
    let limit = q
        .limit
        .unwrap_or_else(|| all_values.len().saturating_sub(start) as i64)
        .max(0) as usize;
    let items: Vec<Value> = all_values
        .iter()
        .skip(start)
        .take(limit)
        .map(|value| {
            if matches!(kind, DictionaryKind::Years) {
                json!({ "Name": value })
            } else {
                json!({
                    "Name": value,
                    "Id": value,
                })
            }
        })
        .collect();
    json!({
        "Items": items,
        "TotalRecordCount": total,
    })
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct TrailersQuery {
    user_id: Option<String>,
    #[serde(deserialize_with = "crate::query::empty_i64_as_none")]
    start_index: Option<i64>,
    #[serde(deserialize_with = "crate::query::empty_i64_as_none")]
    limit: Option<i64>,
}

async fn find_trailers(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(q): Query<TrailersQuery>,
) -> AppResult<impl IntoResponse> {
    use crate::routes::items::row_to_dto_with_server_id;
    use emby_db::repo::items::ItemQuery;
    use emby_dto::base_item::BaseItemDto;
    use emby_dto::query::QueryResult;

    let user_id = requested_user_id(&auth, q.user_id.as_deref())?;
    let mut query = ItemQuery {
        item_type: Some("Trailer".into()),
        library_ids: Some(visible_library_ids(&state, user_id).await?),
        parental_rating_limit: parental_rating_limit(&state, user_id).await?,
        start_index: q.start_index.unwrap_or(0),
        limit: q.limit,
        ..Default::default()
    };
    apply_tag_visibility_policy(&state, user_id, &mut query).await?;
    let result = emby_db::repo::items::query_items(&state.db, &query).await?;
    let items: Vec<BaseItemDto> = result
        .items
        .into_iter()
        .map(|row| row_to_dto_with_server_id(row, Some(state.config.server_id.as_str())))
        .collect();
    let total = result.total_count as i32;
    Ok(Json(QueryResult {
        items,
        total_record_count: total,
        start_index: query.start_index as i32,
    }))
}

fn requested_user_id(auth: &AuthenticatedUser, requested: Option<&str>) -> AppResult<Uuid> {
    let requested = requested
        .map(|value| {
            Uuid::parse_str(value).map_err(|_| AppError::ValidationError("Invalid user ID".into()))
        })
        .transpose()?
        .unwrap_or(auth.user_id);
    if !auth.is_admin && requested != auth.user_id {
        return Err(AppError::Forbidden(
            "Cannot access another user's media".into(),
        ));
    }
    Ok(requested)
}

fn localization_payload(payload: &str) -> Value {
    serde_json::from_str(payload).unwrap_or_else(|_| json!([]))
}

async fn list_countries(Extension(_auth): Extension<AuthenticatedUser>) -> impl IntoResponse {
    Json(localization_payload(
        crate::localization_data::COUNTRIES_JSON,
    ))
}

async fn list_cultures(Extension(_auth): Extension<AuthenticatedUser>) -> impl IntoResponse {
    Json(localization_payload(
        crate::localization_data::CULTURES_JSON,
    ))
}

async fn list_localization_options(
    Extension(_auth): Extension<AuthenticatedUser>,
) -> impl IntoResponse {
    Json(localization_payload(crate::localization_data::OPTIONS_JSON))
}

async fn list_parental_ratings(
    Extension(_auth): Extension<AuthenticatedUser>,
) -> impl IntoResponse {
    Json(crate::routes::metadata::parental_rating_options())
}

async fn list_features(Extension(_auth): Extension<AuthenticatedUser>) -> impl IntoResponse {
    Json(json!([
        { "Name": "Notifications", "Id": "notifications", "FeatureType": "User" },
        { "Name": "Trakt", "Id": "trakt", "FeatureType": "User" },
        { "Name": "Webhooks", "Id": "notifications.webhooknotifications", "FeatureType": "User" },
    ]))
}

async fn web_config_page(Extension(_auth): Extension<AuthenticatedUser>) -> impl IntoResponse {
    (StatusCode::NOT_FOUND, "File not found: ")
}

async fn web_config_pages(Extension(_auth): Extension<AuthenticatedUser>) -> impl IntoResponse {
    Json(json!([]))
}

async fn web_strings(Extension(_auth): Extension<AuthenticatedUser>) -> AppResult<Response> {
    Err(AppError::PlainText {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: "Sequence contains no matching element".into(),
    })
}

async fn web_stringset(Extension(_auth): Extension<AuthenticatedUser>) -> AppResult<Response> {
    Err(AppError::PlainText {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: "Sequence contains no matching element".into(),
    })
}

#[cfg(test)]
mod tests {
    use axum::{
        body::to_bytes,
        http::{StatusCode, header},
    };

    use super::{get_branding_config, get_branding_css};

    #[tokio::test]
    async fn branding_configuration_matches_the_default_emby_response() {
        let response = get_branding_config().await;

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(header::CONTENT_TYPE).unwrap(),
            "application/json; charset=utf-8"
        );
        assert_eq!(
            to_bytes(response.into_body(), usize::MAX).await.unwrap(),
            br#"{"LoginDisclaimer":"","CustomCss":""}"#.as_slice()
        );
    }

    #[tokio::test]
    async fn branding_css_is_empty_until_custom_css_is_configured() {
        let response = get_branding_css().await;

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(header::CONTENT_TYPE).unwrap(),
            "text/css"
        );
        assert!(
            to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap()
                .is_empty()
        );
    }
}
