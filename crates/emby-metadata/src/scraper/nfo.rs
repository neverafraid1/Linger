use super::*;

#[derive(Default)]
pub(super) struct LocalNfo {
    pub(super) metadata: Option<MetadataResult>,
    pub(super) write_path: Option<PathBuf>,
}

impl LocalNfo {
    pub(super) async fn read_checked(path: &Path) -> Result<Option<NfoMetadata>, ()> {
        match parse_file(path).await {
            Ok(metadata) => Ok(Some(metadata)),
            // Opening follows symlinks. Only a missing directory entry is safe
            // to replace with an automatically generated sidecar.
            Err(AppError::IoError(error))
                if error.kind() == std::io::ErrorKind::NotFound
                    && tokio::fs::symlink_metadata(path)
                        .await
                        .is_err_and(|err| err.kind() == std::io::ErrorKind::NotFound) =>
            {
                Ok(None)
            }
            Err(error) => {
                warn!(
                    path = %path.display(),
                    reason = %error,
                    "Cannot read local NFO, suppressing automatic NFO write for this scrape"
                );
                Err(())
            }
        }
    }

    pub(super) async fn prepare(
        media_path: Option<&Path>,
        nfo_path: Option<&Path>,
        item_type: &str,
        options: &ScrapeOptions,
    ) -> Self {
        let save = options.save_local_metadata && !options.fill_missing_only;
        let canonical = media_path.map(|path| nfo_path_for_media_item(path, item_type));
        let source = if options.read_local_metadata {
            nfo_path.or(canonical.as_deref())
        } else {
            None
        };
        let metadata = match source {
            Some(path) => match Self::read_checked(path).await {
                Ok(metadata) => metadata.map(nfo_to_metadata_result),
                Err(()) => return Self::default(),
            },
            None => None,
        };

        // A scanner-supplied sidecar can differ from the canonical write target.
        // Validate the target even when local metadata import is disabled.
        let write_path = if save
            && let Some(path) = canonical.as_deref()
            && (source == Some(path) || Self::read_checked(path).await.is_ok())
        {
            canonical
        } else {
            None
        };
        Self {
            metadata,
            write_path,
        }
    }
}

pub(super) async fn save_local_nfo(path: Option<&Path>, merged: &MetadataResult, item_type: &str) {
    let Some(path) = path else {
        return;
    };
    let nfo_data = build_nfo_data(merged, item_type);
    match write_nfo(path, &nfo_data).await {
        Ok(()) => info!("Wrote NFO: {}", path.display()),
        Err(error) => {
            warn!(path = %path.display(), %error, "Failed to write local NFO after saving metadata");
        }
    }
}

/// 把 NfoMetadata 转换为 MetadataResult
pub(super) fn nfo_to_metadata_result(nfo: NfoMetadata) -> MetadataResult {
    let actors: Vec<PersonInfo> = nfo
        .actors
        .iter()
        .map(|a| PersonInfo {
            name: a.name.clone(),
            role: a.role.clone(),
            order: a.order,
            image_url: a.thumb.clone(),
            provider_ids: a.provider_ids.clone(),
        })
        .collect();

    let directors: Vec<PersonInfo> = nfo
        .directors
        .iter()
        .map(|d| PersonInfo {
            name: d.clone(),
            role: Some("Director".into()),
            ..Default::default()
        })
        .collect();

    let writers: Vec<PersonInfo> = nfo
        .writers
        .iter()
        .map(|w| PersonInfo {
            name: w.clone(),
            role: Some("Writer".into()),
            ..Default::default()
        })
        .collect();

    MetadataResult {
        lock_data: nfo.lock_data,
        locked_fields: nfo.locked_fields,
        collection_id: nfo.collection_tmdb_id,
        collection_name: nfo.collection_name,
        production_locations: nfo.countries,
        title: nfo.title.or(nfo.episode_title),
        original_title: nfo.original_title,
        sort_title: nfo.sort_title,
        overview: nfo.plot,
        tagline: nfo.tagline,
        year: nfo.year,
        premiere_date: nfo.premiered.or(nfo.aired),
        status: nfo.status,
        runtime_minutes: nfo.runtime,
        community_rating: nfo.rating,
        official_rating: nfo.mpaa,
        genres: nfo.genres,
        tags: nfo.tags,
        studios: nfo.studios,
        directors,
        writers,
        actors,
        provider_ids: nfo.provider_ids,
        season_number: nfo.season,
        episode_number: nfo.episode,
        ..Default::default()
    }
}

/// 从合并后的 MetadataResult 构建 NfoWriteData
pub(super) fn build_nfo_data(meta: &MetadataResult, item_type: &str) -> NfoWriteData {
    let actors: Vec<NfoWriteActor> = meta
        .actors
        .iter()
        .map(|a| NfoWriteActor {
            name: a.name.clone(),
            role: a.role.clone(),
            order: a.order,
            thumb: a.image_url.clone(),
            provider_ids: a.provider_ids.clone(),
        })
        .collect();

    NfoWriteData {
        item_type: match item_type {
            "Series" => "tvshow".into(),
            "Season" => "season".into(),
            "Episode" => "episodedetails".into(),
            _ => "movie".into(),
        },
        title: meta.title.clone(),
        original_title: meta.original_title.clone(),
        sort_title: meta.sort_title.clone(),
        year: meta.year,
        plot: meta.overview.clone(),
        tagline: meta.tagline.clone(),
        rating: meta.community_rating,
        mpaa: meta.official_rating.clone(),
        runtime: meta.runtime_minutes,
        genres: meta.genres.clone(),
        tags: meta.tags.clone(),
        studios: meta.studios.clone(),
        countries: meta.production_locations.clone(),
        collection_name: meta.collection_name.clone(),
        collection_tmdb_id: meta.collection_id.clone(),
        directors: meta.directors.iter().map(|d| d.name.clone()).collect(),
        writers: meta.writers.iter().map(|w| w.name.clone()).collect(),
        actors,
        premiered: meta.premiere_date.clone(),
        status: meta.status.clone(),
        tmdb_id: meta.provider_ids.get("Tmdb").cloned(),
        imdb_id: meta.provider_ids.get("Imdb").cloned(),
        tvdb_id: meta.provider_ids.get("Tvdb").cloned(),
        bangumi_id: meta.provider_ids.get("Bangumi").cloned(),
        season: meta.season_number,
        episode: meta.episode_number,
    }
}
