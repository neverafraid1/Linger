//! ItemLookupService + ItemRefreshService + ItemUpdateService + RemoteImageService route handlers.

use std::{
    path::{Path as FsPath, PathBuf},
    sync::Arc,
};

use axum::{
    Json, Router,
    extract::{Extension, Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use emby_core::{
    error::{AppError, AppResult},
    state::WsMessage,
};
use emby_metadata::provider::{MediaType, MetadataProvider, MetadataSearchResult};
use futures_util::{StreamExt, stream};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::middleware::auth::AuthenticatedUser;
use crate::middleware::public_ids::resolve_media_resource_id_cached;
use crate::routes::access::require_item_access;
use crate::routes::images::save_remote_image;
use crate::state::ApiState;

mod refresh;
mod remote_images;
mod search;

#[cfg(test)]
mod tests;

use refresh::*;
use remote_images::*;
use search::*;

pub fn router() -> Router<ApiState> {
    Router::new()
        .route("/Items/{id}/ExternalIdInfos", get(get_external_id_infos))
        .route("/Items/{id}/MetadataEditor", get(get_metadata_editor))
        .route("/Items/{id}/RemoteImages", get(get_remote_images))
        .route(
            "/Items/{id}/RemoteImages/Providers",
            get(get_remote_image_providers),
        )
        .route(
            "/Items/{id}/RemoteImages/Download",
            post(download_remote_image),
        )
        .route("/Items/{id}/Refresh", post(refresh_item_metadata))
        .route("/Items/Metadata/Reset", post(reset_item_metadata))
        .route(
            "/Items/RemoteSearch/Movie",
            post(|s, a, b| search_remote_handler(s, a, b, "Movie")),
        )
        .route(
            "/Items/RemoteSearch/Series",
            post(|s, a, b| search_remote_handler(s, a, b, "Series")),
        )
        .route("/Items/RemoteSearch/Trailer", post(search_empty))
        .route("/Items/RemoteSearch/Book", post(search_empty))
        .route("/Items/RemoteSearch/Game", post(search_empty))
        .route(
            "/Items/RemoteSearch/BoxSet",
            post(|s, a, b| search_remote_handler(s, a, b, "BoxSet")),
        )
        .route("/Items/RemoteSearch/MusicVideo", post(search_empty))
        .route("/Items/RemoteSearch/MusicAlbum", post(search_empty))
        .route("/Items/RemoteSearch/MusicArtist", post(search_empty))
        .route(
            "/Items/RemoteSearch/Person",
            post(|s, a, b| search_remote_handler(s, a, b, "Person")),
        )
        .route("/Items/RemoteSearch/Image", get(get_remote_search_image))
        .route("/Items/RemoteSearch/Apply/{id}", post(apply_search_result))
    // NOTE: POST /Items/{id} (update_item) is merged into items.rs to avoid route conflict
}

pub(super) fn external_id_infos_for_item(
    item_type: &str,
    provider_ids: &std::collections::HashMap<String, String>,
) -> Vec<Value> {
    let douban = || {
        json!({
            "Name": "Douban",
            "Key": "Douban",
            "Website": "https://www.douban.com",
            "UrlFormatString": "https://movie.douban.com/subject/{0}/",
            "IsSupportedAsIdentifier": false,
        })
    };
    let imdb_title = || {
        json!({
            "Name": "IMDb",
            "Key": "Imdb",
            "Website": "https://www.imdb.com",
            "UrlFormatString": "https://www.imdb.com/title/{0}",
            "IsSupportedAsIdentifier": true,
        })
    };
    let tvdb = |url_format: Value| {
        json!({
            "Name": "TheTVDB",
            "Key": "Tvdb",
            "Website": "https://www.thetvdb.com",
            "UrlFormatString": url_format,
            "IsSupportedAsIdentifier": true,
        })
    };

    match item_type {
        "Series" => {
            let mut infos = vec![douban(), imdb_title()];
            if let Some(tmdb_id) = provider_ids.get("Tmdb") {
                infos.push(json!({
                    "Name": "MovieDb Episode Group",
                    "Key": "TmdbEg",
                    "Website": "https://www.themoviedb.org",
                    "UrlFormatString": format!(
                        "https://www.themoviedb.org/tv/{tmdb_id}/episode_group/{{0}}"
                    ),
                    "IsSupportedAsIdentifier": false,
                }));
            }
            infos.extend([
                json!({
                    "Name": "TheMovieDb",
                    "Key": "Tmdb",
                    "Website": "https://www.themoviedb.org",
                    "UrlFormatString": "https://www.themoviedb.org/tv/{0}",
                    "IsSupportedAsIdentifier": true,
                }),
                tvdb(json!("https://thetvdb.com/?tab=series&id={0}")),
                json!({
                    "Name": "Zap2It",
                    "Key": "Zap2It",
                    "Website": "https://tvlistings.zap2it.com",
                    "UrlFormatString": "https://tvlistings.zap2it.com/overview.html?programSeriesId={0}",
                    "IsSupportedAsIdentifier": false,
                }),
            ]);
            infos
        }
        "Season" => vec![douban(), tvdb(Value::Null)],
        "Episode" => vec![
            imdb_title(),
            tvdb(json!("https://thetvdb.com/?tab=episode&id={0}")),
        ],
        "Person" => vec![
            json!({
                "Name": "IMDb",
                "Key": "Imdb",
                "Website": "https://www.imdb.com",
                "UrlFormatString": "https://www.imdb.com/name/{0}",
                "IsSupportedAsIdentifier": true,
            }),
            json!({
                "Name": "TheMovieDb",
                "Key": "Tmdb",
                "Website": "https://www.themoviedb.org",
                "UrlFormatString": "https://www.themoviedb.org/person/{0}",
                "IsSupportedAsIdentifier": true,
            }),
            tvdb(json!("https://thetvdb.com/people/{0}")),
        ],
        "BoxSet" => vec![json!({
            "Name": "TheMovieDb",
            "Key": "Tmdb",
            "Website": "https://www.themoviedb.org",
            "UrlFormatString": "https://www.themoviedb.org/collection/{0}",
            "IsSupportedAsIdentifier": true,
        })],
        _ => vec![
            douban(),
            imdb_title(),
            json!({
                "Name": "TheMovieDb",
                "Key": "Tmdb",
                "Website": "https://www.themoviedb.org",
                "UrlFormatString": "https://www.themoviedb.org/movie/{0}",
                "IsSupportedAsIdentifier": true,
            }),
            tvdb(json!("https://thetvdb.com/dereferrer/movie/{0}")),
        ],
    }
}

pub(super) async fn get_external_id_infos(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
) -> AppResult<impl IntoResponse> {
    let Some(resource) = find_metadata_read_resource(&state, &auth, &id).await? else {
        // Emby intentionally treats a well-formed but no-longer-present id
        // as having no editable external identifiers. The other metadata
        // readers have stricter missing-item behavior below.
        return Ok(Json(json!([])));
    };
    Ok(Json(json!(external_id_infos_for_resource(&resource))))
}

pub(super) async fn get_metadata_editor(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
) -> AppResult<impl IntoResponse> {
    let resource = require_metadata_read_resource(&state, &auth, &id).await?;
    let item_type = resource.item_type();
    let provider_ids = resource.provider_ids();

    Ok(Json(json!({
        "ParentalRatingOptions": parental_rating_options(),
        "Countries": localization_payload(crate::localization_data::COUNTRIES_JSON),
        "Cultures": localization_payload(crate::localization_data::CULTURES_JSON),
        "ExternalIdInfos": external_id_infos_for_item(item_type, &provider_ids),
        "PersonExternalIdInfos": external_id_infos_for_item("Person", &provider_ids),
    })))
}

pub(super) fn localization_payload(payload: &str) -> Value {
    serde_json::from_str(payload).unwrap_or_else(|_| json!([]))
}

pub(crate) fn parental_rating_options() -> Value {
    json!([
        { "Name": "TV-Y", "Value": 1 },
        { "Name": "APPROVED", "Value": 1 },
        { "Name": "G", "Value": 1 },
        { "Name": "E", "Value": 1 },
        { "Name": "EC", "Value": 1 },
        { "Name": "TV-G", "Value": 1 },
        { "Name": "TV-Y7", "Value": 3 },
        { "Name": "TV-Y7-FV", "Value": 4 },
        { "Name": "PG", "Value": 5 },
        { "Name": "TV-PG", "Value": 5 },
        { "Name": "PG-13", "Value": 7 },
        { "Name": "T", "Value": 7 },
        { "Name": "TV-14", "Value": 8 },
        { "Name": "R", "Value": 9 },
        { "Name": "M", "Value": 9 },
        { "Name": "TV-MA", "Value": 9 },
        { "Name": "NC-17", "Value": 10 },
        { "Name": "AO", "Value": 15 },
        { "Name": "RP", "Value": 15 },
        { "Name": "UR", "Value": 15 },
        { "Name": "X", "Value": 15 },
        { "Name": "XXX", "Value": 15 },
    ])
}

pub(super) enum MetadataReadResource {
    Collection(emby_db::models::CollectionRow),
    Item(emby_db::models::MediaItemRow),
}

impl MetadataReadResource {
    pub(super) fn item_type(&self) -> &str {
        match self {
            Self::Collection(_) => "BoxSet",
            Self::Item(item) => &item.r#type,
        }
    }

    pub(super) fn provider_ids(&self) -> std::collections::HashMap<String, String> {
        let value = match self {
            Self::Collection(collection) => collection.provider_ids.clone(),
            Self::Item(item) => item.provider_ids.clone(),
        };
        serde_json::from_value(value).unwrap_or_default()
    }
}

pub(super) fn external_id_infos_for_resource(resource: &MetadataReadResource) -> Vec<Value> {
    external_id_infos_for_item(resource.item_type(), &resource.provider_ids())
}

pub(super) async fn find_metadata_read_resource(
    state: &ApiState,
    auth: &AuthenticatedUser,
    id: &str,
) -> AppResult<Option<MetadataReadResource>> {
    let Some(item_id) = parse_metadata_read_resource_id(state, id).await? else {
        return Ok(None);
    };
    if let Some(collection) = collection_for_metadata_access(state, auth, item_id).await? {
        return Ok(Some(MetadataReadResource::Collection(collection)));
    }
    if emby_db::repo::items::get_by_id(&state.db, item_id)
        .await?
        .is_none()
    {
        return Ok(None);
    }
    let item = require_item_access(state, auth.user_id, item_id).await?;
    Ok(Some(MetadataReadResource::Item(item)))
}

pub(super) async fn require_metadata_read_resource(
    state: &ApiState,
    auth: &AuthenticatedUser,
    id: &str,
) -> AppResult<MetadataReadResource> {
    find_metadata_read_resource(state, auth, id)
        .await?
        .ok_or_else(metadata_object_reference_error)
}

pub(super) async fn parse_metadata_read_resource_id(
    state: &ApiState,
    id: &str,
) -> AppResult<Option<Uuid>> {
    let resolved = resolve_media_resource_id_cached(&state.inner, id).await?;
    if resolved.is_some() || id.parse::<i64>().is_ok() {
        return Ok(resolved);
    }
    Err(metadata_guid_error())
}

pub(super) fn metadata_guid_error() -> AppError {
    AppError::PlainText {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: "Unrecognized Guid format.".into(),
    }
}

pub(super) fn metadata_object_reference_error() -> AppError {
    AppError::PlainText {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: "Object reference not set to an instance of an object.".into(),
    }
}

pub(super) fn metadata_requested_item_not_found_error() -> AppError {
    AppError::PlainText {
        status: StatusCode::NOT_FOUND,
        message: "找不到所请求的项目。可能已从服务器中删除了。".into(),
    }
}

pub(super) async fn parse_metadata_download_resource_id(
    state: &ApiState,
    id: &str,
) -> AppResult<Uuid> {
    let resolved = resolve_media_resource_id_cached(&state.inner, id).await?;
    match resolved {
        Some(item_id) => Ok(item_id),
        None if id.parse::<i64>().is_ok() => Err(metadata_requested_item_not_found_error()),
        None => Err(metadata_guid_error()),
    }
}

pub(super) async fn parse_metadata_apply_resource_id(
    state: &ApiState,
    id: &str,
) -> AppResult<Uuid> {
    let resolved = resolve_media_resource_id_cached(&state.inner, id).await?;
    match resolved {
        Some(item_id) => Ok(item_id),
        None if id.parse::<i64>().is_ok() => Err(metadata_object_reference_error()),
        None => Err(metadata_guid_error()),
    }
}
