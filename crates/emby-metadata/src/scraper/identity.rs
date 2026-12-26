use super::*;

/// Returns true when an incoming local hint (NFO or filename/folder tag)
/// specifies a trusted provider ID that explicitly contradicts `existing`.
pub fn has_conflicting_provider_id(
    existing: &serde_json::Value,
    incoming: &HashMap<String, String>,
) -> bool {
    compare_identity(&provider_ids_json_to_map(existing), incoming) == IdentityMatch::Conflict
}

/// Returns true when a canonical `media_entities` row already has complete
/// scraped metadata and required artwork, so newly ingested sibling versions
/// can bind directly without redundant remote TMDB/TVDB/FanArt calls.
pub fn entity_metadata_is_complete(
    row: &MediaItemRow,
    options: &ScrapeOptions,
    has_image_providers: bool,
    tvdb_available: bool,
) -> bool {
    if !options.reuse_existing_canonical
        || options.replace_metadata
        || options.replace_images
        || options.force_title_search
        || options.fill_missing_only
    {
        return false;
    }
    if row.is_locked() {
        return true;
    }
    let Some(provider_obj) = row.provider_ids.as_object() else {
        return false;
    };
    let has_trusted_identity = TRUSTED_PROVIDERS.iter().any(|provider| {
        provider_obj.iter().any(|(k, v)| {
            k.eq_ignore_ascii_case(provider) && v.as_str().is_some_and(|id| !id.trim().is_empty())
        })
    });
    if !has_trusted_identity {
        return false;
    }

    // Distinguish a fully completed Step-5 scrape from an interrupted Step-3
    // provider binding stub.
    let has_populated_metadata = row
        .external_urls
        .as_array()
        .is_some_and(|arr| !arr.is_empty())
        || row
            .overview
            .as_deref()
            .is_some_and(|text| !text.trim().is_empty())
        || row.premiere_date.is_some()
        || row.community_rating.is_some()
        || row.people.as_array().is_some_and(|arr| !arr.is_empty())
        || row.genres.as_array().is_some_and(|arr| !arr.is_empty());
    if !has_populated_metadata {
        return false;
    }

    // For Movie/Series/Season, require a Primary image when remote image
    // fetchers are enabled and Primary limit > 0. Episodes frequently lack
    // stills on TMDB even after a successful scrape.
    let wants_remote_primary = has_image_providers
        && options.image_limit("Primary") > 0
        && (!options.image_fetchers_configured || !options.image_fetcher_order.is_empty());
    let wants_titlecard = options.image_fetchers_configured
        && options
            .image_fetcher_order
            .iter()
            .any(|name| fetcher_matches(name, "Posterizarr"));
    if wants_remote_primary && (wants_titlecard || !row.r#type.eq_ignore_ascii_case("Episode")) {
        let has_primary = row
            .image_tags
            .get("Primary")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|tag| !tag.trim().is_empty());
        if !has_primary {
            return false;
        }
    }

    // Do not skip when a Movie is still missing its TVDB crosswalk while TVDB
    // is configured and enabled.
    let tvdb_enabled = !options.metadata_fetchers_configured
        || options
            .metadata_fetcher_order
            .iter()
            .any(|name| fetcher_matches(name, "TheTvDb"));
    if tvdb_available && tvdb_enabled && row.r#type.eq_ignore_ascii_case("Movie") {
        let has_tvdb = provider_obj.iter().any(|(k, v)| {
            k.eq_ignore_ascii_case("Tvdb") && v.as_str().is_some_and(|id| !id.trim().is_empty())
        });
        if !has_tvdb {
            return false;
        }
    }

    true
}

/// Returns true when an episode name looks like an unlocalized placeholder
/// (e.g. `第 5 集`, `第05话`, `Episode 5`, `Ep. 05`, `E05`, `S01E05`, or pure digits).
pub fn is_placeholder_episode_title(name: &str) -> bool {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return true;
    }
    if trimmed.chars().all(|c| c.is_ascii_digit()) {
        return true;
    }

    // Chinese placeholders: 第 5 集 / 第05话 / 第12話 / 第3回 / 第1期
    if let Some(rest) = trimmed.strip_prefix('第') {
        let rest = rest.trim();
        let rest = rest
            .strip_suffix('集')
            .or_else(|| rest.strip_suffix('话'))
            .or_else(|| rest.strip_suffix('話'))
            .or_else(|| rest.strip_suffix('回'))
            .or_else(|| rest.strip_suffix('期'))
            .map(str::trim);
        if let Some(digits) = rest
            && !digits.is_empty()
            && digits.chars().all(|c| c.is_ascii_digit())
        {
            return true;
        }
    }

    let lower = trimmed.to_ascii_lowercase();
    for prefix in ["episode", "ep.", "ep", "e"] {
        if let Some(rest) = lower.strip_prefix(prefix) {
            let digits = rest.trim_start_matches([' ', '.', '#', '-', '_']).trim();
            if !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()) {
                return true;
            }
        }
    }

    // S01E05 / S1E12 style
    if let Some(rest) = lower.strip_prefix('s')
        && let Some((season_part, ep_part)) = rest.split_once('e')
        && !season_part.is_empty()
        && !ep_part.is_empty()
        && season_part.chars().all(|c| c.is_ascii_digit())
        && ep_part.chars().all(|c| c.is_ascii_digit())
    {
        return true;
    }

    false
}

/// Identity evidence is independent of field priority. Manual Identify stores
/// its selected IDs before scraping. A conflicting NFO or an explicit title
/// reset discards the entire old identity, including its other aliases.
pub(super) struct IdentityResolution {
    pub(super) ids: HashMap<String, String>,
    pub(super) hierarchy: HashMap<&'static str, HierarchyLookup>,
    pub(super) replace_stored: bool,
}

impl IdentityResolution {
    fn take_hierarchy(
        ids: &mut HashMap<String, String>,
        item_type: &str,
    ) -> HashMap<&'static str, HierarchyLookup> {
        let media_type = match item_type {
            "Season" => MediaType::Season,
            "Episode" => MediaType::Episode,
            _ => return HashMap::new(),
        };
        let mut hierarchy = HashMap::new();
        for provider in ["Tmdb", "Tvdb", "Bangumi"] {
            if let Some(key) = ids
                .get(provider)
                .and_then(|id| HierarchyLookup::parse(id, media_type))
            {
                ids.remove(provider);
                hierarchy.insert(provider, key);
            }
        }
        hierarchy
    }

    pub(super) fn new(
        stored: &serde_json::Value,
        nfo: Option<&MetadataResult>,
        media_path: Option<&Path>,
        item_type: &str,
        options: &ScrapeOptions,
    ) -> Self {
        let mut ids = HashMap::new();
        if let Some(nfo) = nfo {
            merge_provider_ids(&mut ids, &nfo.provider_ids);
        }
        let mut stored = provider_ids_json_to_map(stored);
        let mut hierarchy = Self::take_hierarchy(&mut stored, item_type);
        let replace_stored = options.force_title_search
            || compare_identity(&stored, &ids) == IdentityMatch::Conflict;
        if replace_stored {
            hierarchy.clear();
        } else {
            merge_provider_ids(&mut ids, &stored);
        }
        let mut identity = Self {
            ids,
            hierarchy,
            replace_stored,
        };
        if options.read_local_metadata
            && !options.replace_metadata
            && !replace_stored
            && !identity.is_anchored()
            && let Some(path) = media_path
        {
            let tags = extract_provider_ids_from_path(path, item_type);
            merge_provider_ids(&mut identity.ids, &tags);
        }
        identity
    }

    pub(super) fn is_anchored(&self) -> bool {
        !self.hierarchy.is_empty()
            || TRUSTED_PROVIDERS
                .iter()
                .any(|key| self.ids.contains_key(*key))
    }

    pub(super) fn replaces_bindings(&self) -> bool {
        // Promoting even a secondary ID must replace its old normalized
        // binding. An enrichment-only write would reject it as a conflict.
        self.replace_stored || self.hierarchy.keys().any(|key| self.ids.contains_key(*key))
    }

    // Series IDs come exclusively from the accepted identity. Only child
    // items may query a different entity (their parent series) for a key.
    pub(super) async fn lookup_key(
        &self,
        series: &SeriesLookup<'_>,
        media_type: MediaType,
        provider: &'static str,
    ) -> anyhow::Result<Option<ProviderLookup>> {
        if let Some(key) = self.hierarchy.get(provider) {
            return Ok(Some(ProviderLookup::Hierarchy {
                provider,
                key: key.clone(),
            }));
        }
        let child = matches!(media_type, MediaType::Season | MediaType::Episode);
        if let Some(id) = self.ids.get(provider)
            && !id.contains(':')
            && (provider != "Tmdb" || !child)
        {
            return Ok(Some(ProviderLookup::ById(id.clone())));
        }
        // An explicit selection must not be redirected by an old parent.
        if self.hierarchy.is_empty() && child {
            let id = series.key(media_type, provider).await?;
            return Ok(id
                .and_then(|id| HierarchyLookup::parse(&id, media_type))
                .map(|key| ProviderLookup::Hierarchy { provider, key }));
        }
        Ok(None)
    }

    pub(super) fn accept(&mut self, lookup: &ProviderLookup, result: &MetadataResult) -> bool {
        if let ProviderLookup::Hierarchy { provider, key } = lookup
            && (self
                .hierarchy
                .get(provider)
                .is_some_and(|expected| expected != key)
                || !key.verifies(provider, result))
        {
            return false;
        }
        let detail = compare_identity(&self.ids, &result.provider_ids);
        if detail == IdentityMatch::Conflict {
            return false;
        }
        if let ProviderLookup::Search { evidence, .. } = lookup
            && !self.verifies_search(evidence, &result.provider_ids, detail)
        {
            return false;
        }
        merge_provider_ids(&mut self.ids, &result.provider_ids);
        true
    }

    fn verifies_search(
        &self,
        evidence: &HashMap<String, String>,
        returned_ids: &HashMap<String, String>,
        detail: IdentityMatch,
    ) -> bool {
        let search = compare_identity(&self.ids, evidence);
        if search == IdentityMatch::Conflict
            || compare_identity(evidence, returned_ids) == IdentityMatch::Conflict
        {
            return false;
        }
        !self.is_anchored()
            || search == IdentityMatch::Corroborated
            || detail == IdentityMatch::Corroborated
            || self.is_disjoint_bangumi_family(evidence, returned_ids)
    }

    fn is_disjoint_bangumi_family(
        &self,
        evidence: &HashMap<String, String>,
        returned_ids: &HashMap<String, String>,
    ) -> bool {
        let known_western = has_western_trusted_id(&self.ids)
            || self
                .hierarchy
                .keys()
                .any(|key| matches!(*key, "Tmdb" | "Tvdb"));
        let known_bangumi = has_bangumi_id(&self.ids) || self.hierarchy.contains_key("Bangumi");
        let incoming_western =
            has_western_trusted_id(evidence) || has_western_trusted_id(returned_ids);
        let incoming_bangumi = has_bangumi_id(evidence) || has_bangumi_id(returned_ids);

        (known_bangumi && !known_western && incoming_western && !incoming_bangumi)
            || (known_western && !known_bangumi && incoming_bangumi && !incoming_western)
    }
}

fn has_western_trusted_id(ids: &HashMap<String, String>) -> bool {
    ["Tmdb", "Tvdb", "Imdb"]
        .iter()
        .any(|key| ids.get(*key).is_some_and(|val| !val.trim().is_empty()))
}

fn has_bangumi_id(ids: &HashMap<String, String>) -> bool {
    ids.get("Bangumi").is_some_and(|val| !val.trim().is_empty())
}

pub(super) enum ProviderLookup {
    ById(String),
    Hierarchy {
        provider: &'static str,
        key: HierarchyLookup,
    },
    Search {
        external_id: String,
        evidence: HashMap<String, String>,
    },
}

impl ProviderLookup {
    pub(super) fn external_id(&self) -> &str {
        match self {
            Self::ById(id) => id,
            Self::Hierarchy { key, .. } => &key.external_id,
            Self::Search { external_id, .. } => external_id,
        }
    }
}

pub(super) fn metadata_provider_key(source: &str) -> Option<&'static str> {
    match source {
        "TheMovieDb" => Some("Tmdb"),
        "TheTvDb" => Some("Tvdb"),
        "Bangumi" => Some("Bangumi"),
        _ => None,
    }
}

fn best_search_hit(
    query: &MetadataSearchQuery,
    results: Vec<MetadataSearchResult>,
) -> Option<MetadataSearchResult> {
    let mut best = None;
    let mut best_score = MIN_AUTO_MATCH_SCORE - 1;
    for hit in results {
        if hit.external_id.trim().is_empty() {
            continue;
        }
        let score = match compare_identity(&query.provider_ids, &hit.provider_ids) {
            IdentityMatch::Conflict => continue,
            // An explicit external ID crosswalk can return a localized title.
            IdentityMatch::Corroborated => return Some(hit),
            IdentityMatch::Unrelated => score_search_result(query, &hit),
        };
        if score > best_score {
            best_score = score;
            best = Some(hit);
        }
    }
    best
}

pub(super) async fn search_candidates(
    provider: &dyn MetadataProvider,
    mut query: MetadataSearchQuery,
) -> AppResult<Option<MetadataSearchResult>> {
    let year = query.year;
    let mut names = title_search_candidates(&query.name);
    if names.is_empty() && !query.provider_ids.is_empty() {
        names.push(String::new());
    }
    for filter in std::iter::once(year).chain(year.map(|_| None)) {
        for name in &names {
            query.name.clone_from(name);
            query.year = filter;
            let results = match provider.search(&query).await {
                Ok(results) => results,
                Err(AppError::NotFound(_)) => continue,
                Err(error) => return Err(error),
            };
            // Dropping the upstream filter must not drop local year evidence.
            query.year = year;
            if let Some(hit) = best_search_hit(&query, results) {
                return Ok(Some(hit));
            }
        }
    }
    Ok(None)
}

impl ScrapeSession<'_> {
    async fn reuse_by_ids(
        &mut self,
        ids: &HashMap<String, String>,
    ) -> anyhow::Result<Option<ScrapeOutcome>> {
        for provider in TRUSTED_PROVIDERS {
            let Some(id) = ids.get(provider) else {
                continue;
            };
            let provider = provider.to_ascii_lowercase();
            let id = id.to_ascii_lowercase();
            if self.provider_guard.is_none() {
                let key = format!(
                    "provider:{}:{}:{provider}:{id}",
                    self.row.library_id, self.item_type
                );
                self.provider_guard = Some(GLOBAL_SCRAPE_SINGLE_FLIGHT.lock(&key).await);
            }
            let Some(target) = find_canonical_entity_row_by_provider(
                self.pool,
                self.row.library_id,
                self.item_type,
                &provider,
                &id,
            )
            .await?
            else {
                continue;
            };
            if let Some(outcome) = self
                .reuse_target(&target, ids, None, &format!("{provider}:{id}"))
                .await?
            {
                return Ok(Some(outcome));
            }
        }
        Ok(None)
    }

    pub(super) async fn reuse_local(
        &mut self,
        identity: &IdentityResolution,
    ) -> anyhow::Result<Option<ScrapeOutcome>> {
        if !self.allow_dedup_reuse {
            return Ok(None);
        }
        if !identity.replace_stored
            && entity_metadata_is_complete(
                self.row,
                self.options,
                self.has_image_providers,
                self.tvdb_available,
            )
        {
            if !self.local_image_paths.is_empty() {
                self.load_local_artwork(self.item_id).await?;
            }
            info!(
                item_id = self.item_id,
                "Attached canonical entity is already complete"
            );
            return Ok(Some(ScrapeOutcome::ReusedExisting));
        }
        if identity.is_anchored() {
            return self.reuse_by_ids(&identity.ids).await;
        }
        let (MediaType::Episode, Some(series), Some(season), Some(episode)) = (
            self.media_type,
            self.row.series_id,
            self.row.parent_index_number,
            self.row.index_number,
        ) else {
            return Ok(None);
        };
        let key = format!(
            "provider:{}:Episode:hierarchy:{series}:s{season}:e{episode}",
            self.row.library_id
        );
        self.provider_guard = Some(GLOBAL_SCRAPE_SINGLE_FLIGHT.lock(&key).await);
        let Some(target) = find_scraped_episode_by_hierarchy(
            self.pool,
            self.row.library_id,
            series,
            season,
            episode,
        )
        .await?
        else {
            return Ok(None);
        };
        self.reuse_target(
            &target,
            &provider_ids_json_to_map(&target.provider_ids),
            Some((series, season, episode)),
            "episode hierarchy coordinates",
        )
        .await
    }

    async fn reuse_target(
        &mut self,
        target_row: &MediaItemRow,
        incoming_provider_ids: &HashMap<String, String>,
        expected_episode_coords: Option<(i64, i32, i32)>,
        reason: &str,
    ) -> anyhow::Result<Option<ScrapeOutcome>> {
        let pool = self.pool;
        let item_id = self.item_id;
        let name = self.name;
        if target_row.entity_id == self.row.entity_id {
            return Ok(None);
        }
        if has_conflicting_provider_id(&target_row.provider_ids, incoming_provider_ids) {
            return Ok(None);
        }
        if !entity_metadata_is_complete(
            target_row,
            self.options,
            self.has_image_providers,
            self.tvdb_available,
        ) {
            return Ok(None);
        }
        let incoming_json = serde_json::Value::Object(
            incoming_provider_ids
                .iter()
                .map(|(k, v)| (k.clone(), serde_json::Value::String(v.clone())))
                .collect(),
        );
        let bound_id = match attach_version_to_existing_entity(
            pool,
            item_id,
            target_row.entity_id,
            &incoming_json,
            expected_episode_coords,
        )
        .await?
        {
            AttachCanonicalOutcome::Attached(bound_id) => bound_id,
            AttachCanonicalOutcome::TargetChanged => {
                debug!(
                    item_id = %item_id,
                    target_entity_id = %target_row.entity_id,
                    name = %name,
                    reason = %reason,
                    "Canonical reuse target changed or conflicted during attach; proceeding with normal scrape"
                );
                return Ok(None);
            }
        };
        self.item_id = bound_id;
        if target_row.is_locked() {
            info!(
                item_id = %bound_id,
                target_entity_id = %target_row.entity_id,
                name = %name,
                reason = %reason,
                "Attached to locked canonical entity"
            );
            return Ok(Some(ScrapeOutcome::SkippedLocked));
        }
        if !self.local_image_paths.is_empty() && !row_has_locked_field(target_row, "Images") {
            self.load_local_artwork(bound_id).await?;
        }
        info!(
            item_id = %bound_id,
            target_entity_id = %target_row.entity_id,
            name = %name,
            reason = %reason,
            "Reused existing canonical entity (skipped redundant remote scrape)"
        );
        Ok(Some(ScrapeOutcome::ReusedExisting))
    }

    pub(super) async fn provider_lookup(
        &self,
        series: &SeriesLookup<'_>,
        source: &ScrapeSource<'_>,
        identity: &IdentityResolution,
        search_name: &str,
        search_year: Option<i32>,
        last_error: &mut Option<String>,
    ) -> anyhow::Result<Option<ProviderLookup>> {
        let key = metadata_provider_key(source.name);
        if let Some(provider) = key
            && let Some(lookup) = identity
                .lookup_key(series, self.media_type, provider)
                .await?
        {
            return Ok(Some(lookup));
        }
        if key.is_some() && matches!(self.media_type, MediaType::Season | MediaType::Episode) {
            return Ok(None);
        }
        let query = MetadataSearchQuery {
            name: search_name.to_string(),
            year: search_year,
            media_type: Some(self.media_type),
            provider_ids: identity.ids.clone(),
            language: Some(self.lang.to_string()),
            include_adult: self.options.enable_adult_metadata,
        };
        let first = match search_candidates(source.provider, query).await {
            Ok(Some(hit)) => hit,
            Ok(None) => return Ok(None),
            Err(error) => {
                let error = sanitize_scrape_error(&error.to_string());
                warn!("{} search failed for '{}': {error}", source.name, self.name);
                *last_error = Some(format!("{} search failed: {error}", source.name));
                return Ok(None);
            }
        };
        let mut evidence = HashMap::new();
        merge_provider_ids(&mut evidence, &first.provider_ids);
        if let Some(key) = key {
            evidence.insert(key.to_string(), first.external_id.clone());
        }
        Ok(Some(ProviderLookup::Search {
            external_id: first.external_id,
            evidence,
        }))
    }

    async fn fetch_detail(
        &self,
        source: &ScrapeSource<'_>,
        id: &str,
        last_error: &mut Option<String>,
    ) -> Option<MetadataResult> {
        match source
            .provider
            .get_metadata(id, self.media_type, Some(self.lang))
            .await
        {
            Ok(detail) => Some(detail),
            Err(AppError::NotFound(message)) => {
                debug!("{} has no metadata for {id}: {message}", source.name);
                None
            }
            Err(error) => {
                let error = sanitize_scrape_error(&error.to_string());
                warn!("{} get_metadata failed for {id}: {error}", source.name);
                *last_error = Some(format!("{} get_metadata failed: {error}", source.name));
                None
            }
        }
    }

    pub(super) async fn resolve_providers(
        &mut self,
        sources: &[&ScrapeSource<'_>],
        year: Option<i32>,
        identity: &mut IdentityResolution,
        results: &mut Vec<(u32, MetadataResult)>,
        image_providers: &[&ScrapeSource<'_>],
    ) -> anyhow::Result<Option<ScrapeOutcome>> {
        if self.options.force_title_search {
            emby_db::repo::items::reset_provider_identity_for_version(self.pool, self.item_id)
                .await?;
        }
        let (fallback_name, fallback_year) =
            metadata_search_query_hint(self.name, year, self.media_path);
        let nfo = results.first().map(|(_, result)| result);
        let search_name = nfo
            .and_then(|result| result.title.as_ref())
            .filter(|title| !title.trim().is_empty())
            .cloned()
            .unwrap_or(fallback_name);
        let search_year = nfo.and_then(|result| result.year).or(fallback_year);
        let mut last_error = None;
        let series = SeriesLookup::new(self.pool, self.item_id);
        let mut attempted_metadata_provider = false;
        for (index, source) in sources.iter().enumerate() {
            if !source.provider.supports(self.media_type)
                || matches!(source.name, "FanArt" | "Fanart" | "fanart.tv")
            {
                continue;
            }
            attempted_metadata_provider = true;
            let Some(lookup) = self
                .provider_lookup(
                    &series,
                    source,
                    identity,
                    &search_name,
                    search_year,
                    &mut last_error,
                )
                .await?
            else {
                continue;
            };

            // A search hit cannot bypass corroboration by attaching an existing
            // entity before its detail response has been checked.
            if self.allow_dedup_reuse
                && !identity.is_anchored()
                && let ProviderLookup::Search { evidence, .. } = &lookup
                && let Some(outcome) = self.reuse_by_ids(evidence).await?
            {
                return Ok(Some(outcome));
            }

            let Some(detail) = self
                .fetch_detail(source, lookup.external_id(), &mut last_error)
                .await
            else {
                continue;
            };
            if !identity.accept(&lookup, &detail) {
                warn!(
                    provider = source.name,
                    id = lookup.external_id(),
                    item_id = self.item_id,
                    "Ignoring unverified or conflicting provider identity"
                );
                continue;
            }
            let priority = metadata_result_priority(self.options, index, source.priority);
            results.push((priority, detail));
        }
        if results.is_empty() {
            if !attempted_metadata_provider
                && last_error.is_none()
                && !identity.replace_stored
                && !self.options.force_title_search
                && image_providers
                    .iter()
                    .any(|s| s.provider.posterizarr().is_some())
            {
                return self.images_only(image_providers).await.map(Some);
            }
            return self.no_metadata(last_error).await.map(Some);
        }
        Ok(None)
    }
}

fn metadata_search_query_hint(
    name: &str,
    year: Option<i32>,
    media_path: Option<&Path>,
) -> (String, Option<i32>) {
    let (name_title, name_year) = clean_title_and_year(name);
    let (path_title, path_year) = media_path
        .and_then(|p| p.file_stem())
        .and_then(|s| s.to_str())
        .map(clean_title_and_year)
        .unwrap_or_else(|| (String::new(), None));

    let title = if !name_title.is_empty() {
        name_title
    } else if !path_title.is_empty() {
        path_title
    } else {
        name.trim().to_string()
    };
    (title, year.or(name_year).or(path_year))
}

pub(super) fn clean_title_and_year(raw: &str) -> (String, Option<i32>) {
    let stripped = strip_provider_id_tags(raw);
    let trimmed = stripped.trim();
    if trimmed.is_empty() {
        return (String::new(), None);
    }

    let mut cut_at = trimmed.len();
    let mut parsed_year = None;
    if let Some((start, _, year)) = last_year_marker(trimmed)
        && start > 0
    {
        cut_at = start;
        parsed_year = Some(year);
    }
    if let Some(episode_at) = episode_marker_start(&trimmed[..cut_at]) {
        cut_at = cut_at.min(episode_at);
    }

    let cleaned = clean_release_title(&trimmed[..cut_at]);
    let title = cleaned.trim_matches(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '.' | '_' | '-' | '(' | ')' | '[' | ']' | '{' | '}' | '：' | ':'
            )
    });
    (title.to_owned(), parsed_year)
}

fn last_year_marker(value: &str) -> Option<(usize, usize, i32)> {
    let bytes = value.as_bytes();
    let mut found = None;
    for start in 0..bytes.len().saturating_sub(3) {
        if !bytes[start..start + 4]
            .iter()
            .all(|byte| byte.is_ascii_digit())
        {
            continue;
        }
        let year_text = &value[start..start + 4];
        let Ok(year) = year_text.parse::<i32>() else {
            continue;
        };
        let bracketed = start > 0 && matches!(bytes[start - 1], b'(' | b'[' | b'{');
        if !(is_release_year(year) || bracketed && (1900..=2099).contains(&year)) {
            continue;
        }
        let end = start + 4;
        if is_year_boundary(bytes.get(start.wrapping_sub(1)).copied(), start == 0)
            && is_year_boundary(bytes.get(end).copied(), end >= bytes.len())
        {
            found = Some((start, end, year));
        }
    }
    found
}

fn is_year_boundary(byte: Option<u8>, is_edge: bool) -> bool {
    if is_edge {
        return true;
    }
    matches!(
        byte,
        Some(b' ' | b'\t' | b'.' | b'_' | b'-' | b'(' | b')' | b'[' | b']' | b'{' | b'}')
    )
}

fn episode_marker_start(value: &str) -> Option<usize> {
    let bytes = value.as_bytes();
    for start in 0..bytes.len().saturating_sub(4) {
        let marker = &bytes[start..start + 5];
        let looks_like_marker = matches!(marker[0], b's' | b'S')
            && marker[1].is_ascii_digit()
            && marker[2].is_ascii_digit()
            && matches!(marker[3], b'e' | b'E')
            && marker[4].is_ascii_digit();
        if !looks_like_marker {
            continue;
        }
        let before_ok = start == 0
            || matches!(
                bytes.get(start - 1).copied(),
                Some(b' ' | b'.' | b'_' | b'-' | b'(' | b'[')
            );
        if before_ok {
            return Some(start);
        }
    }
    x_episode_marker(value).map(|(range, _, _)| range.start)
}
