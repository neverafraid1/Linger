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
    let item_id = match resolve_media_resource_id_cached(&state.inner, &id).await? {
        Some(item_id) => item_id,
        None if id.parse::<i64>().is_ok() => return Ok(StatusCode::NO_CONTENT),
        None => return Err(metadata_guid_error()),
    };

    let (replace_metadata, replace_images) = q.replacement_flags();
    let Some(refresh_claim) = state.try_claim_metadata_refresh(item_id) else {
        return Ok(StatusCode::NO_CONTENT);
    };
    if let Some(collection) = emby_db::repo::collections::get_by_id(&state.db, item_id).await? {
        refresh_collection(state, collection, replace_images, refresh_claim).await;
        return Ok(StatusCode::NO_CONTENT);
    }

    let Some(row) = emby_db::repo::items::get_by_id(&state.db, item_id).await? else {
        // Emby treats a refresh for an item that disappeared between the
        // caller's query and its refresh request as a successful no-op.
        return Ok(StatusCode::NO_CONTENT);
    };
    let lib_opts = item_library_options(&state.db, item_id).await?;
    let provider_cfg = metadata_provider_config(&state, &lib_opts).await;
    let name = row.name.clone();
    let public_id = row.public_id;
    // Emby's clients commonly omit `Recursive` when refreshing a show from
    // its details screen.  A series refresh is expected to refresh its
    // seasons and episodes as well; callers that explicitly send `false`
    // retain a one-item refresh.
    let recursive = refresh_is_recursive(q.recursive, &row.r#type);
    let concurrency = state.metadata_scrape_gate.limit().clamp(1, 16);

    tokio::spawn(async move {
        let _refresh_claim = refresh_claim;
        let _refresh_permit = match state.acquire_metadata_refresh_permit().await {
            Ok(permit) => permit,
            Err(error) => {
                tracing::warn!(%item_id, %error, "Manual refresh queue unavailable");
                state.broadcast_admin_ws(WsMessage {
                    message_type: "MetadataRefreshCompleted".into(),
                    data: json!({
                        "ItemId": item_id.to_string(),
                        "PublicId": public_id.to_string(),
                        "Status": "Failed",
                        "Error": error.to_string(),
                    }),
                    message_id: Uuid::new_v4().to_string(),
                });
                return;
            }
        };
        let targets = if recursive {
            emby_db::repo::items::get_recursive_refresh_version_ids(&state.db, item_id, &row.r#type)
                .await
                .unwrap_or_else(|error| {
                    tracing::warn!(
                        "Failed to resolve recursive refresh targets for '{name}': {error}"
                    );
                    vec![(item_id, row.r#type)]
                })
        } else {
            vec![(item_id, row.r#type)]
        };
        let mut error_message = None;
        let dir_cache = DirCompanionCache::default();
        let mut stages = [Vec::new(), Vec::new(), Vec::new()];
        for (id, item_type) in targets {
            let stage = match item_type.as_str() {
                "Series" => 0,
                "Season" => 1,
                _ => 2,
            };
            stages[stage].push(id);
        }
        for stage_ids in stages {
            let mut results = stream::iter(stage_ids)
                .map(|target_id| {
                    refresh_one_item_metadata(
                        &state,
                        target_id,
                        &provider_cfg,
                        &lib_opts,
                        replace_metadata,
                        replace_images,
                        &dir_cache,
                        target_id == item_id,
                    )
                })
                .buffer_unordered(concurrency);
            while let Some(result) = results.next().await {
                if let Err(error) = result {
                    tracing::warn!(%item_id, %error, "Manual refresh failed");
                    error_message.get_or_insert_with(|| error.to_string());
                }
            }
        }
        // A refresh is asynchronous; invalidate after all targets have
        // completed so subsequent reads cannot retain the old metadata.
        state.invalidate_media_read_cache().await;
        let status = if error_message.is_some() {
            "Failed"
        } else {
            "Completed"
        };
        state.broadcast_admin_ws(WsMessage {
            message_type: "MetadataRefreshCompleted".into(),
            data: json!({
                "ItemId": item_id.to_string(),
                "PublicId": public_id.to_string(),
                "Status": status,
                "Error": error_message,
            }),
            message_id: Uuid::new_v4().to_string(),
        });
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

#[allow(clippy::too_many_arguments)]
async fn refresh_one_item_metadata(
    state: &ApiState,
    item_id: Uuid,
    provider_cfg: &MetadataProviderConfig,
    lib_opts: &Value,
    replace_metadata: bool,
    replace_images: bool,
    dir_cache: &DirCompanionCache,
    refresh_media_info: bool,
) -> AppResult<()> {
    let pool = &state.db;
    let Some(row) = emby_db::repo::items::get_by_id(pool, item_id).await? else {
        return Ok(());
    };
    let name = row.name.clone();
    let year = row.production_year;
    let item_type = row.r#type.clone();

    // Only probe an explicitly requested file, never every episode of a show.
    if refresh_media_info {
        let _probe_permit = state.background_probe_gate.acquire().await;
        if let Err(e) = refresh_item_media_info(state, &row, provider_cfg, replace_metadata).await {
            tracing::warn!("Manual media probe failed for '{name}': {e}");
        }
    }

    if row.is_locked() {
        tracing::info!(
            item_id = %item_id,
            name = %name,
            "Skipping manual metadata refresh because LockData is enabled"
        );
        return Ok(());
    }

    let mut scrape_opts = scrape_options_from_library_options(lib_opts, &item_type);
    if replace_metadata {
        scrape_opts.read_local_metadata = false;
    }
    scrape_opts.replace_metadata = replace_metadata;
    scrape_opts.replace_images = replace_images;
    let sources = provider_cfg.sources(&scrape_opts);

    let mpath = row.path.as_deref().map(PathBuf::from);
    // Skip directory enumeration completely when neither local NFO nor local
    // artwork can be consumed (e.g. FullRefresh with ReplaceAllImages=true).
    let (nfo_path, image_paths) = if !scrape_opts.read_local_metadata && replace_images {
        (None, Vec::new())
    } else {
        let (nfo, imgs) =
            companion_metadata_files_cached(mpath.as_deref(), &item_type, dir_cache).await?;
        (
            scrape_opts.read_local_metadata.then_some(nfo).flatten(),
            if replace_images { Vec::new() } else { imgs },
        )
    };

    if sources.is_empty() && nfo_path.is_none() && image_paths.is_empty() {
        tracing::debug!("No metadata providers or local metadata configured for '{name}'");
        return Ok(());
    }

    let _scrape_permit = state.metadata_scrape_gate.acquire().await;
    let _outcome = emby_metadata::scraper::scrape_item_full(
        pool,
        item_id,
        &name,
        year,
        &item_type,
        &sources,
        mpath.as_deref(),
        nfo_path.as_deref(),
        &image_paths,
        &state.config.cache_dir,
        Some(&provider_cfg.language),
        provider_cfg.proxy_url.as_deref(),
        &scrape_opts,
    )
    .await
    .map_err(|error| AppError::InternalError(format!("Metadata scrape failed: {error}")))?;
    Ok(())
}

async fn refresh_item_media_info(
    state: &ApiState,
    row: &emby_db::models::MediaItemRow,
    provider_cfg: &MetadataProviderConfig,
    force_reprobe: bool,
) -> AppResult<bool> {
    if !matches!(row.r#type.as_str(), "Movie" | "Episode") {
        return Ok(false);
    }

    let Some(source) = media_source_for_probe(row).await? else {
        return Ok(false);
    };

    let Some(resolved) =
        emby_media::probe::resolve_media_probe(emby_media::probe::MediaProbeRequest {
            intent: if force_reprobe {
                emby_media::probe::ProbeIntent::ForceRefresh
            } else {
                emby_media::probe::ProbeIntent::ManualRefresh
            },
            source: &source,
            media_path: row.path.as_deref().map(FsPath::new),
            data_dir: &state.config.data_dir,
            prefer_sidecar: provider_cfg.prefer_mediainfo_sidecar,
            persist_mode: provider_cfg.persist_media_info_mode,
            allow_live_probe: true,
            allow_remote_strm_probe: true,
            remote_strm_interval_ms: 0,
            probe_semaphore: &state.probe_semaphore,
            background_probe_gate: None,
            remote_strm_throttle: None,
            known_sibling_sidecar: None,
            check_central_sidecar: true,
            known_local_file_size: None,
        })
        .await?
    else {
        return Ok(false);
    };
    emby_db::repo::items::persist_probed_media(&state.db, row.id, &resolved.result.to_db_fields())
        .await?;
    tracing::info!("Probed media info for '{}'", row.name);
    Ok(true)
}

pub(super) async fn media_source_for_probe(
    row: &emby_db::models::MediaItemRow,
) -> AppResult<Option<MediaSource>> {
    if let Some(target) = row.strm_target() {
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

impl RefreshQuery {
    pub(super) fn replacement_flags(&self) -> (bool, bool) {
        let metadata = self.replace_all_metadata.unwrap_or(false)
            || is_full_refresh(&self.metadata_refresh_mode);
        let images_disabled = self.image_refresh_mode.as_deref().is_some_and(|mode| {
            matches!(
                mode.trim().to_ascii_lowercase().as_str(),
                "none" | "disabled" | "false"
            )
        });
        let images = self.replace_all_images.unwrap_or_else(|| {
            is_full_refresh(&self.image_refresh_mode) || (metadata && !images_disabled)
        });
        (metadata, images)
    }
}

pub(super) struct MetadataProviderConfig {
    pub(super) providers: emby_metadata::scraper::ProviderBundle,
    pub(super) proxy_url: Option<String>,
    pub(super) language: String,
    prefer_mediainfo_sidecar: bool,
    persist_media_info_mode: emby_core::state::MediaInfoPersistMode,
}

impl MetadataProviderConfig {
    pub(super) fn sources(
        &self,
        opts: &emby_metadata::scraper::ScrapeOptions,
    ) -> Vec<emby_metadata::scraper::ScrapeSource<'_>> {
        let mut sources = self.providers.scrape_sources();
        for source in &mut sources {
            source.priority = configured_source_priority(
                source.name,
                &opts.metadata_fetcher_order,
                source.provider.priority(),
            );
        }
        sources
    }
}

pub(super) async fn metadata_provider_config(
    state: &ApiState,
    lib_opts: &Value,
) -> MetadataProviderConfig {
    let rt = state.runtime_config.read().await;
    let language = lib_opts
        .get("PreferredMetadataLanguage")
        .and_then(Value::as_str)
        .filter(|v| !v.is_empty())
        .or(rt.preferred_metadata_language.as_deref())
        .unwrap_or("zh-CN")
        .to_owned();
    let country = lib_opts
        .get("MetadataCountryCode")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_ascii_uppercase)
        .unwrap_or_else(|| rt.effective_metadata_country().to_string());
    MetadataProviderConfig {
        providers: emby_metadata::scraper::ProviderBundle::from_app_state(
            state, &rt, &language, &country,
        ),
        language,
        proxy_url: rt.http_proxy.clone(),
        prefer_mediainfo_sidecar: rt.enhancements.prefer_strm_mediainfo_sidecar,
        persist_media_info_mode: rt.enhancements.persist_media_info_mode,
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

pub(super) fn scrape_options_from_library_options(
    lib_opts: &serde_json::Value,
    item_type: &str,
) -> emby_metadata::scraper::ScrapeOptions {
    emby_metadata::scraper::ScrapeOptions::from_library_options(lib_opts, item_type)
}

pub(super) type DirCompanionCache =
    Arc<tokio::sync::Mutex<std::collections::HashMap<PathBuf, Arc<CachedDirCompanions>>>>;

pub(super) struct CachedDirCompanions {
    nfo_by_stem: std::collections::HashMap<String, PathBuf>,
    images: Vec<(String, PathBuf)>,
    media_file_count: usize,
}

async fn load_dir_companions(
    dir: &FsPath,
    cache: &DirCompanionCache,
) -> AppResult<Arc<CachedDirCompanions>> {
    if let Some(existing) = cache.lock().await.get(dir).cloned() {
        return Ok(existing);
    }

    let mut nfo_by_stem = std::collections::HashMap::new();
    let mut images = Vec::new();
    let mut media_file_count = 0usize;

    let mut entries = match tokio::fs::read_dir(dir).await {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let empty = Arc::new(CachedDirCompanions {
                nfo_by_stem,
                images,
                media_file_count,
            });
            cache
                .lock()
                .await
                .insert(dir.to_path_buf(), Arc::clone(&empty));
            return Ok(empty);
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
        let is_file = match entry.file_type().await {
            Ok(ft) if ft.is_file() => true,
            Ok(ft) if ft.is_symlink() => tokio::fs::metadata(&path)
                .await
                .map(|m| m.is_file())
                .unwrap_or(false),
            Ok(_) => false,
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
        if emby_scanner::formats::is_media_file(&path) {
            media_file_count += 1;
            continue;
        }
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        if emby_scanner::formats::is_nfo_file(&path) {
            nfo_by_stem.entry(stem).or_insert(path);
        } else if emby_scanner::formats::is_image_file(&path) {
            images.push((stem, path));
        }
    }

    let listing = Arc::new(CachedDirCompanions {
        nfo_by_stem,
        images,
        media_file_count,
    });
    cache
        .lock()
        .await
        .insert(dir.to_path_buf(), Arc::clone(&listing));
    Ok(listing)
}

/// Strictly item-type-aware companion metadata lookup with per-directory
/// caching so recursive TV refreshes never bind `tvshow.nfo` to individual
/// episodes or re-stat the same cloud-drive folder O(N^2) times.
pub(super) async fn companion_metadata_files_cached(
    media_path: Option<&FsPath>,
    item_type: &str,
    cache: &DirCompanionCache,
) -> AppResult<(Option<PathBuf>, Vec<PathBuf>)> {
    let Some(media_path) = media_path else {
        return Ok((None, Vec::new()));
    };
    let is_folder_item = matches!(item_type, "Series" | "Season");
    let (dir, media_stem) = if is_folder_item {
        let dir = if tokio::fs::metadata(media_path)
            .await
            .is_ok_and(|meta| meta.is_dir())
        {
            media_path
        } else {
            let Some(parent) = media_path.parent() else {
                return Ok((None, Vec::new()));
            };
            parent
        };
        (dir, String::new())
    } else {
        let Some(parent) = media_path.parent() else {
            return Ok((None, Vec::new()));
        };
        let stem = media_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        (parent, stem)
    };

    let listing = load_dir_companions(dir, cache).await?;
    let nfo_path = match item_type {
        // Episodes MUST ONLY consume their own episode-stem NFO; binding
        // `tvshow.nfo` or `season.nfo` would corrupt episode metadata and
        // collapse multiple episodes onto one entity.
        "Episode" => listing.nfo_by_stem.get(&media_stem).cloned(),
        "Series" => listing.nfo_by_stem.get("tvshow").cloned(),
        "Season" => listing.nfo_by_stem.get("season").cloned(),
        _ => listing.nfo_by_stem.get(&media_stem).cloned().or_else(|| {
            (listing.media_file_count <= 1)
                .then(|| listing.nfo_by_stem.get("movie").cloned())
                .flatten()
        }),
    };

    let allow_shared_dir_images = match item_type {
        "Episode" => false,
        "Series" | "Season" => true,
        _ => listing.media_file_count <= 1,
    };
    let image_paths = listing
        .images
        .iter()
        .filter_map(|(stem, path)| {
            let matches_stem = !media_stem.is_empty()
                && (stem == &media_stem
                    || stem
                        .strip_prefix(&media_stem)
                        .is_some_and(|rest| rest.starts_with('-') || rest.starts_with('.')));
            let matches_shared = allow_shared_dir_images
                && matches!(
                    stem.as_str(),
                    "poster"
                        | "folder"
                        | "cover"
                        | "tvshow"
                        | "season"
                        | "fanart"
                        | "backdrop"
                        | "background"
                        | "banner"
                        | "thumb"
                        | "thumbnail"
                        | "landscape"
                        | "logo"
                        | "clearlogo"
                        | "disc"
                        | "art"
                        | "clearart"
                );
            (matches_stem || matches_shared).then(|| path.clone())
        })
        .collect();

    Ok((nfo_path, image_paths))
}

pub(super) async fn refresh_collection(
    state: ApiState,
    collection: emby_db::models::CollectionRow,
    replace_images: bool,
    refresh_claim: emby_core::concurrency::InflightGuard<Uuid>,
) {
    if collection.is_locked {
        return;
    }
    let Some(tmdb_id) = collection
        .provider_ids
        .get("Tmdb")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
    else {
        return;
    };
    let cfg = metadata_provider_config(&state, &Value::Null).await;
    let Some(provider) = cfg.providers.tmdb else {
        return;
    };
    let collection_id = collection.id;
    let collection_public_id = collection.public_id.to_string();

    tokio::spawn(async move {
        let _refresh_claim = refresh_claim;
        let result = async {
            let _permit = state.acquire_metadata_refresh_permit().await?;
            let metadata = provider.get_collection_metadata(&tmdb_id, Some(&cfg.language)).await?;
            let existing = emby_db::repo::images::list_owner_images_ordered(
                &state.db, "Collection", collection_id,
            )
            .await?;
            let missing = |kind: &str| {
                replace_images || !existing.iter().any(|img| img.image_type.eq_ignore_ascii_case(kind))
            };
            let wanted: Vec<_> = ["Primary", "Backdrop"].into_iter().filter(|kind| missing(kind)).collect();
            let images = if wanted.is_empty() {
                Vec::new()
            } else {
                provider.get_collection_images(&tmdb_id).await?
            };
            if !emby_db::repo::collections::refresh_tmdb_metadata(
                &state.db,
                collection_id,
                &tmdb_id,
                metadata.title.as_deref(),
                metadata.overview.as_deref(),
            )
            .await? {
                return Ok(());
            }
            state.invalidate_media_read_cache().await;
            for kind in wanted {
                if let Some(image) = images.iter().find(|image| image.image_type == kind)
                    && let Err(error) = save_remote_image(
                        &state, "Collection", collection_id, kind, Some(0), &image.url,
                    ).await
                {
                    tracing::warn!(%collection_id, kind, %error, "Keeping existing collection artwork");
                }
            }
            Ok::<(), AppError>(())
        }
        .await;

        match result {
            Err(error) => {
                tracing::warn!(collection_id = %collection_id, "Collection refresh failed: {error}");
                state.broadcast_admin_ws(WsMessage {
                    message_type: "MetadataRefreshCompleted".into(),
                    data: json!({
                        "ItemId": collection_id.to_string(),
                        "PublicId": collection_public_id,
                        "Status": "Failed",
                        "Error": error.to_string(),
                    }),
                    message_id: Uuid::new_v4().to_string(),
                });
            }
            Ok(()) => {
                state.broadcast_ws(WsMessage {
                    message_type: "LibraryChanged".into(),
                    data: json!({
                        "ItemsAdded": [],
                        "ItemsRemoved": [],
                        "ItemsUpdated": [collection_public_id],
                        "FoldersAddedTo": [],
                        "FoldersRemovedFrom": [],
                        "IsEmpty": false,
                    }),
                    message_id: Uuid::new_v4().to_string(),
                });
                state.broadcast_admin_ws(WsMessage {
                    message_type: "MetadataRefreshCompleted".into(),
                    data: json!({
                        "ItemId": collection_id.to_string(),
                        "PublicId": collection_public_id,
                        "Status": "Completed",
                    }),
                    message_id: Uuid::new_v4().to_string(),
                });
            }
        }
    });
}
