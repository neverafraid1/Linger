use super::*;

#[derive(Deserialize, Serialize, Default)]
#[serde(rename_all = "PascalCase", default)]
pub(in crate::routes::items) struct LatestQuery {
    pub(in crate::routes::items) parent_id: Option<String>,
    pub(in crate::routes::items) include_item_types: Option<String>,
    #[serde(deserialize_with = "crate::query::empty_i64_as_none")]
    pub(in crate::routes::items) limit: Option<i64>,
    pub(in crate::routes::items) fields: Option<String>,
    pub(in crate::routes::items) enable_images: Option<bool>,
    pub(in crate::routes::items) enable_image_types: Option<String>,
    #[serde(deserialize_with = "crate::query::empty_i32_as_none")]
    pub(in crate::routes::items) image_type_limit: Option<i32>,
    pub(in crate::routes::items) enable_user_data: Option<bool>,
    pub(in crate::routes::items) group_items: Option<bool>,
    pub(in crate::routes::items) is_played: Option<bool>,
}

fn latest_virtual_types(include_item_types: Option<&str>, group_items: bool) -> Vec<String> {
    canonical_item_types(include_item_types)
        .into_iter()
        .map(|item_type| {
            if group_items && item_type == "Episode" {
                "Series".into()
            } else {
                item_type
            }
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
async fn configure_latest_virtual_library_query(
    state: &ApiState,
    library: &emby_db::models::LibraryRow,
    config: &emby_core::virtual_library::VirtualLibraryConfig,
    access: &UserAccessContext,
    user_id: Uuid,
    include_item_types: Option<&str>,
    group_items: bool,
    query: &mut ItemQuery,
) -> AppResult<()> {
    let mapped_types = latest_virtual_types(include_item_types, group_items);
    if mapped_types.len() == 1 {
        query.item_type = mapped_types.into_iter().next();
    } else if !mapped_types.is_empty() {
        query.item_types = Some(mapped_types);
    }
    crate::routes::virtual_libraries::apply_virtual_library_to_item_query(
        state,
        library,
        config,
        access,
        Some(user_id),
        query,
        false,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
fn configure_latest_physical_query(
    library_type: Option<&str>,
    parent_media_type: Option<&str>,
    parent_media_series_id: Option<i64>,
    parent_media_id: Option<i64>,
    include_item_types: Option<&str>,
    group_items: bool,
    query: &mut ItemQuery,
) -> bool {
    let requested_types = csv_values(include_item_types);
    let item_parent_scope = matches!(parent_media_type, Some("Series" | "Season"));
    let item_types = latest_item_types(
        library_type,
        item_parent_scope,
        &requested_types,
        group_items,
    );
    if item_types.is_empty() {
        return false;
    }
    if item_types.iter().any(|item_type| item_type == "Series") {
        query.sort_by = Some("DateLastContentAdded,DateCreated".into());
    }
    if item_types.len() == 1 {
        query.item_type = item_types.into_iter().next();
    } else if !item_types.is_empty() {
        query.item_types = Some(item_types);
    }
    match (parent_media_type, parent_media_id) {
        (Some("Series"), Some(series_id)) if group_items => {
            query.ids = Some(vec![series_id]);
        }
        (Some("Series"), Some(series_id)) => {
            query.series_id = Some(series_id);
        }
        (Some("Season"), Some(_season_id)) if group_items => {
            let Some(series_id) = parent_media_series_id else {
                return false;
            };
            query.ids = Some(vec![series_id]);
        }
        (Some("Season"), Some(season_id)) => {
            query.parent_id = Some(season_id);
        }
        _ => {}
    }
    true
}

async fn latest_external_list_items(
    state: &ApiState,
    library_id: i64,
    external_list_id: Option<i64>,
    access: &UserAccessContext,
    user_id: Uuid,
    q: &LatestQuery,
    group_items: bool,
) -> AppResult<Vec<Value>> {
    let mapped_types = latest_virtual_types(q.include_item_types.as_deref(), group_items);
    let filters = crate::routes::external_lists::ExternalListEvalFilters {
        include_item_types: mapped_types,
        is_played: q.is_played,
        start_index: 0,
        limit: q.limit,
        ..Default::default()
    };
    let (items, _) = crate::routes::external_lists::evaluate_external_list_for_library(
        state,
        library_id,
        external_list_id,
        access,
        user_id,
        &filters,
        ItemListOptions {
            projection: ItemProjection::Latest,
            fields: q.fields.as_deref(),
            enable_images: q.enable_images,
            enable_image_types: q.enable_image_types.as_deref(),
            image_type_limit: q.image_type_limit,
            enable_user_data: q.enable_user_data,
            include_tv_counts: true,
        },
    )
    .await?;
    Ok(items)
}

pub(in crate::routes::items) async fn get_latest_items(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(user_id_str): Path<String>,
    Query(q): Query<LatestQuery>,
) -> AppResult<impl IntoResponse> {
    let user_id = authorized_item_path_user_id(&auth, &user_id_str)?;
    let mut query = ItemQuery {
        user_id: Some(user_id),
        sort_by: Some("DateCreated".into()),
        sort_order: Some("Descending".into()),
        limit: q.limit,
        collapse_media_versions: true,
        skip_total_count: true,
        is_played: q.is_played,
        ..Default::default()
    };
    let access = UserAccessContext::load(&state, user_id).await?;
    access.apply_to_item_query(&mut query);
    let mut library_type = None;
    let mut virtual_library = None;
    let mut parent_media_type = None;
    let mut parent_media_series_id = None;
    let mut parent_media_id = None;
    if let Some(parent_id) = parse_optional_parent_id(q.parent_id.as_deref())? {
        if let Some(library) = emby_db::repo::libraries::get_by_id(&state.db, parent_id).await? {
            if emby_db::repo::libraries::is_boxsets_library(&library) {
                return Ok(Json(Vec::<Value>::new()).into_response());
            }
            if let Some(config) = library.virtual_library_config() {
                virtual_library = Some((library, config));
            } else {
                library_type = Some(library.r#type);
                query.library_id = Some(parent_id);
            }
        } else if let Some(parent) =
            emby_db::repo::items::get_by_id_projected(&state.db, parent_id, true).await?
        {
            parent_media_type = Some(parent.r#type);
            parent_media_series_id = parent.series_id;
            parent_media_id = Some(parent_id);
        } else {
            query.parent_id = Some(parent_id);
        }
    }
    let group_items = q.group_items.unwrap_or(true);
    let is_virtual = virtual_library.is_some();
    if let Some((ref vlib, ref vcfg)) = virtual_library {
        if vcfg.mode == emby_core::virtual_library::VirtualLibraryMode::ExternalList {
            let items = latest_external_list_items(
                &state,
                vlib.id,
                vcfg.external_list_id,
                &access,
                user_id,
                &q,
                group_items,
            )
            .await?;
            return Ok(Json(items).into_response());
        }
        configure_latest_virtual_library_query(
            &state,
            vlib,
            vcfg,
            &access,
            user_id,
            q.include_item_types.as_deref(),
            group_items,
            &mut query,
        )
        .await?;
    } else if !configure_latest_physical_query(
        library_type.as_deref(),
        parent_media_type.as_deref(),
        parent_media_series_id,
        parent_media_id,
        q.include_item_types.as_deref(),
        group_items,
        &mut query,
    ) {
        return Ok(Json(Vec::<Value>::new()).into_response());
    }
    query.lite_projection = crate::routes::items::can_use_lite_projection_for(
        ItemProjection::Latest,
        q.fields.as_deref(),
    );
    // `get_or_compute_user_media_read_json` scopes entries by `(catalog_epoch, user_epoch)`
    // and is invalidated on every library mutation and per-user playstate/favorite update,
    // so only dynamic virtual libraries (which may use time-seeded randomness) bypass caching.
    let cache_key = if state.redis.is_some() && !is_virtual {
        let cache_payload = serde_json::to_vec(&json!({
            "Query": &q,
            "Libraries": crate::state::hash_sorted_id_list(&access.visible_library_ids),
            "RatingLimit": access.parental_rating_limit,
            "TagPolicy": access.tag_visibility_policy.as_ref().map(|p| (p.inclusive, &p.tags)),
            "CanDownload": access.can_download,
        }))
        .map_err(|error| {
            AppError::InternalError(format!("Cannot encode latest-items cache key: {error}"))
        })?;
        Some(format!(
            "latest-items:{user_id}:{}",
            hex::encode(sha2::Sha256::digest(cache_payload))
        ))
    } else {
        None
    };
    let compute = || async {
        let result = emby_db::repo::items::query_items(&state.db, &query).await?;
        let items = ItemListOptions {
            projection: ItemProjection::Latest,
            fields: q.fields.as_deref(),
            enable_images: q.enable_images,
            enable_image_types: q.enable_image_types.as_deref(),
            image_type_limit: q.image_type_limit,
            enable_user_data: q.enable_user_data,
            include_tv_counts: true,
        }
        .finalize_rows(&state, result.items, user_id, None, &access, None)
        .await?;
        Ok::<_, AppError>(Value::Array(items))
    };
    let value = match cache_key.as_deref() {
        Some(cache_key) => {
            state
                .get_or_compute_user_media_read_json(
                    user_id,
                    cache_key,
                    Duration::from_secs(30),
                    compute,
                )
                .await?
        }
        None => compute().await?,
    };
    Ok(Json(value).into_response())
}

pub(crate) fn latest_item_types(
    library_type: Option<&str>,
    item_parent_scope: bool,
    requested_types: &[String],
    group_items: bool,
) -> Vec<String> {
    let has_movie = requested_types
        .iter()
        .any(|item_type| item_type.eq_ignore_ascii_case("Movie"));
    let has_episode = requested_types
        .iter()
        .any(|item_type| item_type.eq_ignore_ascii_case("Episode"));

    if item_parent_scope {
        if group_items {
            return vec!["Series".into()];
        }
        if has_movie && !has_episode {
            return Vec::new();
        }
        return vec!["Episode".into()];
    }

    if group_items {
        return match library_type {
            Some("tvshows") => vec!["Series".into()],
            Some("movies") => vec!["Movie".into()],
            _ => {
                let mut types = Vec::new();
                if has_movie {
                    types.push("Movie".into());
                }
                if has_episode {
                    types.push("Series".into());
                }
                if types.is_empty() {
                    vec!["Movie".into(), "Series".into()]
                } else {
                    types
                }
            }
        };
    }

    let mut raw_types = match library_type {
        Some("tvshows") => vec!["Episode".into()],
        Some("movies") => vec!["Movie".into()],
        _ => vec!["Movie".into(), "Episode".into()],
    };
    if has_movie || has_episode {
        raw_types.retain(|item_type| {
            (item_type == "Movie" && has_movie) || (item_type == "Episode" && has_episode)
        });
    }
    raw_types
}
