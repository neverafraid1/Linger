use super::*;

pub(super) async fn materialize_people(
    pool: &PgPool,
    item_id: i64,
    metadata: &MetadataResult,
    sources: &[&ScrapeSource<'_>],
    cache_dir: &Path,
    language: &str,
    proxy_url: Option<&str>,
) {
    let people = persist_person_stubs(pool, item_id, metadata).await;
    if metadata.lock_data
        || field_locked(&metadata.locked_fields, "Cast")
        || !people
            .values()
            .any(|person| person.provider_ids.contains_key("Tmdb"))
    {
        return;
    }
    let Some(provider) = sources
        .iter()
        .filter(|source| source.provider.supports(MediaType::Person))
        .find_map(|source| source.provider.tmdb_collection_provider())
    else {
        return;
    };
    let client = match build_http_client(proxy_url) {
        Ok(client) => client,
        Err(error) => {
            warn!(%error, "Cannot build HTTP client for person metadata");
            return;
        }
    };
    let batch = ActorBatch {
        pool: pool.clone(),
        item_id,
        provider: provider.clone(),
        client,
        cache_dir: cache_dir.to_path_buf(),
        language: language.to_owned(),
    };
    ActorEnrichmentQueue::global().enqueue(batch, people).await;
}

async fn persist_person_stubs(
    pool: &PgPool,
    item_id: i64,
    metadata: &MetadataResult,
) -> HashMap<String, PersonInfo> {
    let mut unique_people = HashMap::new();
    for person in metadata
        .actors
        .iter()
        .chain(metadata.directors.iter())
        .chain(metadata.writers.iter())
    {
        if person.name.trim().is_empty() {
            continue;
        }
        unique_people
            .entry(person_id(person))
            .or_insert_with(|| person.clone());
    }

    let stubs = unique_people
        .iter()
        .filter_map(|(identity_key, person)| {
            let provider_ids = serde_json::to_value(&person.provider_ids)
                .map_err(|error| {
                    warn!(%error, person = %person.name, "Cannot serialize person provider IDs");
                })
                .ok()?;
            Some(PersonStub {
                identity_key: identity_key.clone(),
                name: person.name.clone(),
                provider_ids,
                image_url: person.image_url.clone(),
            })
        })
        .collect::<Vec<_>>();
    let rows = match upsert_stubs(pool, &stubs).await {
        Ok(rows) => rows,
        Err(error) => {
            warn!(%error, "Cannot persist person stubs");
            return HashMap::new();
        }
    };
    if let Err(error) = emby_db::repo::people::cache_item_person_projection(pool, item_id).await {
        warn!(%error, "Cannot update person wire-ID cache");
    }
    let persisted: HashSet<_> = rows.into_iter().map(|row| row.identity_key).collect();
    unique_people.retain(|key, _| persisted.contains(key));
    unique_people
}

pub(super) async fn refresh_person(
    pool: &PgPool,
    tmdb_source: &crate::tmdb::TmdbProvider,
    client: &reqwest::Client,
    cache_dir: &Path,
    language: &str,
    observed: PortraitSnapshot,
    credit: PersonInfo,
) {
    let Some(tmdb_id) = credit.provider_ids.get("Tmdb") else {
        return;
    };
    let detail = match tmdb_source
        .get_metadata(tmdb_id, MediaType::Person, Some(language))
        .await
    {
        Ok(detail) => detail,
        Err(error) => {
            warn!(%error, person = %credit.name, "Person metadata lookup failed");
            return;
        }
    };
    let image_url = detail
        .primary_image_url
        .clone()
        .or(credit.image_url.clone());
    let image = match image_url.as_deref() {
        Some(url) => match download_image(client, url, cache_dir).await {
            Ok(stored) => (
                Some(stored.path.to_string_lossy().to_string()),
                Some(stored.tag),
            ),
            Err(error) => {
                warn!(%error, person = %credit.name, "Person image download failed");
                (None, None)
            }
        },
        None => (None, None),
    };
    let provider_ids =
        serde_json::to_value(&detail.provider_ids).unwrap_or_else(|_| serde_json::json!({}));
    let external_urls = person_external_urls(&detail.provider_ids);
    let premiere_date = parse_metadata_date(detail.premiere_date.as_deref());
    let production_locations = serde_json::json!(detail.production_locations);
    let refresh = PersonMetadataRefresh {
        name: detail.title.as_deref().unwrap_or(&credit.name),
        overview: detail.overview.as_deref(),
        provider_ids: &provider_ids,
        external_urls: &external_urls,
        premiere_date,
        production_locations: &production_locations,
        image_url: image_url.as_deref(),
        image_path: image.0.as_deref(),
        primary_image_tag: image.1.as_deref(),
    };
    if let Err(error) = complete_claimed_metadata_refresh(pool, &observed, refresh).await {
        warn!(%error, person = %credit.name, "Cannot store person metadata");
    }
}

fn person_external_urls(provider_ids: &HashMap<String, String>) -> serde_json::Value {
    let mut urls = Vec::new();
    if let Some(imdb) = provider_id(provider_ids, "Imdb") {
        push_external_url(
            &mut urls,
            "IMDb",
            format!("https://www.imdb.com/name/{imdb}"),
        );
    }
    if let Some(tmdb) = provider_id(provider_ids, "Tmdb") {
        push_external_url(
            &mut urls,
            "TheMovieDb",
            format!("https://www.themoviedb.org/person/{tmdb}"),
        );
    }
    if let Some(url) = provider_id(provider_ids, "Official Website") {
        push_external_url(&mut urls, "Official Website", url.to_string());
    }
    serde_json::to_value(urls).unwrap_or_else(|_| serde_json::json!([]))
}

pub(super) fn people_json(metadata: &MetadataResult) -> serde_json::Value {
    let mut credits = Vec::with_capacity(
        metadata.actors.len() + metadata.directors.len() + metadata.writers.len(),
    );
    for (kind, people) in [
        ("Actor", &metadata.actors),
        ("Director", &metadata.directors),
        ("Writer", &metadata.writers),
    ] {
        for person in people {
            let role = if kind == "Director" {
                Some("Director")
            } else {
                person.role.as_deref()
            };
            let mut credit = serde_json::json!({
                "Name": person.name,
                "Id": person_id(person),
                "Role": role,
                "Type": kind,
            });
            if kind == "Actor" {
                credit["SortOrder"] = serde_json::json!(person.order);
            }
            let primary_image_tag = person.image_url.as_deref().map(stable_tag);
            credit["PrimaryImageTag"] = serde_json::json!(primary_image_tag);
            credit["ImageUrl"] = serde_json::json!(person.image_url);
            credit["ProviderIds"] = serde_json::json!(person.provider_ids);
            credits.push(credit);
        }
    }
    serde_json::Value::Array(credits)
}

pub(super) fn person_id(person: &PersonInfo) -> String {
    provider_id(&person.provider_ids, "Tmdb")
        .map(|id| format!("tmdb-person-{id}"))
        .or_else(|| {
            provider_id(&person.provider_ids, "TvdbPerson")
                .or_else(|| provider_id(&person.provider_ids, "Tvdb"))
                .map(|id| format!("tvdb-person-{id}"))
        })
        .or_else(|| {
            provider_id(&person.provider_ids, "Bangumi").map(|id| format!("bangumi-person-{id}"))
        })
        .unwrap_or_else(|| format!("person-{}", stable_tag(&person.name.trim().to_lowercase())))
}

fn stable_tag(value: &str) -> String {
    let mut hash = 0xcbf29ce484222325u64;
    for byte in value.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}
