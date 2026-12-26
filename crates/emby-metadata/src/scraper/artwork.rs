use super::*;

#[derive(Default)]
pub(super) struct LocalArtwork {
    tags: HashMap<String, String>,
    backdrops: Vec<String>,
    added: bool,
}

impl ScrapeSession<'_> {
    pub(super) async fn load_local_artwork(&self, item_id: i64) -> anyhow::Result<LocalArtwork> {
        let (mut tags, mut backdrops) = existing_image_tags(self.pool, item_id).await?;
        if self.row.is_locked() || row_has_locked_field(self.row, "Images") {
            return Ok(LocalArtwork {
                added: false,
                tags,
                backdrops,
            });
        }
        let changed = apply_local_images(
            self.pool,
            item_id,
            self.media_type,
            self.media_path,
            self.local_image_paths,
            &self.options.replace_local_image_paths,
            &mut tags,
            &mut backdrops,
        )
        .await;
        Ok(LocalArtwork {
            added: changed,
            tags,
            backdrops,
        })
    }

    pub(super) async fn images_only(
        &self,
        providers: &[&ScrapeSource<'_>],
    ) -> anyhow::Result<ScrapeOutcome> {
        let merged = MetadataResult {
            provider_ids: provider_ids_json_to_map(&self.row.provider_ids),
            ..Default::default()
        };
        let language = self
            .options
            .preferred_image_language
            .as_deref()
            .unwrap_or(self.lang);
        let result = refresh_artwork(self, self.row, providers, language, &merged).await?;
        if !result.changed && !result.dispatch {
            return Ok(ScrapeOutcome::NoMatch);
        }
        Ok(ScrapeOutcome::Updated {
            tmdb_collection_id: None,
            tmdb_collection_name: None,
            posterizarr_dispatch_needed: result.dispatch,
        })
    }

    pub(super) async fn no_metadata(
        &self,
        last_provider_error: Option<String>,
    ) -> anyhow::Result<ScrapeOutcome> {
        let name = self.name;
        // Without a trusted provider identity there is no safe way to join a
        // newly found file to another work. Local artwork can still be stored
        // against its provisional entity, while existing metadata & artwork
        // remain untouched even during forced refreshes.
        let artwork = self.load_local_artwork(self.item_id).await?;
        debug!("No metadata found for '{}'", name);
        if !artwork.added {
            return match last_provider_error {
                Some(error) => Err(anyhow::anyhow!(error)),
                None => Ok(ScrapeOutcome::NoMatch),
            };
        }
        info!("Imported local images for '{}'", name);
        Ok(ScrapeOutcome::Updated {
            tmdb_collection_id: None,
            posterizarr_dispatch_needed: false,
            tmdb_collection_name: None,
        })
    }
}

pub(super) fn dispatch_on_miss(kind: &str, replace_images: bool) -> bool {
    kind == "Primary" || (replace_images && kind == "Backdrop")
}

pub(super) struct ArtworkResult {
    pub(super) changed: bool,
    pub(super) dispatch: bool,
}

async fn asset_ids(
    series: &SeriesLookup<'_>,
    media_type: MediaType,
    merged: &MetadataResult,
) -> anyhow::Result<AssetIds> {
    let (ids, season, episode) = if matches!(media_type, MediaType::Season | MediaType::Episode) {
        let Some(row) = series.get().await? else {
            return Ok(AssetIds::default());
        };
        if media_type == MediaType::Season {
            (&row.ids, row.index_number, None)
        } else {
            (&row.ids, row.parent_index_number, row.index_number)
        }
    } else {
        (&merged.provider_ids, None, None)
    };
    let number = |name: &str| {
        ids.get(name)
            .and_then(|s| s.parse::<u64>().ok())
            .filter(|n| *n > 0)
    };
    Ok(AssetIds {
        tmdb: number("Tmdb"),
        tvdb: number("Tvdb"),
        season,
        episode,
    })
}

pub(super) fn row_has_locked_field(row: &MediaItemRow, field: &str) -> bool {
    let locked: Vec<String> = row
        .locked_fields
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str().map(str::to_owned))
        .collect();
    field_locked(&locked, field)
}

pub(super) fn artwork_is_locked(row: &MediaItemRow, merged: &MetadataResult) -> bool {
    row.is_locked()
        || merged.lock_data
        || row_has_locked_field(row, "Images")
        || field_locked(&merged.locked_fields, "Images")
}

pub(super) async fn refresh_artwork(
    session: &ScrapeSession<'_>,
    existing_row: &MediaItemRow,
    image_providers: &[&ScrapeSource<'_>],
    image_lang: &str,
    merged: &MetadataResult,
) -> anyhow::Result<ArtworkResult> {
    if artwork_is_locked(existing_row, merged) {
        return Ok(ArtworkResult {
            changed: false,
            dispatch: false,
        });
    }
    let pool = session.pool;
    let item_id = existing_row.id;
    let series = SeriesLookup::new(pool, item_id);
    let media_type = session.media_type;
    let options = session.options;
    // Metadata-only refreshes preserve cached artwork. For `replace_images`,
    // keep the existing DB rows intact until fresh artwork downloads succeed so
    // an upstream failure never leaves the item without posters or backdrops.
    let local = if options.replace_images {
        LocalArtwork::default()
    } else {
        session.load_local_artwork(item_id).await?
    };
    let mut result = ArtworkResult {
        changed: local.added,
        dispatch: false,
    };
    let mut artwork = ArtworkRefresh {
        changed: false,
        tags: local.tags,
        backdrops: local.backdrops,
        downloaded: HashSet::new(),
        staged: Vec::new(),
        client: build_http_client(session.proxy_url)?,
        entity_id: existing_row.entity_id,
    };
    for src in image_providers {
        if image_requirements_satisfied(&artwork.tags, &artwork.backdrops, options) {
            break;
        }
        if let Some(fetcher) = src.provider.posterizarr() {
            result.dispatch |= artwork
                .fill_posterizarr(session, &series, fetcher, merged)
                .await?;
            continue;
        }
        if src.name == "TheMovieDb"
            && media_type == MediaType::Episode
            && artwork
                .fill_episode_still(session, merged, image_lang)
                .await
        {
            continue;
        }
        let Some(ext_id) = image_external_id(&series, media_type, src.name, merged).await? else {
            continue;
        };
        let images = match src.provider.get_images(&ext_id, media_type).await {
            Ok(images) => images,
            Err(AppError::NotFound(message)) => {
                debug!("{} has no images for {ext_id}: {message}", src.name);
                continue;
            }
            Err(error) => {
                warn!("{} get_images failed for {ext_id}: {error}", src.name);
                continue;
            }
        };
        artwork.fill(session, &images, image_lang).await;
    }

    result.changed |= artwork.changed;
    artwork.commit(pool, session.cache_dir).await?;
    Ok(result)
}

pub(super) struct ArtworkRefresh {
    pub(super) changed: bool,
    pub(super) tags: HashMap<String, String>,
    pub(super) backdrops: Vec<String>,
    pub(super) downloaded: HashSet<String>,
    pub(super) staged: Vec<StagedImage>,
    pub(super) client: reqwest::Client,
    pub(super) entity_id: i64,
}

pub(super) struct ArtworkDownload<'a> {
    pub(super) kind: &'static str,
    pub(super) candidates: Vec<&'a RemoteImageResult>,
    pub(super) limit: usize,
    pub(super) min_width: u32,
}

impl<'a> ArtworkDownload<'a> {
    async fn fetch(
        self,
        client: &reqwest::Client,
        cache_dir: &Path,
        existing_backdrops: &[String],
    ) -> Vec<(&'static str, StoredImageBlob, &'a RemoteImageResult)> {
        let mut found = Vec::new();
        let mut tags = HashSet::new();
        for image in self.candidates {
            let stored = match download_image(client, &image.url, cache_dir).await {
                Ok(blob) => blob,
                Err(error) => {
                    warn!(kind = self.kind, %error, "Artwork download failed");
                    continue;
                }
            };
            if stored.width.is_some_and(|width| width < self.min_width) {
                continue;
            }
            if self.kind == "Backdrop"
                && (existing_backdrops.contains(&stored.tag) || !tags.insert(stored.tag.clone()))
            {
                continue;
            }
            found.push((self.kind, stored, image));
            if found.len() == self.limit {
                break;
            }
        }
        found
    }
}

impl ArtworkRefresh {
    async fn fill_posterizarr(
        &mut self,
        session: &ScrapeSession<'_>,
        series: &SeriesLookup<'_>,
        fetcher: &PosterizarrImageFetcher,
        merged: &MetadataResult,
    ) -> anyhow::Result<bool> {
        let opts = session.options;
        let primary = opts.image_limit("Primary") > 0 && !self.tags.contains_key("Primary");
        let backdrop = opts.image_limit("Backdrop") > 0
            && self.backdrops.is_empty()
            && matches!(session.media_type, MediaType::Movie | MediaType::Series);
        if !primary && !backdrop {
            return Ok(false);
        }
        let ids = asset_ids(series, session.media_type, merged).await?;
        if ids.tmdb.is_none() && ids.tvdb.is_none() {
            return Ok(false);
        }
        let mut dispatch = false;
        for (kind, wanted) in [("Primary", primary), ("Backdrop", backdrop)] {
            if !wanted {
                continue;
            }
            match fetcher
                .fetch_existing_asset(session.media_type, kind, &ids, opts.library_name.as_deref())
                .await
            {
                PosterizarrFetchResult::Miss => {
                    dispatch |= dispatch_on_miss(kind, opts.replace_images)
                }
                PosterizarrFetchResult::Error(error) => {
                    debug!(%error, kind, "Posterizarr unavailable")
                }
                PosterizarrFetchResult::Hit {
                    bytes,
                    content_type,
                } => {
                    self.store_asset(session, kind, &bytes, content_type).await;
                }
            }
        }
        Ok(dispatch)
    }

    async fn store_asset(
        &mut self,
        session: &ScrapeSession<'_>,
        kind: &str,
        bytes: &[u8],
        content_type: &str,
    ) {
        let Ok((width, height)) = crate::images::read_image_dimensions_with_limits(bytes) else {
            warn!(kind, "Posterizarr returned invalid image dimensions");
            return;
        };
        if width < session.options.image_min_width(kind) {
            return;
        }
        let Ok(mut stored) =
            crate::images::store_image_blob(session.cache_dir, bytes, Some(content_type), None)
                .await
        else {
            warn!(kind, "Cannot store Posterizarr image");
            return;
        };
        stored.width = Some(width);
        stored.height = Some(height);
        self.record(session, kind, stored, None).await;
    }

    async fn commit(self, pool: &PgPool, cache_dir: &Path) -> anyhow::Result<()> {
        if self.staged.is_empty() {
            return Ok(());
        }
        let removed_paths =
            emby_db::repo::images::replace_entity_images(pool, self.entity_id, &self.staged)
                .await?;
        if let Err(error) =
            crate::images::remove_unreferenced_image_paths(pool, cache_dir, &removed_paths).await
        {
            warn!(%error, "Cannot remove replaced item artwork after commit");
        }
        Ok(())
    }

    // TMDB episode artwork consists of stills. Try the season payload first
    // and request the full still list only when the primary slot remains empty.
    async fn fill_episode_still(
        &mut self,
        session: &ScrapeSession<'_>,
        merged: &MetadataResult,
        language: &str,
    ) -> bool {
        if session.options.image_limit("Primary") == 0 || self.tags.contains_key("Primary") {
            return true;
        }
        let Some(url) = &merged.primary_image_url else {
            return false;
        };
        let still = RemoteImageResult {
            url: url.clone(),
            thumbnail_url: None,
            image_type: "Primary".into(),
            width: None,
            height: None,
            language: None,
            provider_name: "TheMovieDb".into(),
            rating: None,
            vote_count: None,
        };
        self.fill(session, &[still], language).await;
        self.tags.contains_key("Primary")
    }

    pub(super) fn plan<'a>(
        &mut self,
        images: &'a [RemoteImageResult],
        language: &str,
        options: &ScrapeOptions,
    ) -> Vec<ArtworkDownload<'a>> {
        let mut downloads = Vec::new();
        for kind in [
            "Primary", "Logo", "Thumb", "Banner", "Disc", "Art", "Backdrop",
        ] {
            let limit = if kind == "Backdrop" {
                options
                    .image_limit(kind)
                    .saturating_sub(self.backdrops.len())
            } else {
                usize::from(options.image_limit(kind) > 0 && !self.tags.contains_key(kind))
            };
            if limit == 0 {
                continue;
            }
            let min_width = options.image_min_width(kind);
            let mut candidates = ranked_remote_images(images, kind, language, min_width);
            let mut seen = HashSet::new();
            candidates.retain(|&image| seen.insert(image.url.as_str()));
            if kind == "Backdrop" {
                candidates.retain(|image| self.downloaded.insert(image.url.clone()));
            } else {
                candidates.truncate(4);
            }
            if !candidates.is_empty() {
                downloads.push(ArtworkDownload {
                    kind,
                    candidates,
                    limit,
                    min_width,
                });
            }
        }
        downloads
    }

    pub(super) async fn fill(
        &mut self,
        session: &ScrapeSession<'_>,
        images: &[RemoteImageResult],
        language: &str,
    ) {
        let plans = self.plan(images, language, session.options);
        let mut downloads = Vec::with_capacity(plans.len());
        for plan in plans {
            downloads.push(plan.fetch(&self.client, session.cache_dir, &self.backdrops));
        }
        // Buffered polls four independent types concurrently and emits them
        // in plan order. Workers only produce validated, content-addressed blobs.
        let batches = stream::iter(downloads)
            .buffered(4)
            .collect::<Vec<_>>()
            .await;
        for (kind, stored, image) in batches.into_iter().flatten() {
            self.record(session, kind, stored, Some(image)).await;
        }
    }

    async fn record(
        &mut self,
        session: &ScrapeSession<'_>,
        kind: &str,
        stored: StoredImageBlob,
        image: Option<&RemoteImageResult>,
    ) {
        let backdrop = kind == "Backdrop";
        if backdrop && self.backdrops.contains(&stored.tag) {
            return;
        }
        let index = if backdrop {
            i32::try_from(self.backdrops.len()).unwrap_or(0)
        } else {
            0
        };
        if !self
            .commit_remote_image(session, kind, index, &stored, image)
            .await
        {
            return;
        }
        self.changed = true;
        if backdrop {
            self.backdrops.push(stored.tag);
        } else {
            self.tags.insert(kind.to_string(), stored.tag);
        }
    }

    async fn commit_remote_image(
        &mut self,
        session: &ScrapeSession<'_>,
        kind: &str,
        index: i32,
        stored: &StoredImageBlob,
        remote: Option<&RemoteImageResult>,
    ) -> bool {
        let options = session.options;
        if options.save_artwork_into_media_folders {
            save_local_artwork_copy(
                session.media_path,
                session.item_type,
                kind,
                index,
                &stored.path,
                &stored.format,
                options.replace_images,
            )
            .await;
        }
        let image = stage_image(kind, index, stored, remote);
        if options.replace_images {
            self.staged.push(image);
            return true;
        }
        let slot = (kind != "Backdrop").then_some(index);
        if let Err(error) =
            upsert_owned_image(session.pool, "Entity", self.entity_id, slot, &image).await
        {
            warn!("Failed to store {kind} for '{}': {error}", session.name);
            return false;
        }
        true
    }
}

/// 构建带代理的 HTTP client（用于图片下载）
pub(super) fn build_http_client(proxy_url: Option<&str>) -> anyhow::Result<reqwest::Client> {
    shared_http_client(proxy_url, std::time::Duration::from_secs(60))
        .map_err(|error| anyhow::anyhow!("Build HTTP client failed: {error}"))
}

pub(super) async fn image_external_id(
    series: &SeriesLookup<'_>,
    media_type: MediaType,
    provider_name: &str,
    merged: &MetadataResult,
) -> anyhow::Result<Option<String>> {
    let id = match provider_name {
        "TheMovieDb" => match media_type {
            MediaType::Season | MediaType::Episode => series.key(media_type, "Tmdb").await?,
            _ => merged.provider_ids.get("Tmdb").cloned(),
        },
        "TheTvDb" => match media_type {
            MediaType::Person => None,
            MediaType::Season | MediaType::Episode if !merged.provider_ids.contains_key("Tvdb") => {
                series.key(media_type, "Tvdb").await?
            }
            _ => merged.provider_ids.get("Tvdb").cloned(),
        },
        "FanArt" | "Fanart" | "fanart.tv" => match media_type {
            MediaType::Movie => merged.provider_ids.get("Tmdb").cloned(),
            MediaType::Series => merged.provider_ids.get("Tvdb").cloned(),
            MediaType::Season | MediaType::Episode => series.key(media_type, "Tvdb").await?,
            MediaType::Person => None,
        },
        "Bangumi" => match media_type {
            MediaType::Movie | MediaType::Series => merged.provider_ids.get("Bangumi").cloned(),
            MediaType::Season => {
                if let Some(id) = merged.provider_ids.get("Bangumi") {
                    Some(id.clone())
                } else {
                    series.key(media_type, "Bangumi").await?
                }
            }
            MediaType::Episode | MediaType::Person => None,
        },
        _ => None,
    };
    Ok(id)
}

pub fn image_requirements_satisfied(
    image_tags: &HashMap<String, String>,
    backdrop_tags: &[String],
    options: &ScrapeOptions,
) -> bool {
    let single_types_satisfied = ["Primary", "Logo", "Thumb", "Banner", "Disc", "Art"]
        .iter()
        .all(|image_type| {
            options.image_limit(image_type) == 0 || image_tags.contains_key(*image_type)
        });
    single_types_satisfied && backdrop_tags.len() >= options.image_limit("Backdrop")
}

pub(super) async fn existing_image_tags(
    pool: &PgPool,
    item_id: i64,
) -> anyhow::Result<(HashMap<String, String>, Vec<String>)> {
    let Some((image_tags, backdrop_tags)) =
        emby_db::repo::images::get_entity_image_tags(pool, item_id).await?
    else {
        return Ok((HashMap::new(), Vec::new()));
    };
    let parsed_image_tags = if image_tags.is_null() {
        HashMap::new()
    } else {
        serde_json::from_value(image_tags).map_err(|error| {
            anyhow::anyhow!(
                "Corrupt image_tags JSONB for item {item_id}; aborting scrape to avoid wiping existing artwork: {error}"
            )
        })?
    };
    let parsed_backdrop_tags = if backdrop_tags.is_null() {
        Vec::new()
    } else {
        serde_json::from_value(backdrop_tags).map_err(|error| {
            anyhow::anyhow!(
                "Corrupt backdrop_image_tags JSONB for item {item_id}; aborting scrape to avoid wiping existing backdrops: {error}"
            )
        })?
    };
    Ok((parsed_image_tags, parsed_backdrop_tags))
}

pub(super) fn best_remote_image<'a>(
    images: &'a [RemoteImageResult],
    image_type: &str,
    language: &str,
    min_width: u32,
) -> Option<&'a RemoteImageResult> {
    ranked_remote_images(images, image_type, language, min_width)
        .into_iter()
        .next()
}

pub(super) fn ranked_remote_images<'a>(
    images: &'a [RemoteImageResult],
    image_type: &str,
    language: &str,
    min_width: u32,
) -> Vec<&'a RemoteImageResult> {
    let mut matching: Vec<&RemoteImageResult> = images
        .iter()
        .filter(|img| img.image_type.eq_ignore_ascii_case(image_type))
        .filter(|img| min_width == 0 || img.width.is_none_or(|width| width >= min_width))
        .collect();
    matching.sort_by(|a, b| {
        remote_image_score(b, image_type, language)
            .partial_cmp(&remote_image_score(a, image_type, language))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    matching
}

pub(super) fn remote_image_score(
    image: &RemoteImageResult,
    image_type: &str,
    language: &str,
) -> f64 {
    let backdrop = image_type.eq_ignore_ascii_case("Backdrop");
    let preferred = language.trim();
    let base = preferred.split('-').next().unwrap_or(preferred);
    let textless = preferred.eq_ignore_ascii_case("none");
    let language_score = match image.language.as_deref() {
        None if backdrop || textless => 1000.0,
        None => 100.0,
        Some(lang) if !textless && lang.eq_ignore_ascii_case(preferred) => {
            if backdrop {
                200.0
            } else {
                1000.0
            }
        }
        Some(lang) if !textless && lang.eq_ignore_ascii_case(base) => {
            if backdrop {
                150.0
            } else {
                900.0
            }
        }
        Some(lang) if lang.eq_ignore_ascii_case("en") => 50.0,
        _ => 0.0,
    };
    let confidence = image.vote_count.map_or(1.0, |count| {
        let votes = f64::from(count);
        votes / (votes + 10.0)
    });
    let quality = image.rating.unwrap_or_default().clamp(0.0, 10.0) * confidence;
    let width = f64::from(image.width.unwrap_or_default().min(3840)) / 10_000.0;
    language_score + quality + width
}

pub(super) fn stage_image(
    image_type: &str,
    image_index: i32,
    stored: &StoredImageBlob,
    remote: Option<&RemoteImageResult>,
) -> StagedImage {
    let width = stored
        .width
        .or_else(|| remote.and_then(|image| image.width));
    let height = stored
        .height
        .or_else(|| remote.and_then(|image| image.height));
    StagedImage {
        image_type: image_type.to_owned(),
        image_index,
        path: stored.path.to_string_lossy().into_owned(),
        tag: stored.tag.clone(),
        width: width.and_then(|w| i32::try_from(w).ok()),
        height: height.and_then(|h| i32::try_from(h).ok()),
        format: stored.format.clone(),
        size: Some(stored.size),
    }
}

pub(super) async fn upsert_owned_image(
    pool: &PgPool,
    owner_type: &str,
    owner_id: i64,
    index: Option<i32>,
    image: &StagedImage,
) -> AppResult<()> {
    emby_db::repo::images::upsert_owner_image(
        pool,
        owner_type,
        owner_id,
        &image.image_type,
        index,
        &image.path,
        &image.tag,
        image.width,
        image.height,
        image.size,
        &image.format,
    )
    .await?;
    Ok(())
}
