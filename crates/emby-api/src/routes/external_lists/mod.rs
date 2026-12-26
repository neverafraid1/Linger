//! Admin CRUD, sync, presets, and Emby full-chart evaluation for external lists
//! (`/Linlang/ExternalLists/*`, virtual library full-chart rendering, and smart
//! collection BoxSet rendering).

mod admin;
use admin::*;
mod access;
pub(crate) use access::*;
mod matching;
pub(crate) use matching::*;
mod evaluation;
pub(crate) use evaluation::*;
mod projection;
pub(crate) use projection::*;

use std::collections::{HashMap, HashSet};

use axum::{
    Json, Router,
    extract::{Extension, Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post, put},
};
use emby_app::external_lists::{normalize_trakt_list_source, validate_trakt_chart_collection_type};
use emby_core::{
    error::{AppError, AppResult},
    state::MediaResourceKind,
    virtual_library::{VirtualLibraryConfig, VirtualLibraryMode},
};
use emby_db::{
    models::{ExternalListItemRow, ExternalListRow, MediaItemRow},
    repo::external_lists::{NewExternalList, UpdateExternalList},
};
use emby_dto::admin::{
    CreateExternalListRequest, ExternalListDto, ExternalListListResponse,
    ExternalListOutputModeDto, ExternalListPresetDto, ExternalListPresetsResponse,
    ExternalListProviderDto, ExternalListSyncResponse, UpdateExternalListRequest,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::middleware::auth::AuthenticatedUser;
use crate::routes::access::{UserAccessContext, can_access_library, require_admin};
use crate::routes::items::{
    ItemListOptions, ListUserData, apply_image_options_to_values, default_user_data_json,
};
use crate::routes::library::{emby_date, stable_tag};
use crate::routes::virtual_libraries::{
    parse_optional_adopt_collection_id, parse_positive_ids, resolve_overview_update,
    validate_source_libraries,
};
use crate::state::ApiState;

const MAX_PINNED_ITEMS: usize = 100;
const MAX_ITEMS_CAP: i32 = 500;
const MAX_REFRESH_HOURS: i32 = 720;

pub fn router() -> Router<ApiState> {
    Router::new()
        .route(
            "/Linlang/ExternalLists",
            get(list_external_lists).post(create_external_list),
        )
        .route(
            "/Linlang/ExternalLists/Presets",
            get(get_external_list_presets),
        )
        .route(
            "/Linlang/ExternalLists/{id}",
            put(update_external_list).delete(delete_external_list),
        )
        .route(
            "/Linlang/ExternalLists/{id}/Sync",
            post(sync_external_list_handler),
        )
}

// ── Shared Full-Chart Evaluation & Virtual Item Rendering Helpers ─────────────

#[derive(Debug, Clone, Default)]
pub(crate) struct ExternalListEvalFilters<'a> {
    pub include_item_types: Vec<String>,
    pub exclude_item_types: Vec<String>,
    pub search_term: Option<&'a str>,
    pub years: Option<Vec<i32>>,
    pub genres: Vec<String>,
    pub studios: Vec<String>,
    pub tags: Vec<String>,
    pub exclude_tags: Vec<String>,
    pub min_community_rating: Option<f32>,
    pub ids: Option<Vec<i64>>,
    pub name_starts_with: Option<&'a str>,
    pub name_starts_with_or_greater: Option<&'a str>,
    pub name_less_than: Option<&'a str>,
    pub sort_by: Option<&'a str>,
    pub sort_order: Option<&'a str>,
    pub is_played: Option<bool>,
    pub is_favorite: Option<bool>,
    pub is_resumable: Option<bool>,
    pub is_folder: Option<bool>,
    pub exclude_ids: Vec<i64>,
    pub local_only: bool,
    pub start_index: i64,
    pub limit: Option<i64>,
}

enum ChartEntry {
    Local(Box<MediaItemRow>),
    Virtual(Box<ExternalListItemRow>),
}

#[cfg(test)]
mod tests;
