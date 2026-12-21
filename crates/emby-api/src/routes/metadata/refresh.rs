use super::*;

/// 手动触发单个媒体项的刮削
pub(super) async fn refresh_item_metadata(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
    Query(q): Query<RefreshQuery>,
) -> AppResult<impl IntoResponse> {
    if !auth.is_admin {
        return Err(AppError::Forbidden("Admin access required".into()));
    }
    let item_id = match resolve_media_resource_id(&state.db, &id).await? {
        Some(item_id) => item_id,
        None if id.parse::<i64>().is_ok() => return Ok(StatusCode::NO_CONTENT),
        None => return Err(metadata_guid_error()),
    };

    if emby_db::repo::collections::get_by_id(&state.db, item_id)
        .await?
        .is_some()
    {
        emby_db::repo::collections::reset_metadata_to_defaults(&state.db, item_id).await?;
        state.invalidate_media_read_cache().await;
        return Ok(StatusCode::NO_CONTENT);
    }

    let Some(row) = emby_db::repo::items::get_by_id(&state.db, item_id).await? else {
        // Emby treats a refresh for an item that disappeared between the
        // caller's query and its refresh request as a successful no-op.
        return Ok(StatusCode::NO_CONTENT);
    };
    let Some(refresh_claim) = state.try_claim_metadata_refresh(item_id) else {
        tracing::debug!(%item_id, "Metadata refresh is already queued or running");
        return Ok(StatusCode::NO_CONTENT);
    };

    let provider_cfg = metadata_provider_config(&state).await;
    let cache_dir = state.config.cache_dir.clone();
    let pool = state.db.clone();
    let cache_state = state.clone();
    let name = row.name.clone();
    let replace_metadata =
        q.replace_all_metadata.unwrap_or(false) || is_full_refresh(&q.metadata_refresh_mode);
    let replace_images = q.replace_all_images.unwrap_or(false)
        || is_full_refresh(&q.image_refresh_mode)
        || replace_metadata;
    // Emby's clients commonly omit `Recursive` when refreshing a show from
    // its details screen.  A series refresh is expected to refresh its
    // seasons and episodes as well; callers that explicitly send `false`
    // retain a one-item refresh.
    let recursive = refresh_is_recursive(q.recursive, &row.r#type);
    let probe_limit = state.config.probe_semaphore_limit.max(1);
    let probe_semaphore = state.probe_semaphore.clone();

    tokio::spawn(async move {
        let _refresh_claim = refresh_claim;
        let _refresh_permit = match cache_state.acquire_metadata_refresh_permit().await {
            Ok(permit) => permit,
            Err(error) => {
                tracing::warn!(%item_id, %error, "Manual refresh queue unavailable");
                return;
            }
        };
        let target_ids = match refresh_target_item_ids(&pool, item_id, recursive).await {
            Ok(ids) => ids,
            Err(e) => {
                tracing::warn!("Failed to resolve recursive refresh targets for '{name}': {e}");
                vec![item_id]
            }
        };
        // A recursive Series refresh can cover hundreds of episodes. Keep
        // metadata work bounded: providers and the media source must not be
        // hit in one unbounded burst, but serial processing makes the
        // operation unnecessarily slow. Targets are already one version per
        // canonical entity, so this cannot scrape multi-version metadata
        // twice.
        let concurrency = probe_limit.clamp(1, 2);
        stream::iter(target_ids)
            .for_each_concurrent(concurrency, |target_id| {
                let pool = pool.clone();
                let provider_cfg = provider_cfg.clone();
                let cache_dir = cache_dir.clone();
                let probe_semaphore = probe_semaphore.clone();
                // Recursive metadata refreshes must not fan out into a
                // remote STRM probe for every episode.  Probing remains part
                // of an explicitly selected playable item refresh.
                let refresh_media_info = target_id == item_id;
                async move {
                    if let Err(error) = refresh_one_item_metadata(
                        &pool,
                        target_id,
                        &provider_cfg,
                        &cache_dir,
                        replace_metadata,
                        replace_images,
                        probe_semaphore,
                        refresh_media_info,
                    )
                    .await
                    {
                        tracing::warn!("Manual refresh failed for item {target_id}: {error}");
                    }
                }
            })
            .await;
        // A refresh is asynchronous; invalidate after all targets have
        // completed so subsequent reads cannot retain the old metadata.
        cache_state.invalidate_media_read_cache().await;
    });

    Ok(StatusCode::NO_CONTENT)
}

pub(super) fn is_full_refresh(mode: &Option<String>) -> bool {
    mode.as_deref()
        .map(str::trim)
        .is_some_and(|mode| mode.eq_ignore_ascii_case("FullRefresh"))
}

pub(super) fn refresh_is_recursive(requested: Option<bool>, item_type: &str) -> bool {
    requested.unwrap_or(item_type == "Series")
}

pub(super) async fn refresh_target_item_ids(
    pool: &emby_db::PgPool,
    item_id: Uuid,
    recursive: bool,
) -> AppResult<Vec<Uuid>> {
    if !recursive {
        return Ok(vec![item_id]);
    }

    let Some(row) = emby_db::repo::items::get_by_id(pool, item_id).await? else {
        return Ok(vec![item_id]);
    };
    emby_db::repo::items::get_recursive_refresh_version_ids(pool, item_id, &row.r#type).await
}

pub(super) async fn refresh_one_item_metadata(
    pool: &emby_db::PgPool,
    item_id: Uuid,
    provider_cfg: &MetadataProviderConfig,
    cache_dir: &FsPath,
    replace_metadata: bool,
    replace_images: bool,
    probe_semaphore: Arc<tokio::sync::Semaphore>,
    refresh_media_info: bool,
) -> AppResult<()> {
    let Some(row) = emby_db::repo::items::get_by_id(pool, item_id).await? else {
        return Ok(());
    };
    let name = row.name.clone();
    let year = row.production_year;
    let item_type = row.r#type.clone();

    if refresh_media_info
        && let Err(e) = refresh_item_media_info(pool, item_id, probe_semaphore).await
    {
        tracing::warn!("Manual media probe failed for '{name}': {e}");
    }

    let lib_opts = item_library_options(pool, item_id).await?;
    let metadata_lang = metadata_language(&lib_opts, provider_cfg);
    let mut scrape_opts = scrape_options_from_library_options(&lib_opts, &item_type);
    if replace_metadata {
        scrape_opts.read_local_metadata = false;
    }
    let tmdb_provider = provider_cfg.tmdb_key.as_ref().map(|key| {
        emby_metadata::tmdb::TmdbProvider::with_proxy(
            key.clone(),
            5,
            provider_cfg.proxy_url.as_deref(),
        )
        .with_shared_rate_limiter(provider_cfg.tmdb_semaphore.clone())
        .with_language(&metadata_lang)
    });
    let tvdb_provider = provider_cfg.tvdb_key.as_ref().map(|key| {
        emby_metadata::tvdb::TvdbProvider::with_proxy(
            key.clone(),
            3,
            provider_cfg.proxy_url.as_deref(),
        )
        .with_shared_rate_limiter(provider_cfg.tvdb_semaphore.clone())
        .with_shared_token(provider_cfg.tvdb_token.clone())
    });
    let fanart_provider = provider_cfg.fanart_key.as_ref().map(|key| {
        emby_metadata::fanart::FanartProvider::with_proxy(
            key.clone(),
            3,
            provider_cfg.proxy_url.as_deref(),
        )
        .with_shared_rate_limiter(provider_cfg.fanart_semaphore.clone())
    });

    let mut sources = Vec::new();
    if let Some(provider) = tmdb_provider.as_ref() {
        sources.push(emby_metadata::scraper::ScrapeSource {
            name: provider.name(),
            priority: configured_source_priority(
                provider.name(),
                &scrape_opts.metadata_fetcher_order,
                provider.priority(),
            ),
            provider,
        });
    }
    if let Some(provider) = tvdb_provider.as_ref() {
        sources.push(emby_metadata::scraper::ScrapeSource {
            name: provider.name(),
            priority: configured_source_priority(
                provider.name(),
                &scrape_opts.metadata_fetcher_order,
                provider.priority(),
            ),
            provider,
        });
    }
    if let Some(provider) = fanart_provider.as_ref() {
        sources.push(emby_metadata::scraper::ScrapeSource {
            name: provider.name(),
            priority: configured_source_priority(
                provider.name(),
                &scrape_opts.metadata_fetcher_order,
                provider.priority(),
            ),
            provider,
        });
    }

    let mpath = row.path.as_deref().map(PathBuf::from);
    let (nfo_path, image_paths) = companion_metadata_files(mpath.as_deref()).await?;
    let image_paths = if replace_images {
        Vec::new()
    } else {
        image_paths
    };

    if sources.is_empty() && nfo_path.is_none() && image_paths.is_empty() {
        tracing::debug!("No metadata providers or local metadata configured for '{name}'");
        return Ok(());
    }

    if replace_metadata || replace_images {
        let replaced_image_paths = emby_db::repo::items::prepare_metadata_refresh_reset(
            pool,
            item_id,
            replace_metadata,
            replace_images,
        )
        .await?;
        if replace_images {
            if let Err(error) = emby_metadata::images::remove_unreferenced_image_paths(
                pool,
                cache_dir,
                &replaced_image_paths,
            )
            .await
            {
                tracing::warn!(%error, "Cannot remove replaced item artwork");
            }
        }
    }

    emby_metadata::scraper::scrape_item_full(
        pool,
        item_id,
        &name,
        year,
        &item_type,
        &sources,
        mpath.as_deref(),
        nfo_path.as_deref(),
        &image_paths,
        None,
        None,
        None,
        &[],
        cache_dir,
        Some(&metadata_lang),
        provider_cfg.proxy_url.as_deref(),
        &scrape_opts,
    )
    .await
    .map_err(|error| AppError::InternalError(format!("Metadata scrape failed: {error}")))?;
    Ok(())
}

pub(super) async fn refresh_item_media_info(
    pool: &emby_db::PgPool,
    item_id: Uuid,
    probe_semaphore: Arc<tokio::sync::Semaphore>,
) -> AppResult<bool> {
    let Some(row) = emby_db::repo::items::get_by_id(pool, item_id).await? else {
        return Ok(false);
    };
    if !matches!(row.r#type.as_str(), "Movie" | "Episode") {
        return Ok(false);
    }

    let Some(source) = media_source_for_probe(&row).await? else {
        return Ok(false);
    };

    let probe_result = if let Some(sidecar) = match row.path.as_deref() {
        Some(strm_path) => {
            emby_media::probe::probe_strm_mediainfo_sidecar(
                FsPath::new(strm_path),
                &source.as_ffmpeg_input(),
            )
            .await
        }
        None => None,
    } {
        sidecar
    } else {
        let probe = MediaProbeEngine::with_semaphore(probe_semaphore);
        probe.probe(&source).await?
    };
    let si = &probe_result.source_info;
    let video_stream = si
        .media_streams
        .iter()
        .find(|s| s.stream_type == Some(MediaStreamType::Video));
    let video_codec = video_stream.and_then(|s| s.codec.as_deref());
    let audio_codec = si
        .media_streams
        .iter()
        .find(|s| s.stream_type == Some(MediaStreamType::Audio))
        .and_then(|s| s.codec.as_deref());
    let media_streams_json = serde_json::to_value(&si.media_streams).unwrap_or(json!([]));
    let media_sources_arr = json!([serde_json::to_value(si).unwrap_or(json!({}))]);

    emby_db::repo::items::update_media_info(
        pool,
        item_id,
        &media_sources_arr,
        &media_streams_json,
        video_codec,
        audio_codec,
        video_stream.and_then(|s| s.width),
        video_stream.and_then(|s| s.height),
        video_stream.and_then(|s| s.average_frame_rate),
        si.container.as_deref(),
        si.size,
        probe_result.run_time_ticks,
    )
    .await?;
    tracing::info!("Probed media info for '{}'", row.name);
    Ok(true)
}

pub(super) async fn media_source_for_probe(
    row: &emby_db::models::MediaItemRow,
) -> AppResult<Option<MediaSource>> {
    if let Some(target) = row
        .extra_data
        .get("StrmTarget")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Ok(Some(media_source_from_path_or_url(target)));
    }

    let Some(path) = row.path.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };

    if path.to_ascii_lowercase().ends_with(".strm") {
        let content = read_strm_file(FsPath::new(path)).await.map_err(|e| {
            AppError::InternalError(format!("Failed to read STRM file '{path}': {e}"))
        })?;
        return Ok(Some(MediaSource::from_strm_content(&content)?));
    }

    Ok(Some(media_source_from_path_or_url(path)))
}

pub(super) fn media_source_from_path_or_url(path: &str) -> MediaSource {
    if is_remote_media_target(path) {
        MediaSource::Remote {
            url: path.to_string(),
        }
    } else {
        MediaSource::local(PathBuf::from(path))
    }
}

pub(super) fn is_remote_media_target(path: &str) -> bool {
    let path = path.to_ascii_lowercase();
    path.starts_with("http://")
        || path.starts_with("https://")
        || path.starts_with("rtmp://")
        || path.starts_with("rtsp://")
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
pub(super) struct ResetMetadataQuery {
    pub(super) item_ids: Option<String>,
}

pub(super) async fn reset_item_metadata(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(q): Query<ResetMetadataQuery>,
) -> AppResult<impl IntoResponse> {
    if !auth.is_admin {
        return Err(AppError::Forbidden("Admin access required".into()));
    }
    let item_ids: Vec<Uuid> = q
        .item_ids
        .as_deref()
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(|id| Uuid::parse_str(id).map_err(|_| metadata_guid_error()))
        .collect::<AppResult<_>>()?;
    if item_ids.is_empty() {
        return Ok(StatusCode::NO_CONTENT);
    }

    emby_db::repo::items::reset_metadata_fields_for_versions(&state.db, &item_ids).await?;
    state.invalidate_media_read_cache().await;

    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
pub(super) struct RefreshQuery {
    pub(super) recursive: Option<bool>,
    pub(super) metadata_refresh_mode: Option<String>,
    pub(super) image_refresh_mode: Option<String>,
    pub(super) replace_all_metadata: Option<bool>,
    pub(super) replace_all_images: Option<bool>,
}

#[derive(Debug, Clone)]
pub(super) struct MetadataProviderConfig {
    pub(super) tmdb_key: Option<String>,
    pub(super) tvdb_key: Option<String>,
    pub(super) fanart_key: Option<String>,
    pub(super) proxy_url: Option<String>,
    pub(super) preferred_language: Option<String>,
    pub(super) tmdb_semaphore: Arc<tokio::sync::Semaphore>,
    pub(super) tvdb_semaphore: Arc<tokio::sync::Semaphore>,
    pub(super) tvdb_token: Arc<tokio::sync::RwLock<Option<(String, String)>>>,
    pub(super) fanart_semaphore: Arc<tokio::sync::Semaphore>,
}

pub(super) async fn metadata_provider_config(state: &ApiState) -> MetadataProviderConfig {
    let rt = state.runtime_config.read().await;
    MetadataProviderConfig {
        tmdb_key: non_empty_config_value(rt.tmdb_api_key.clone())
            .or_else(|| non_empty_config_value(state.config.tmdb_api_key.clone())),
        tvdb_key: non_empty_config_value(rt.tvdb_api_key.clone())
            .or_else(|| non_empty_config_value(state.config.tvdb_api_key.clone())),
        fanart_key: non_empty_config_value(rt.fanart_api_key.clone())
            .or_else(|| non_empty_config_value(state.config.fanart_api_key.clone())),
        proxy_url: rt.http_proxy.clone(),
        preferred_language: rt.preferred_metadata_language.clone(),
        tmdb_semaphore: state.tmdb_semaphore.clone(),
        tvdb_semaphore: state.tvdb_semaphore.clone(),
        tvdb_token: state.tvdb_token.clone(),
        fanart_semaphore: state.fanart_semaphore.clone(),
    }
}

pub(super) fn media_type_from_item_type(item_type: &str) -> MediaType {
    match item_type {
        "Series" => MediaType::Series,
        "Season" => MediaType::Season,
        "Episode" => MediaType::Episode,
        "Person" => MediaType::Person,
        "Movie" => MediaType::Movie,
        _ => MediaType::Movie,
    }
}

pub(super) async fn item_library_options(
    pool: &emby_db::PgPool,
    item_id: Uuid,
) -> AppResult<serde_json::Value> {
    let library = emby_db::repo::libraries::get_options_and_type_for_version(pool, item_id).await?;

    Ok(library
        .map(|(options, collection_type)| {
            crate::routes::system::effective_library_options(&options, &collection_type)
        })
        .unwrap_or_else(|| json!({})))
}

pub(super) fn metadata_language(
    lib_opts: &serde_json::Value,
    cfg: &MetadataProviderConfig,
) -> String {
    lib_opts
        .get("PreferredMetadataLanguage")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(String::from)
        .or_else(|| cfg.preferred_language.clone())
        .unwrap_or_else(|| "zh-CN".into())
}

pub(super) fn scrape_options_from_library_options(
    lib_opts: &serde_json::Value,
    item_type: &str,
) -> emby_metadata::scraper::ScrapeOptions {
    let type_options = matching_type_options(lib_opts, item_type);
    let (metadata_fetcher_order, metadata_fetchers_configured) = type_options
        .as_ref()
        .map(|opts| configured_fetcher_order(opts, "MetadataFetcherOrder", "MetadataFetchers"))
        .unwrap_or_default();
    let (image_fetcher_order, image_fetchers_configured) = type_options
        .as_ref()
        .map(|opts| configured_fetcher_order(opts, "ImageFetcherOrder", "ImageFetchers"))
        .unwrap_or_default();
    let disabled_readers = string_array(lib_opts, "DisabledLocalMetadataReaders");
    let local_reader_order = string_array(lib_opts, "LocalMetadataReaderOrder");
    let nfo_reader_enabled = !disabled_readers
        .iter()
        .any(|name| name.eq_ignore_ascii_case("Nfo"))
        && (local_reader_order.is_empty()
            || local_reader_order
                .iter()
                .any(|name| name.eq_ignore_ascii_case("Nfo")));

    emby_metadata::scraper::ScrapeOptions {
        read_local_metadata: nfo_reader_enabled,
        save_local_metadata: lib_opts
            .get("SaveLocalMetadata")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        extract_chapter_images: false,
        chapter_interval_secs: 0,
        metadata_fetcher_order,
        metadata_fetchers_configured,
        image_fetcher_order,
        image_fetchers_configured,
        force_title_search: false,
    }
}

pub(super) fn matching_type_options<'a>(
    lib_opts: &'a serde_json::Value,
    item_type: &str,
) -> Option<&'a serde_json::Value> {
    lib_opts
        .get("TypeOptions")
        .and_then(|v| v.as_array())
        .and_then(|arr| {
            arr.iter()
                .find(|opts| {
                    opts.get("Type")
                        .and_then(|v| v.as_str())
                        .map(|t| t.eq_ignore_ascii_case(item_type))
                        .unwrap_or(false)
                })
                .or_else(|| arr.first())
        })
}

pub(super) fn configured_fetcher_order(
    type_options: &serde_json::Value,
    order_key: &str,
    enabled_key: &str,
) -> (Vec<String>, bool) {
    let explicit_order = type_options
        .get(order_key)
        .and_then(serde_json::Value::as_array)
        .map(|_| string_array(type_options, order_key));
    let enabled = type_options
        .get(enabled_key)
        .and_then(serde_json::Value::as_array)
        .map(|_| string_array(type_options, enabled_key));
    let is_explicitly_configured = explicit_order.is_some() || enabled.is_some();

    let selected = match (explicit_order, enabled) {
        (Some(order), Some(enabled)) if !order.is_empty() => order
            .into_iter()
            .filter(|name| {
                enabled
                    .iter()
                    .any(|configured| configured.eq_ignore_ascii_case(name))
            })
            .collect(),
        (Some(_), Some(enabled)) | (None, Some(enabled)) => enabled,
        (Some(order), None) => order,
        (None, None) => Vec::new(),
    };

    (selected, is_explicitly_configured)
}

pub(super) fn string_array(value: &serde_json::Value, key: &str) -> Vec<String> {
    value
        .get(key)
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str())
                .map(String::from)
                .collect()
        })
        .unwrap_or_default()
}

pub(super) async fn companion_metadata_files(
    media_path: Option<&FsPath>,
) -> AppResult<(Option<PathBuf>, Vec<PathBuf>)> {
    let Some(media_path) = media_path else {
        return Ok((None, Vec::new()));
    };
    let Some(dir) = media_path.parent() else {
        return Ok((None, Vec::new()));
    };
    let media_stem = media_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();

    let mut same_stem_nfo = None;
    let mut generic_nfo = None;
    let mut image_paths = Vec::new();

    let mut entries = match tokio::fs::read_dir(dir).await {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok((None, Vec::new()));
        }
        Err(error) => {
            return Err(AppError::IoError(std::io::Error::new(
                error.kind(),
                format!("Cannot read metadata directory {}: {error}", dir.display()),
            )));
        }
    };
    while let Some(entry) = entries.next_entry().await.map_err(|error| {
        AppError::IoError(std::io::Error::new(
            error.kind(),
            format!(
                "Cannot enumerate metadata directory {}: {error}",
                dir.display()
            ),
        ))
    })? {
        let path = entry.path();
        let is_file = match entry.metadata().await {
            Ok(metadata) => metadata.is_file(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(AppError::IoError(std::io::Error::new(
                    error.kind(),
                    format!("Cannot inspect metadata file {}: {error}", path.display()),
                )));
            }
        };
        if !is_file {
            continue;
        }
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        if emby_scanner::formats::is_nfo_file(&path) {
            if stem == media_stem {
                same_stem_nfo = Some(path);
            } else if matches!(stem.as_str(), "movie" | "tvshow" | "season") {
                generic_nfo.get_or_insert(path);
            }
        } else if emby_scanner::formats::is_image_file(&path)
            && (stem == media_stem
                || matches!(
                    stem.as_str(),
                    "poster"
                        | "folder"
                        | "cover"
                        | "fanart"
                        | "backdrop"
                        | "background"
                        | "banner"
                        | "thumb"
                        | "thumbnail"
                        | "logo"
                        | "clearlogo"
                ))
        {
            image_paths.push(path);
        }
    }

    Ok((same_stem_nfo.or(generic_nfo), image_paths))
}
