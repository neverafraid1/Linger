use super::*;

pub(super) async fn finish_collection(
    session: &ScrapeSession<'_>,
    library_id: i64,
    image_lang: &str,
    update: MediaItemUpdate,
    posterizarr_dispatch_needed: bool,
) -> ScrapeOutcome {
    let pool = session.pool;
    let options = session.options;
    // ── Step 7: 电影自动合集（ImportCollections + MinCollectionItems）──
    let touched_collection_id = update.tmdb_collection_id;
    let touched_collection_name = update.tmdb_collection_name;
    if session.item_type == "Movie"
        && update.is_locked != Some(true)
        && options.import_collections
        && !options.defer_collection_sync
        && let Some(collection_tmdb_id) = touched_collection_id.as_deref()
        && let Err(error) = sync_library_tmdb_collection(
            pool,
            library_id,
            collection_tmdb_id,
            touched_collection_name.as_deref(),
            options.min_collection_items,
            session.cache_dir,
            session.lang,
            image_lang,
            session.proxy_url,
            session.collection_provider,
        )
        .await
    {
        warn!(
            collection_tmdb_id,
            "Failed to sync automatic TMDB collection for '{}': {error}", session.name
        );
    }

    ScrapeOutcome::Updated {
        tmdb_collection_id: touched_collection_id,
        posterizarr_dispatch_needed,
        tmdb_collection_name: touched_collection_name,
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn sync_library_tmdb_collection(
    pool: &PgPool,
    library_id: i64,
    tmdb_collection_id: &str,
    fallback_name: Option<&str>,
    min_collection_items: usize,
    cache_dir: &Path,
    language: &str,
    image_language: &str,
    proxy_url: Option<&str>,
    shared_tmdb: Option<&crate::tmdb::TmdbProvider>,
) -> anyhow::Result<()> {
    let movie_ids = emby_db::repo::collections::list_library_movie_version_ids_by_tmdb_collection(
        pool,
        library_id,
        tmdb_collection_id,
    )
    .await?;
    let existing =
        emby_db::repo::collections::find_by_tmdb_collection_id(pool, tmdb_collection_id).await?;
    if existing.is_none() && movie_ids.len() < min_collection_items.max(1) {
        return Ok(());
    }

    let collection_name = fallback_name
        .filter(|name| !name.trim().is_empty())
        .unwrap_or("合集");
    let (collection_id, created) = emby_db::repo::collections::upsert_tmdb_collection(
        pool,
        tmdb_collection_id,
        collection_name,
        None,
        &movie_ids,
    )
    .await?;

    if existing.as_ref().is_some_and(|row| row.is_locked) {
        return Ok(());
    }

    let existing_overview_missing = existing
        .as_ref()
        .and_then(|row| row.overview.as_deref())
        .map(str::trim)
        .unwrap_or_default()
        .is_empty();
    let existing_image_tags =
        emby_db::repo::images::list_owner_image_tags(pool, "Collection", &[collection_id]).await?;
    let has_primary_image = existing_image_tags
        .iter()
        .any(|(_, image_type, _)| image_type.eq_ignore_ascii_case("Primary"));
    let has_backdrop_image = existing_image_tags
        .iter()
        .any(|(_, image_type, _)| image_type.eq_ignore_ascii_case("Backdrop"));

    if !created && !existing_overview_missing && has_primary_image {
        return Ok(());
    }

    let owned_tmdb;
    let tmdb = if let Some(provider) = shared_tmdb {
        provider
    } else {
        let Some(provider) = collection_provider(pool, collection_id, proxy_url, language).await
        else {
            return Ok(());
        };
        owned_tmdb = provider;
        &owned_tmdb
    };
    if (created || existing_overview_missing)
        && let Err(error) =
            refresh_collection_metadata(pool, collection_id, tmdb, tmdb_collection_id, language)
                .await
    {
        warn!(%collection_id, tmdb_collection_id, %error, "Failed to refresh automatic TMDB collection metadata");
    }
    let missing_images = [
        ("Primary", has_primary_image),
        ("Backdrop", has_backdrop_image),
    ]
    .into_iter()
    .filter_map(|(kind, present)| (!present).then_some(kind))
    .collect::<Vec<_>>();
    if !missing_images.is_empty()
        && let Err(error) = refresh_collection_images(
            pool,
            collection_id,
            tmdb,
            tmdb_collection_id,
            &missing_images,
            cache_dir,
            image_language,
            proxy_url,
        )
        .await
    {
        warn!(%collection_id, tmdb_collection_id, %error, "Failed to refresh TMDB collection images");
    }
    info!(
        collection_id = %collection_id,
        tmdb_collection_id,
        created,
        members = movie_ids.len(),
        "Synced automatic TMDB movie collection"
    );
    Ok(())
}

pub(super) async fn collection_provider(
    pool: &PgPool,
    collection_id: i64,
    proxy_url: Option<&str>,
    language: &str,
) -> Option<crate::tmdb::TmdbProvider> {
    // Best-effort collection metadata + artwork enrichment when TMDB API key is configured
    // (DB runtime settings with environment fallback, matching AppConfig::from_env).
    let settings = match emby_db::repo::settings::get_all(pool).await {
        Ok(settings) => settings,
        Err(error) => {
            warn!(collection_id = %collection_id, %error, "Failed to read settings for TMDB collection enrichment");
            HashMap::new()
        }
    };
    let tmdb_key = settings
        .get("tmdb_api_key")
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .or_else(|| {
            std::env::var("TMDB_API_KEY")
                .ok()
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        })?;
    Some(crate::tmdb::TmdbProvider::with_proxy(tmdb_key, 2, proxy_url).with_language(language))
}

async fn refresh_collection_metadata(
    pool: &PgPool,
    collection_id: i64,
    tmdb: &crate::tmdb::TmdbProvider,
    external_id: &str,
    language: &str,
) -> anyhow::Result<()> {
    let meta = tmdb
        .get_collection_metadata(external_id, Some(language))
        .await?;
    let name = meta.title.as_deref().filter(|v| !v.trim().is_empty());
    let overview = meta.overview.as_deref().filter(|v| !v.trim().is_empty());
    let provider_ids = serde_json::json!({ "Tmdb": external_id });
    emby_db::repo::collections::update_manual_metadata(
        pool,
        collection_id,
        name,
        overview,
        overview.is_some(),
        Some(&provider_ids),
        None,
    )
    .await?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn refresh_collection_images(
    pool: &PgPool,
    collection_id: i64,
    tmdb: &crate::tmdb::TmdbProvider,
    external_id: &str,
    missing: &[&str],
    cache_dir: &Path,
    language: &str,
    proxy_url: Option<&str>,
) -> anyhow::Result<()> {
    let images = tmdb.get_collection_images(external_id).await?;
    let client = build_http_client(proxy_url)?;
    for &image_type in missing {
        let Some(remote) = best_remote_image(&images, image_type, language, 0) else {
            continue;
        };
        let stored = match download_image(&client, &remote.url, cache_dir).await {
            Ok(stored) => stored,
            Err(error) => {
                warn!(%collection_id, image_type, %error, "Failed to download TMDB collection image");
                continue;
            }
        };
        let image = stage_image(image_type, 0, &stored, Some(remote));
        let slot = (image_type != "Backdrop").then_some(0);
        if let Err(error) =
            upsert_owned_image(pool, "Collection", collection_id, slot, &image).await
        {
            warn!(%collection_id, image_type, %error, "Failed to store TMDB collection image");
        }
    }
    Ok(())
}
