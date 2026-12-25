use super::*;

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
pub(super) struct RemoteImagesQuery {
    // The OpenAPI contract and reference server use `Type`. `ImageType` is
    // accepted by a few older clients but is deliberately ignored by Emby.
    #[serde(rename = "Type")]
    pub(super) image_type: Option<String>,
    #[serde(deserialize_with = "crate::query::empty_i32_as_none")]
    pub(super) start_index: Option<i32>,
    #[serde(deserialize_with = "crate::query::empty_i32_as_none")]
    pub(super) limit: Option<i32>,
    pub(super) provider_name: Option<String>,
    #[allow(dead_code)]
    pub(super) include_all_languages: Option<bool>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct RemoteImageProviderIds {
    pub(super) tmdb_id: Option<String>,
    pub(super) tvdb_id: Option<String>,
    pub(super) fanart_id: Option<String>,
    pub(super) bangumi_id: Option<String>,
}

fn non_empty_provider_id(
    map: &std::collections::HashMap<String, String>,
    key: &str,
) -> Option<String> {
    map.get(key)
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

pub(super) fn resolve_remote_image_provider_ids(
    media_type: emby_metadata::provider::MediaType,
    item_provider_ids: &std::collections::HashMap<String, String>,
    series_provider_ids: &std::collections::HashMap<String, String>,
    parent_index_number: Option<i32>,
    index_number: Option<i32>,
) -> RemoteImageProviderIds {
    use emby_metadata::provider::MediaType;

    let series_tmdb = non_empty_provider_id(item_provider_ids, "TmdbSeries")
        .or_else(|| non_empty_provider_id(series_provider_ids, "Tmdb"));
    let series_tvdb = non_empty_provider_id(series_provider_ids, "Tvdb");
    let series_bangumi = non_empty_provider_id(series_provider_ids, "Bangumi");

    match media_type {
        MediaType::Movie => {
            let tmdb_id = non_empty_provider_id(item_provider_ids, "Tmdb");
            let tvdb_id = non_empty_provider_id(item_provider_ids, "Tvdb");
            let fanart_id = tmdb_id.clone();
            let bangumi_id = non_empty_provider_id(item_provider_ids, "Bangumi");
            RemoteImageProviderIds {
                tmdb_id,
                tvdb_id,
                fanart_id,
                bangumi_id,
            }
        }
        MediaType::Series => {
            let tmdb_id = non_empty_provider_id(item_provider_ids, "Tmdb");
            let tvdb_id = non_empty_provider_id(item_provider_ids, "Tvdb");
            let fanart_id = tvdb_id.clone();
            let bangumi_id = non_empty_provider_id(item_provider_ids, "Bangumi");
            RemoteImageProviderIds {
                tmdb_id,
                tvdb_id,
                fanart_id,
                bangumi_id,
            }
        }
        MediaType::Season => {
            let tmdb_id = match (series_tmdb.as_deref(), index_number) {
                (Some(series_id), Some(season_number)) => {
                    Some(format!("{series_id}:{season_number}"))
                }
                _ => None,
            };
            let tvdb_id = non_empty_provider_id(item_provider_ids, "Tvdb").or_else(|| {
                match (series_tvdb.as_deref(), index_number) {
                    (Some(series_id), Some(season_number)) => {
                        Some(format!("{series_id}:{season_number}"))
                    }
                    _ => None,
                }
            });
            let fanart_id = series_tvdb.map(|series_id| match index_number {
                Some(season_number) => format!("{series_id}:{season_number}"),
                None => series_id,
            });
            let bangumi_id =
                non_empty_provider_id(item_provider_ids, "Bangumi").or_else(|| {
                    match (series_bangumi.as_deref(), index_number) {
                        (Some(series_id), Some(season_number)) => {
                            Some(format!("{series_id}:{season_number}"))
                        }
                        _ => None,
                    }
                });
            RemoteImageProviderIds {
                tmdb_id,
                tvdb_id,
                fanart_id,
                bangumi_id,
            }
        }
        MediaType::Episode => {
            let tmdb_id = match (series_tmdb.as_deref(), parent_index_number, index_number) {
                (Some(series_id), Some(season_number), Some(episode_number)) => {
                    Some(format!("{series_id}:{season_number}:{episode_number}"))
                }
                _ => None,
            };
            let tvdb_id = non_empty_provider_id(item_provider_ids, "Tvdb").or_else(|| {
                match (series_tvdb.as_deref(), parent_index_number, index_number) {
                    (Some(series_id), Some(season_number), Some(episode_number)) => {
                        Some(format!("{series_id}:{season_number}:{episode_number}"))
                    }
                    _ => None,
                }
            });
            let bangumi_id = non_empty_provider_id(item_provider_ids, "Bangumi");
            RemoteImageProviderIds {
                tmdb_id,
                tvdb_id,
                fanart_id: series_tvdb,
                bangumi_id,
            }
        }
        MediaType::Person => RemoteImageProviderIds::default(),
    }
}

pub(super) async fn get_remote_images(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
    Query(q): Query<RemoteImagesQuery>,
) -> AppResult<impl IntoResponse> {
    require_admin(&auth)?;
    let row = match require_metadata_read_resource(&state, &auth, &id).await? {
        MetadataReadResource::Collection(collection) => {
            return get_collection_remote_images(&state, &collection, &q).await;
        }
        MetadataReadResource::Item(row) => row,
    };
    let item_id = row.id;

    let provider_ids: std::collections::HashMap<String, String> =
        serde_json::from_value(row.provider_ids.clone()).unwrap_or_default();
    let media_type = media_type_from_item_type(&row.r#type);
    let series_provider_ids: std::collections::HashMap<String, String> = if matches!(
        media_type,
        emby_metadata::provider::MediaType::Season | emby_metadata::provider::MediaType::Episode
    ) && let Some(series_id) =
        row.series_id
    {
        let ids_value = emby_db::repo::items::get_provider_ids_for_version(&state.db, series_id)
            .await?
            .unwrap_or(json!({}));
        serde_json::from_value(ids_value).unwrap_or_default()
    } else {
        std::collections::HashMap::new()
    };
    let resolved_ids = resolve_remote_image_provider_ids(
        media_type,
        &provider_ids,
        &series_provider_ids,
        row.parent_index_number,
        row.index_number,
    );
    let tmdb_id = resolved_ids.tmdb_id;
    let tvdb_id = resolved_ids.tvdb_id;
    let fanart_id = resolved_ids.fanart_id;
    let bangumi_id = resolved_ids.bangumi_id;

    let lib_opts = item_library_options(&state.db, item_id).await?;
    let providers = metadata_provider_config(&state, &lib_opts).await.providers;
    let scrape_opts = scrape_options_from_library_options(&lib_opts, &row.r#type);
    let provider_order = remote_image_provider_order(
        &scrape_opts.image_fetcher_order,
        !scrape_opts.image_fetchers_configured,
    );
    let provider_filter = q.provider_name.as_deref();
    let mut images = Vec::new();
    let mut provider_errors = Vec::new();

    for provider_kind in &provider_order {
        if provider_filter.is_some_and(|name| !provider_kind.matches(name)) {
            continue;
        }
        match provider_kind {
            RemoteImageProvider::TheMovieDb => {
                fetch_provider_images(
                    providers.tmdb.as_deref(),
                    tmdb_id.as_deref(),
                    media_type,
                    "TheMovieDb",
                    "Skipping TheMovieDb remote images because the item has no TMDB identifier",
                    item_id,
                    &mut images,
                    &mut provider_errors,
                )
                .await;
            }
            RemoteImageProvider::TheTvDb => {
                fetch_provider_images(
                    providers.tvdb.as_deref(),
                    tvdb_id.as_deref(),
                    media_type,
                    "TheTVDB",
                    "Skipping TheTVDB remote images because the item has no TVDB identifier",
                    item_id,
                    &mut images,
                    &mut provider_errors,
                )
                .await;
            }
            RemoteImageProvider::FanArt => {
                fetch_provider_images(
                    providers.fanart.as_deref(),
                    fanart_id.as_deref(),
                    media_type,
                    "FanArt",
                    "Skipping FanArt remote images because the item has no compatible provider identifier",
                    item_id,
                    &mut images,
                    &mut provider_errors,
                )
                .await;
            }
            RemoteImageProvider::Bangumi => {
                fetch_provider_images(
                    providers.bangumi.as_deref(),
                    bangumi_id.as_deref(),
                    media_type,
                    "Bangumi",
                    "Skipping Bangumi remote images because the item has no Bangumi identifier",
                    item_id,
                    &mut images,
                    &mut provider_errors,
                )
                .await;
            }
        }
    }

    if !provider_errors.is_empty() {
        // The native server renders the remote-image picker even when an
        // upstream provider is temporarily unavailable. Surface the failure
        // in logs but return the successful provider results (or an empty
        // list) instead of turning a browse request into an API 500.
        tracing::warn!(item_id = %item_id, errors = %provider_errors.join("; "), "Remote image provider request failed");
    }

    Ok(remote_images_payload(
        images,
        &q,
        provider_order
            .iter()
            .map(|provider| provider.name())
            .collect(),
    ))
}

#[allow(clippy::too_many_arguments)]
async fn fetch_provider_images<P: emby_metadata::provider::MetadataProvider>(
    provider: Option<&P>,
    provider_id: Option<&str>,
    media_type: emby_metadata::provider::MediaType,
    provider_name: &str,
    missing_id_msg: &str,
    item_id: i64,
    images: &mut Vec<emby_metadata::provider::RemoteImageResult>,
    provider_errors: &mut Vec<String>,
) {
    let (Some(provider), Some(id)) = (provider, provider_id) else {
        if provider.is_none() {
            provider_errors.push(format!("{provider_name} API key is not configured"));
        } else {
            tracing::debug!(item_id = %item_id, "{missing_id_msg}");
        }
        return;
    };
    match provider.get_images(id, media_type).await {
        Ok(found) => images.extend(found),
        Err(error) => provider_errors.push(format!("{provider_name}: {error}")),
    }
}

pub(super) async fn get_collection_remote_images(
    state: &ApiState,
    collection: &emby_db::models::CollectionRow,
    query: &RemoteImagesQuery,
) -> AppResult<Json<Value>> {
    let provider_ids: std::collections::HashMap<String, String> =
        serde_json::from_value(collection.provider_ids.clone()).unwrap_or_default();
    let Some(tmdb_id) = provider_ids.get("Tmdb") else {
        return Ok(remote_images_payload(Vec::new(), query, vec!["TheMovieDb"]));
    };
    let Some(provider) = metadata_provider_config(state, &Value::Null)
        .await
        .providers
        .tmdb
    else {
        return Ok(remote_images_payload(Vec::new(), query, vec!["TheMovieDb"]));
    };
    let images = match provider.get_collection_images(tmdb_id).await {
        Ok(images) => images,
        Err(error) => {
            tracing::warn!(collection_id = %collection.id, error = %error, "Collection remote image provider request failed");
            Vec::new()
        }
    };
    Ok(remote_images_payload(images, query, vec!["TheMovieDb"]))
}

pub(super) fn remote_images_payload(
    images: Vec<emby_metadata::provider::RemoteImageResult>,
    query: &RemoteImagesQuery,
    providers: Vec<&str>,
) -> Json<Value> {
    let image_type_filter = query.image_type.as_deref();
    let matching: Vec<_> = images
        .iter()
        .filter(|img| image_type_filter.is_none_or(|t| img.image_type.eq_ignore_ascii_case(t)))
        .collect();
    let total = matching.len() as i32;
    let filtered: Vec<Value> = matching
        .into_iter()
        .skip(query.start_index.unwrap_or(0).max(0) as usize)
        .take(query.limit.unwrap_or(i32::MAX).max(0) as usize)
        .map(remote_image_info_json)
        .collect();
    Json(json!({
        "Images": filtered,
        "TotalRecordCount": total,
        "Providers": providers,
    }))
}

pub(super) fn remote_image_info_json(img: &emby_metadata::provider::RemoteImageResult) -> Value {
    let mut result = serde_json::Map::new();
    result.insert("ProviderName".into(), json!(img.provider_name));
    result.insert("Url".into(), json!(img.url));
    result.insert("Type".into(), json!(img.image_type));
    result.insert(
        "RatingType".into(),
        json!(if img.provider_name.eq_ignore_ascii_case("FanArt") {
            "Likes"
        } else {
            "Score"
        }),
    );
    if let Some(url) = &img.thumbnail_url {
        result.insert("ThumbnailUrl".into(), json!(url));
    }
    if let Some(width) = img.width {
        result.insert("Width".into(), json!(width));
    }
    if let Some(height) = img.height {
        result.insert("Height".into(), json!(height));
    }
    if let Some(rating) = img.rating {
        result.insert("CommunityRating".into(), json!(rating));
    }
    if let Some(vote_count) = img.vote_count {
        result.insert("VoteCount".into(), json!(vote_count));
    }
    if let Some(language) = &img.language {
        result.insert("Language".into(), json!(language));
        result.insert("DisplayLanguage".into(), json!(language));
    }
    Value::Object(result)
}

pub(super) async fn get_remote_image_providers(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
) -> AppResult<impl IntoResponse> {
    let resource = match require_metadata_read_resource(&state, &auth, &id).await {
        Ok(resource) => resource,
        Err(AppError::NotFound(_)) => return Err(emby_object_ref_error()),
        Err(error) => return Err(error),
    };
    let item_type = resource.item_type();
    let provider_order = match &resource {
        MetadataReadResource::Collection(_) => vec![RemoteImageProvider::TheMovieDb],
        MetadataReadResource::Item(row) => {
            let lib_opts = item_library_options(&state.db, row.id).await?;
            let scrape_opts = scrape_options_from_library_options(&lib_opts, &row.r#type);
            remote_image_provider_order(
                &scrape_opts.image_fetcher_order,
                !scrape_opts.image_fetchers_configured,
            )
        }
    };
    Ok(Json(Value::Array(remote_image_provider_descriptors(
        &provider_order,
        item_type,
    ))))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RemoteImageProvider {
    FanArt,
    TheMovieDb,
    TheTvDb,
    Bangumi,
}

impl RemoteImageProvider {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::FanArt => "FanArt",
            Self::TheMovieDb => "TheMovieDb",
            Self::TheTvDb => "TheTVDB",
            Self::Bangumi => "Bangumi",
        }
    }

    pub(super) fn matches(self, configured_name: &str) -> bool {
        match self {
            Self::FanArt => fetcher_matches(configured_name, "FanArt"),
            Self::TheMovieDb => fetcher_matches(configured_name, "TheMovieDb"),
            Self::TheTvDb => fetcher_matches(configured_name, "TheTvDb"),
            Self::Bangumi => fetcher_matches(configured_name, "Bangumi"),
        }
    }
}

pub(super) fn remote_image_provider_order(
    configured_fetchers: &[String],
    use_default_when_empty: bool,
) -> Vec<RemoteImageProvider> {
    if configured_fetchers.is_empty() && use_default_when_empty {
        return vec![
            RemoteImageProvider::FanArt,
            RemoteImageProvider::TheMovieDb,
            RemoteImageProvider::TheTvDb,
        ];
    }

    let mut ordered = Vec::new();
    for fetcher in configured_fetchers {
        let Some(provider) = [
            RemoteImageProvider::FanArt,
            RemoteImageProvider::TheMovieDb,
            RemoteImageProvider::TheTvDb,
            RemoteImageProvider::Bangumi,
        ]
        .into_iter()
        .find(|provider| provider.matches(fetcher)) else {
            continue;
        };
        if !ordered.contains(&provider) {
            ordered.push(provider);
        }
    }
    ordered
}

pub(super) fn remote_image_provider_descriptors(
    providers: &[RemoteImageProvider],
    item_type: &str,
) -> Vec<Value> {
    providers
        .iter()
        .filter_map(|provider| {
            let supported_images = remote_image_supported_types(*provider, item_type)?;
            Some(json!({
                "Name": provider.name(),
                "SupportedImages": supported_images,
            }))
        })
        .collect()
}

pub(super) fn remote_image_supported_types(
    provider: RemoteImageProvider,
    item_type: &str,
) -> Option<&'static [&'static str]> {
    match (provider, item_type) {
        (RemoteImageProvider::FanArt | RemoteImageProvider::Bangumi, "Episode") => None,
        (RemoteImageProvider::TheMovieDb | RemoteImageProvider::TheTvDb, "Episode") => {
            Some(&["Primary"])
        }
        (RemoteImageProvider::Bangumi, _) => Some(&["Primary"]),
        (RemoteImageProvider::FanArt, "Season") => {
            Some(&["Backdrop", "Thumb", "Banner", "Primary"])
        }
        (RemoteImageProvider::TheMovieDb, "Season") => Some(&["Primary"]),
        (RemoteImageProvider::TheTvDb, "Season") => Some(&["Primary", "Banner", "Backdrop"]),
        (RemoteImageProvider::FanArt, "Series") => {
            Some(&["Primary", "Thumb", "Art", "Logo", "Backdrop", "Banner"])
        }
        (RemoteImageProvider::TheMovieDb, "Series") => Some(&["Primary", "Backdrop", "Logo"]),
        (RemoteImageProvider::TheTvDb, "Series") => {
            Some(&["Primary", "Banner", "Backdrop", "Logo", "Art"])
        }
        (RemoteImageProvider::FanArt, _) => Some(&[
            "Primary", "Thumb", "Art", "Logo", "Disc", "Banner", "Backdrop",
        ]),
        (RemoteImageProvider::TheMovieDb, _) => Some(&["Primary", "Backdrop", "Logo"]),
        (RemoteImageProvider::TheTvDb, _) => {
            Some(&["Primary", "Banner", "Backdrop", "Logo", "Art"])
        }
    }
}

pub(super) async fn download_remote_image(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
    Query(query): Query<DownloadRemoteImageQuery>,
    body: Option<Json<Value>>,
) -> AppResult<impl IntoResponse> {
    require_admin(&auth)?;
    let item_id = parse_metadata_download_resource_id(&id)?;

    let (storage_type, storage_id) =
        if let Some(item) = emby_db::repo::items::get_by_id(&state.db, item_id).await? {
            ("Entity", item.entity_id)
        } else if emby_db::repo::collections::get_by_id(&state.db, item_id)
            .await?
            .is_some()
        {
            ("Collection", item_id)
        } else {
            return Err(metadata_requested_item_not_found_error());
        };

    let body = body.map(|Json(value)| value).unwrap_or_default();
    let url = query
        .image_url
        .or_else(|| {
            body.get("ImageUrl")
                .or_else(|| body.get("Url"))
                .or_else(|| body.get("url"))
                .and_then(|value| value.as_str())
                .map(str::to_owned)
        })
        .or(query.url)
        .filter(|url| !url.trim().is_empty());
    let Some(url) = url else {
        return Err(AppError::PlainText {
            status: StatusCode::BAD_REQUEST,
            message: "Value cannot be null. (Parameter 'url')".into(),
        });
    };
    let image_type = query
        .image_type
        .or_else(|| {
            body.get("Type")
                .or_else(|| body.get("ImageType"))
                .and_then(|value| value.as_str())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "Primary".to_string());
    let download_key = format!(
        "remote-image:{storage_type}:{storage_id}:{}:{url}",
        image_type.to_ascii_lowercase()
    );
    let Some(download_claim) = state.try_claim_remote_image_download(download_key) else {
        if query.wait {
            return Err(AppError::PlainText {
                status: StatusCode::CONFLICT,
                message: "该图片正在下载，请稍后重试".into(),
            });
        }
        tracing::debug!(%item_id, image_type, "Remote image download is already queued or running");
        return Ok(StatusCode::NO_CONTENT);
    };

    let download = async move {
        let _download_claim = download_claim;
        save_remote_image(&state, storage_type, storage_id, &image_type, None, &url).await?;
        state.broadcast_image_change(item_id);
        Ok::<(), AppError>(())
    };
    if query.wait {
        download.await?;
    } else {
        tokio::spawn(async move {
            if let Err(error) = download.await {
                tracing::warn!("Failed to download image for {item_id}: {error}");
            }
        });
    }

    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
pub(super) struct DownloadRemoteImageQuery {
    pub(super) wait: bool,
    pub(super) image_url: Option<String>,
    #[serde(rename = "Type")]
    pub(super) image_type: Option<String>,
    #[allow(dead_code)]
    pub(super) provider_name: Option<String>,
    pub(super) url: Option<String>,
}

pub(super) async fn collection_for_metadata_access(
    state: &ApiState,
    auth: &AuthenticatedUser,
    collection_id: i64,
) -> AppResult<Option<emby_db::models::CollectionRow>> {
    let Some(collection) = emby_db::repo::collections::get_by_id(&state.db, collection_id).await?
    else {
        return Ok(None);
    };
    if auth.is_admin || collection.user_id == Some(auth.user_id) {
        return Ok(Some(collection));
    }
    if collection.user_id.is_none() {
        let access =
            crate::routes::access::UserAccessContext::for_user(&state.inner, auth.user_id).await?;
        if access.is_admin {
            return Ok(Some(collection));
        }
        if access.visible_library_ids.is_empty() {
            return Ok(None);
        }
        if let Some(ext_list) =
            emby_db::repo::external_lists::get_by_target_collection_id(&state.db, collection_id)
                .await?
        {
            if crate::routes::external_lists::can_access_external_list_collection(
                state,
                auth.user_id,
                auth.is_admin,
                &ext_list,
                &access,
            )
            .await?
            {
                return Ok(Some(collection));
            }
            return Ok(None);
        }
        let browse = emby_db::repo::collections::browse_page(
            &state.db,
            &emby_db::repo::collections::CollectionBrowseQuery {
                viewer_user_id: auth.user_id,
                is_admin: false,
                visible_library_ids: &access.visible_library_ids,
                policy: access.visibility_policy(),
                collection_ids: &[collection_id],
                requested_item_ids: &[],
                exclude_tokens: &[],
                include_user_data: false,
                is_favorite: None,
                search_term: None,
                enable_chinese_search: false,
                enable_pinyin_sort: false,
                name_starts_with: None,
                name_starts_with_or_greater: None,
                name_less_than: None,
                sort_by: None,
                sort_order: None,
                start_index: 0,
                limit: Some(0),
            },
        )
        .await?;
        if browse.total_count > 0 {
            return Ok(Some(collection));
        }
    }
    Ok(None)
}
