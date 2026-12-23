//! ImageService route handlers.

use axum::{
    Json, Router,
    body::Body,
    extract::{Extension, Path, Query, State},
    http::{HeaderMap, Method, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use base64::{Engine as _, engine::general_purpose};
use emby_core::error::{AppError, AppResult};
use emby_metadata::images::{
    MAX_RENDER_DIMENSION, MAX_STORED_IMAGE_BYTES, decode_image_with_limits,
    read_image_dimensions_with_limits,
};
use futures_util::StreamExt;
use image::{GenericImageView, imageops::FilterType};
use serde::{Deserialize, Deserializer, de::Error as _};
use serde_json::{Value, json};
#[cfg(target_os = "linux")]
use std::os::fd::AsRawFd;
use std::{
    io::Read,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    path::{Path as FsPath, PathBuf},
};
use tokio_util::io::ReaderStream;
use uuid::Uuid;

use crate::middleware::auth::AuthenticatedUser;
use crate::resource_ids::{
    is_well_formed_media_id, parse_media_id, resolve_media_resource_kind_cached,
};
use crate::routes::access::can_access_library;
use crate::routes::items::find_person_record_for_user;
use crate::state::ApiState;

// Match Emby's cache directive.  Artwork URLs include an image tag, and
// conditional requests use the ETag below when a client revalidates.
// Every image URL emitted by Linlang carries the content tag.  A changed image
// gets a new tag, so the old representation is safe to cache without asking
// the server again while a client scrolls back through a library.
pub(super) const IMAGE_CACHE_CONTROL: &str = "public, max-age=31536000, immutable";
/// A remote metadata image should be far smaller than a video asset. Bound
/// administrator URL imports so a bad upstream cannot allocate unbounded RAM.
pub(super) const MAX_REMOTE_IMAGE_BYTES: usize = 32 * 1024 * 1024;
pub(super) const MAX_REMOTE_IMAGE_REDIRECTS: usize = 5;

mod person;
mod remote;
mod render;
mod serve;
mod store;

#[cfg(test)]
mod tests;

use person::*;
use remote::*;
use render::*;
use serve::*;
use store::*;

pub(crate) use person::serve_person_image;
pub(crate) use remote::{
    proxy_remote_image_response, read_remote_image_bytes, save_remote_image,
    send_remote_image_request,
};
pub use render::library_primary_image_tags;
pub(crate) use render::{
    format_to_mime, not_modified_image_response, quoted_etag, read_image_source_for_render,
    render_cached_stored_image,
};
pub(crate) use store::{
    remove_unreferenced_image_paths, save_image_bytes, save_imported_image_bytes,
    save_user_image_bytes,
};

/// Normalize standard Emby image type names to canonical PascalCase so
/// case-insensitive URL/query parameters (e.g. `primary`, `LOGO`) never
/// create duplicate DB rows or miss exact-case lookups.
pub(crate) fn canonical_image_type(image_type: &str) -> String {
    let trimmed = image_type.trim();
    match trimmed.to_ascii_lowercase().as_str() {
        "primary" => "Primary".into(),
        "art" => "Art".into(),
        "backdrop" => "Backdrop".into(),
        "banner" => "Banner".into(),
        "logo" => "Logo".into(),
        "thumb" => "Thumb".into(),
        "disc" => "Disc".into(),
        "box" => "Box".into(),
        "boxrear" => "BoxRear".into(),
        "menu" => "Menu".into(),
        "chapter" => "Chapter".into(),
        "screenshot" => "Screenshot".into(),
        "profile" => "Profile".into(),
        _ => trimmed.to_string(),
    }
}

/// Base64-encoded 64 MiB uploads expand by ~33% over the wire, so allow up to
/// 90 MiB on the image upload routes while `save_image_bytes` enforces the
/// 64 MiB decoded storage limit.
pub(super) const MAX_UPLOAD_IMAGE_BODY_BYTES: usize = 90 * 1024 * 1024;

pub fn router() -> Router<ApiState> {
    let upload_routes = Router::new()
        .route("/Items/{id}/Images/{image_type}", post(upload_image))
        .route(
            "/Items/{id}/Images/{image_type}/{index}",
            post(upload_image_by_index),
        )
        .layer(axum::extract::DefaultBodyLimit::max(
            MAX_UPLOAD_IMAGE_BODY_BYTES,
        ));

    Router::new()
        .route("/Items/{id}/Images", get(list_item_images))
        .route(
            "/Items/{id}/Images/{image_type}",
            get(serve_item_image)
                .head(serve_item_image)
                .delete(delete_image),
        )
        .route(
            "/Items/{id}/Images/{image_type}/Delete",
            post(delete_image_post),
        )
        .route(
            "/Items/{id}/Images/{image_type}/{index}",
            get(serve_item_image_by_index)
                .head(serve_item_image_by_index)
                .delete(delete_image_by_index),
        )
        .route(
            "/Items/{id}/Images/{image_type}/{index}/Delete",
            post(delete_image_by_index),
        )
        .route(
            "/Items/{id}/Images/{image_type}/{index}/Index",
            post(update_image_index),
        )
        .route(
            "/Items/{id}/Images/{image_type}/{index}/Url",
            post(update_image_from_url),
        )
        .route(
            "/Items/{id}/Images/{image_type}/{index}/{tag}/{format}/{max_width}/{max_height}/{percent_played}/{unplayed_count}",
            get(serve_item_image_with_params).head(serve_item_image_with_params),
        )
        .route(
            "/Items/{id}/Images/{image_type}/{index}/{tag}/{format}/{max_width}/{max_height}/{percent_played}/{unplayed_count}/{played_percentage}",
            get(serve_item_image_with_played_percentage).head(serve_item_image_with_played_percentage),
        )
        // 用户图片由 users.rs 处理，这里不重复注册
        .route("/Images/Remote", get(get_remote_image))
        .merge(upload_routes)
}

#[derive(Clone, Default)]
pub(crate) struct ImageQuery {
    pub(super) max_width: Option<u32>,
    pub(super) max_height: Option<u32>,
    pub(super) width: Option<u32>,
    pub(super) height: Option<u32>,
    pub(super) quality: Option<u32>,
    pub(super) tag: Option<String>,
    pub(super) format: Option<String>,
}

impl<'de> Deserialize<'de> for ImageQuery {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let values = std::collections::HashMap::<String, String>::deserialize(deserializer)?;
        let mut query = Self::default();
        for (key, value) in values {
            let value = value.trim();
            let integer = || {
                if value.is_empty() {
                    Ok(None)
                } else {
                    value.parse::<u32>().map(Some).map_err(D::Error::custom)
                }
            };
            match key.to_ascii_lowercase().as_str() {
                "maxwidth" => query.max_width = integer()?,
                "maxheight" => query.max_height = integer()?,
                "width" => query.width = integer()?,
                "height" => query.height = integer()?,
                "quality" => query.quality = integer()?,
                "tag" => query.tag = (!value.is_empty()).then(|| value.to_string()),
                "format" => query.format = (!value.is_empty()).then(|| value.to_string()),
                _ => {}
            }
        }
        Ok(query)
    }
}

impl ImageQuery {
    pub(crate) fn needs_render(&self) -> bool {
        self.max_width.is_some()
            || self.max_height.is_some()
            || self.width.is_some()
            || self.height.is_some()
            || self.quality.is_some()
            || image_format_is_supported(self.format.as_deref())
    }

    pub(crate) fn normalized(mut self) -> Self {
        self.max_width = bounded_image_dimension(self.max_width);
        self.max_height = bounded_image_dimension(self.max_height);
        self.width = bounded_image_dimension(self.width);
        self.height = bounded_image_dimension(self.height);
        self.quality = self.quality.filter(|value| *value > 0);
        if !image_format_is_supported(self.format.as_deref()) {
            self.format = None;
        }
        self
    }

    pub(super) fn with_path_options(
        mut self,
        format: String,
        max_width: String,
        max_height: String,
    ) -> Self {
        if !format.is_empty() {
            self.format = Some(format);
        }
        if let Some(value) = parse_image_dimension(&max_width) {
            self.max_width = Some(value);
        }
        if let Some(value) = parse_image_dimension(&max_height) {
            self.max_height = Some(value);
        }
        self
    }
}

pub(super) fn bounded_image_dimension(value: Option<u32>) -> Option<u32> {
    value
        .filter(|value| *value > 0)
        .map(|value| value.min(MAX_RENDER_DIMENSION))
}

pub(super) fn image_format_is_supported(value: Option<&str>) -> bool {
    matches!(
        value
            .map(str::trim)
            .map(|value| value.to_ascii_lowercase())
            .as_deref(),
        Some("jpg" | "jpeg" | "png" | "webp")
    )
}

pub(super) fn parse_image_dimension(value: &str) -> Option<u32> {
    value.parse::<u32>().ok().filter(|value| *value > 0)
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
pub(super) struct ImageDeleteQuery {
    #[serde(deserialize_with = "crate::query::empty_i32_as_none")]
    pub(super) index: Option<i32>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(super) struct ImageIndexQuery {
    pub(super) new_index: i32,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(super) struct ImageUrlQuery {
    pub(super) url: String,
}

/// The API addresses media through a version Item ID, while artwork belongs to
/// its canonical entity. Non-media owners keep their own storage identity.
#[derive(Clone, Copy)]
pub(super) struct ImageOwner {
    pub(super) storage_type: &'static str,
    pub(super) storage_id: i64,
    pub(super) item_id: Option<i64>,
}

impl ImageOwner {
    pub(super) fn is_item(self) -> bool {
        self.item_id.is_some()
    }

    pub(super) fn response_type(self) -> &'static str {
        if self.is_item() {
            "Item"
        } else {
            self.storage_type
        }
    }
}
