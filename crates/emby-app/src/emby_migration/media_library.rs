use super::*;
use crate::library_helpers::validate_library_paths;

async fn fail_library_early(
    state: &AppState,
    job_id: Uuid,
    source_library: &SourceLibrary,
    progress_message: String,
    db_reason: &str,
    detail_error: impl ToString,
    reporter: &mut ProgressReporter<'_>,
) {
    reporter
        .progress
        .record_library_failure("library", source_library, detail_error);
    reporter.progress.summary.libraries.failed += 1;
    reporter.progress.processed += 1;
    reporter.progress.set_message(progress_message);
    if let Err(record_error) =
        import_jobs::mark_library_failed(&state.db, job_id, &source_library.id, db_reason).await
    {
        tracing::warn!(%job_id, library = %source_library.name, %record_error, "Cannot record failed Emby import library status");
    }
    reporter.report_progress(true).await;
}

struct MediaItemInfo {
    name: String,
    item_type: String,
    path: Option<String>,
}

impl MediaItemInfo {
    fn new(item: &Value, mappings: &[PathMapping]) -> Self {
        Self {
            name: string_field(item, "Name").unwrap_or_else(|| "未命名媒体".into()),
            item_type: string_field(item, "Type").unwrap_or_else(|| "Video".into()),
            path: string_field(item, "Path").map(|path| remap_path(&path, mappings)),
        }
    }
}

struct MediaTarget<'a> {
    state: &'a AppState,
    library_id: i64,
    source_server_id: &'a str,
    mappings: &'a [PathMapping],
    allowed_roots: Vec<std::path::PathBuf>,
    presence_cache: DirectoryPresenceCache,
    context: LibraryImportContext,
    _guard: emby_core::state::LibraryImportGuard,
}

#[derive(Default)]
struct PageTargets {
    existing_by_path: HashMap<String, ExistingPhysicalTarget>,
    locked_hierarchy: HashMap<i64, i64>,
}

impl MediaTarget<'_> {
    async fn page_targets(
        &self,
        page: &PrefetchedSourcePage,
        hierarchy: bool,
    ) -> AppResult<PageTargets> {
        let db = &self.state.db;
        if hierarchy {
            // Resolve locks for all materialized folders, regardless of how
            // the episode found its parents on this run.
            let ids: Vec<_> = page
                .items
                .iter()
                .filter_map(|item| hierarchy_target(item, &self.context))
                .collect();
            return Ok(PageTargets {
                locked_hierarchy: items::locked_hierarchy_targets(db, &ids).await?,
                ..Default::default()
            });
        }
        let paths: Vec<_> = page
            .items
            .iter()
            .filter_map(|item| string_field(item, "Path"))
            .map(|path| remap_path(&path, self.mappings))
            .collect();
        let rows = items::get_scanner_items_by_paths(db, self.library_id, &paths).await?;
        let existing_by_path = rows
            .into_iter()
            .map(|row| {
                let existing = ExistingPhysicalTarget {
                    id: row.id,
                    item_type: row.r#type,
                    series_id: row.series_id,
                    season_id: row.season_id,
                };
                (row.path, existing)
            })
            .collect();
        Ok(PageTargets {
            existing_by_path,
            ..Default::default()
        })
    }

    async fn import_item(
        &mut self,
        item: &Value,
        info: &MediaItemInfo,
        hierarchy: bool,
        targets: &mut PageTargets,
        people: &PersonImportCache,
        pending: &mut PendingHierarchy,
    ) -> AppResult<Option<items::MigrationWrite>> {
        let target = if hierarchy {
            let Some(id) = hierarchy_target(item, &self.context) else {
                return Ok(None);
            };
            // Keep the mapping for later collection and user imports without
            // updating a locked sibling as if it were a direct match.
            if let Some(&entity_id) = targets.locked_hierarchy.get(&id) {
                return Ok(Some(items::MigrationWrite::preserved(id, entity_id)));
            }
            MetadataTarget {
                id,
                hierarchy,
                season_number: None,
            }
        } else {
            let Some(path) = info.path.as_deref() else {
                return Ok(None);
            };
            let Some(existing) = targets.existing_by_path.get(path) else {
                return self
                    .import_new(item, path, &mut targets.existing_by_path, people, pending)
                    .await;
            };
            let season_number = if existing.item_type == "Episode" {
                record_episode_hierarchy_context(
                    &self.state.db,
                    self.library_id,
                    self.source_server_id,
                    item,
                    existing,
                    &mut self.context,
                )
                .await?
            } else {
                None
            };
            MetadataTarget {
                id: existing.id,
                hierarchy,
                season_number,
            }
        };
        import_source_item(
            self.state,
            item,
            target,
            self.mappings,
            self.source_server_id,
            people,
        )
        .await
        .map(Some)
    }

    async fn import_new(
        &mut self,
        item: &Value,
        path: &str,
        existing_by_path: &mut HashMap<String, ExistingPhysicalTarget>,
        people: &PersonImportCache,
        pending: &mut PendingHierarchy,
    ) -> AppResult<Option<items::MigrationWrite>> {
        if !self
            .presence_cache
            .file_exists(Path::new(path), &self.allowed_roots)
            .await
        {
            return Ok(None);
        }
        let (target, write) = import_new_physical_item(
            self.state,
            self.library_id,
            item,
            path,
            &self.allowed_roots,
            self.mappings,
            self.source_server_id,
            people,
            &mut self.context,
            pending,
        )
        .await?;
        existing_by_path.insert(path.to_owned(), target);
        Ok(Some(write))
    }
}

async fn resolve_media_target_paths(
    state: &AppState,
    source_library: &SourceLibrary,
    mappings: &[PathMapping],
    job_id: Uuid,
    reporter: &mut ProgressReporter<'_>,
) -> Option<Vec<String>> {
    let target_paths: Vec<String> = source_library
        .locations
        .iter()
        .map(|path| remap_path(path, mappings))
        .collect();
    if target_paths.is_empty() {
        tracing::warn!(
            library = %source_library.name,
            "Emby import skipped source library without a media path"
        );
        let reason = "源媒体库未配置路径";
        fail_library_early(
            state,
            job_id,
            source_library,
            format!("跳过媒体库 {}：{reason}", source_library.name),
            reason,
            reason,
            reporter,
        )
        .await;
        return None;
    }
    if let Err(error) = validate_library_paths(&target_paths).await {
        tracing::warn!(
            library = %sanitized_display(&source_library.name, MAX_LABEL_CHARS),
            error = %sanitized_display(&error.to_string(), MAX_DETAIL_CHARS),
            "Emby import target path validation failed"
        );
        fail_library_early(
            state,
            job_id,
            source_library,
            format!("跳过媒体库 {}：{}", source_library.name, error),
            "Linlang 目标路径无效或不可访问",
            error,
            reporter,
        )
        .await;
        return None;
    }
    Some(target_paths)
}

async fn prepare_media_target<'a>(
    state: &'a AppState,
    source_library: &SourceLibrary,
    source_server_id: &'a str,
    mappings: &'a [PathMapping],
    job_id: Uuid,
    source_library_targets: &mut HashMap<String, i64>,
    reporter: &mut ProgressReporter<'_>,
) -> Option<MediaTarget<'a>> {
    if let Err(error) =
        import_jobs::mark_library_running(&state.db, job_id, &source_library.id).await
    {
        tracing::error!(%job_id, library = %source_library.name, %error, "Cannot mark Emby import library as running");
    }
    reporter.progress.enter_phase(
        "library",
        Some(&source_library.name),
        Some("Library"),
        format!("正在准备媒体库：{}", source_library.name),
    );
    reporter.report_progress(true).await;

    let target_paths =
        resolve_media_target_paths(state, source_library, mappings, job_id, reporter).await?;

    let final_options = imported_library_options(source_library, &target_paths, source_server_id);
    let (library_id, guard) = match upsert_imported_library(
        state,
        source_library,
        &target_paths,
        &final_options,
        source_server_id,
    )
    .await
    {
        Ok(id) => id,
        Err(error) => {
            tracing::warn!(library = %source_library.name, %error, "Emby import could not create target library");
            fail_library_early(
                state,
                job_id,
                source_library,
                format!("媒体库 {} 创建失败：{}", source_library.name, error),
                "无法创建或更新媒体库",
                error,
                reporter,
            )
            .await;
            return None;
        }
    };
    register_source_library_target(source_library_targets, &source_library.id, library_id);
    register_source_library_target(source_library_targets, &source_library.item_id, library_id);
    if let Some(guid) = &source_library.guid {
        register_source_library_target(source_library_targets, guid, library_id);
    }

    Some(MediaTarget {
        state,
        library_id,
        source_server_id,
        mappings,
        allowed_roots: target_paths
            .into_iter()
            .map(std::path::PathBuf::from)
            .collect(),
        presence_cache: DirectoryPresenceCache::default(),
        context: LibraryImportContext::default(),
        _guard: guard,
    })
}

type ArtworkPipeline =
    BoundedStreamPipeline<(Value, i64, MediaItemInfo), (MediaItemInfo, AppResult<()>)>;

struct MediaLibraryProgress<'a> {
    library: &'a SourceLibrary,
    server_id: &'a str,
    failed: bool,
    budget: LibraryProgressBudget,
    artwork: ArtworkPipeline,
}

impl MediaLibraryProgress<'_> {
    fn record_item_failure(
        &mut self,
        progress: &mut MigrationProgress,
        stage: &str,
        item: &MediaItemInfo,
        error: &AppError,
    ) {
        self.failed = true;
        progress.failed += 1;
        tracing::warn!(
            stage,
            library = %sanitized_display(&self.library.name, MAX_LABEL_CHARS),
            item = %sanitized_display(&item.name, MAX_LABEL_CHARS),
            item_type = %sanitized_display(&item.item_type, MAX_LABEL_CHARS),
            path = %sanitized_display(item.path.as_deref().unwrap_or_default(), MAX_DETAIL_CHARS),
            error = %sanitized_display(&error.to_string(), MAX_DETAIL_CHARS),
            "Emby item import failed"
        );
        progress.record_failure_detail(
            stage,
            Some(&self.library.name),
            &item.name,
            Some(&item.item_type),
            item.path.as_deref(),
            error,
        );
    }

    fn record_artwork(
        &mut self,
        progress: &mut MigrationProgress,
        item: &MediaItemInfo,
        result: &AppResult<()>,
    ) {
        self.budget.record_item_processed(progress);
        if let Err(error) = result {
            self.record_item_failure(progress, "artwork", item, error);
        }
    }

    fn collect_artwork(&mut self, progress: &mut MigrationProgress) {
        while let Some((item, result)) = self.artwork.try_recv() {
            self.record_artwork(progress, &item, &result);
        }
    }

    async fn drain_artwork(
        &mut self,
        cancel_rx: &mut ImportCancellation,
        reporter: &mut ProgressReporter<'_>,
    ) {
        self.artwork.close_inputs();
        while let Some(Some((item, result))) = until_cancelled(cancel_rx, self.artwork.recv()).await
        {
            self.record_artwork(&mut reporter.progress, &item, &result);
            let done = self.budget.processed_items();
            let total = self.budget.budgeted_items();
            let name = &item.name;
            let msg = match &result {
                Err(error) => format!(
                    "图片导入失败 {name}（{} / {total}）：{error}",
                    done.min(total)
                ),
                Ok(()) => format_artwork_progress(name, done, total),
            };
            reporter
                .progress
                .enter_phase("artwork", Some(name), Some("Image"), msg);
            reporter.report_progress(false).await;
        }
    }

    async fn next_page(
        &mut self,
        pages: &mut tokio::sync::mpsc::Receiver<Result<PrefetchedSourcePage, String>>,
        cancel_rx: &mut ImportCancellation,
        reporter: &mut ProgressReporter<'_>,
    ) -> Option<PrefetchedSourcePage> {
        match until_cancelled(cancel_rx, pages.recv()).await?? {
            Ok(page) => Some(page),
            Err(message) => {
                self.failed = true;
                reporter
                    .progress
                    .record_library_failure("library", self.library, &message);
                reporter.progress.enter_phase(
                    "library",
                    Some(&self.library.name),
                    Some("Library"),
                    message,
                );
                reporter.report_progress(true).await;
                None
            }
        }
    }

    async fn prefetch_hierarchy(
        &mut self,
        source: &SourceEmby,
        context: &mut LibraryImportContext,
        cancel_rx: &mut ImportCancellation,
        reporter: &mut ProgressReporter<'_>,
    ) {
        let mut pages = spawn_source_page_stream(
            source.clone(),
            self.library.item_id.clone(),
            self.library.name.clone(),
            "Series,Season",
            cancel_rx.clone(),
        );
        while let Some(page) = self.next_page(&mut pages, cancel_rx, reporter).await {
            for item in page.items {
                context.record_prefetched_hierarchy_item(item);
            }
        }
    }

    async fn prepare_page_people(
        &mut self,
        source: &SourceEmby,
        page: &PrefetchedSourcePage,
        eligible: impl Fn(&Value) -> bool,
        people: &mut PersonImportCache,
        cancel_rx: &mut ImportCancellation,
        reporter: &mut ProgressReporter<'_>,
    ) {
        let start = page.start;
        let pass_total = page.pass_total();
        let items: Vec<_> = page.items.iter().filter(|item| eligible(item)).collect();
        for (batch_index, source_items) in items.chunks(PERSON_ITEM_BATCH_SIZE).enumerate() {
            if is_cancelled(cancel_rx) {
                return;
            }
            self.collect_artwork(&mut reporter.progress);
            let missing = uncached_people(source_items.iter().copied(), people);
            if missing.is_empty() {
                continue;
            }
            let global_before = start.saturating_add(batch_index * PERSON_ITEM_BATCH_SIZE);
            reporter.progress.enter_phase(
                "people",
                Some(&self.library.name),
                Some("Library"),
                format_people_progress(&self.library.name, global_before, pass_total),
            );
            reporter.report_progress(true).await;
            let prepare = prepare_people(reporter.state, source, missing, self.server_id, people);
            let Some(people_result) = until_cancelled(cancel_rx, prepare).await else {
                return;
            };
            if let Err(error) = people_result {
                reporter
                    .progress
                    .record_library_failure("people", self.library, &error);
                self.failed = true;
                reporter.progress.set_message(format!(
                    "媒体库 {} 的人物资料批量导入失败：{}",
                    self.library.name, error
                ));
                tracing::warn!(
                    library = %self.library.name,
                    start_index = start,
                    %error,
                    "Emby import could not prepare people for a source page"
                );
            } else {
                let global_after = start
                    .saturating_add(((batch_index + 1) * PERSON_ITEM_BATCH_SIZE).min(items.len()));
                reporter.progress.set_message(format_people_progress(
                    &self.library.name,
                    global_after,
                    pass_total,
                ));
            }
            reporter.report_progress(true).await;
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn import_media_page_item(
    target: &mut MediaTarget<'_>,
    progress: &mut MediaLibraryProgress<'_>,
    import_cache: &mut MigrationImportCache,
    targets: &mut PageTargets,
    source_item: Value,
    hierarchy: bool,
    global_index: usize,
    pass_total: usize,
    cancel_rx: &mut ImportCancellation,
    reporter: &mut ProgressReporter<'_>,
) -> bool {
    progress.collect_artwork(&mut reporter.progress);
    let info = MediaItemInfo::new(&source_item, target.mappings);
    let name = &info.name;
    reporter.progress.enter_phase(
        "metadata",
        Some(name),
        Some(&info.item_type),
        format!(
            "正在导入：{name}（{} / {pass_total}）",
            global_index.min(pass_total)
        ),
    );

    // A forced stop can drop the future between a committed item write and
    // its return, so mark the target before the first possible write.
    reporter.dirty_libraries.insert(target.library_id);
    let import_outcome = target
        .import_item(
            &source_item,
            &info,
            hierarchy,
            targets,
            &import_cache.people,
            &mut reporter.pending_hierarchy,
        )
        .await;
    match import_outcome {
        Ok(Some(write)) => {
            if let Some(source_id) = string_field(&source_item, "Id") {
                import_cache
                    .source_item_targets
                    .insert(source_id, write.version_id);
            }
            reporter.progress.imported += 1;
            reporter.progress.set_message(format!(
                "已导入：{name}（{} / {pass_total}）",
                global_index.min(pass_total)
            ));
            if write.preserved_locked_target || image_descriptors(&source_item).is_empty() {
                progress
                    .budget
                    .record_item_processed(&mut reporter.progress);
            } else {
                let send = progress.artwork.send((source_item, write.entity_id, info));
                if until_cancelled(cancel_rx, send).await.is_none() {
                    return false;
                }
            }
        }
        Ok(None) => {
            reporter.progress.skipped += 1;
            progress
                .budget
                .record_item_processed(&mut reporter.progress);
            reporter
                .progress
                .set_message(format!("未找到对应的本地媒体文件，已跳过：{name}"));
        }
        Err(error) => {
            progress.record_item_failure(&mut reporter.progress, "metadata", &info, &error);
            reporter
                .progress
                .set_message(format!("导入失败 {name}：{error}"));
            progress
                .budget
                .record_item_processed(&mut reporter.progress);
            reporter.pending_hierarchy.cleanup(&target.state.db).await;
        }
    }
    reporter.report_progress(false).await;
    true
}

#[allow(clippy::too_many_arguments)]
async fn import_media_page(
    source: &SourceEmby,
    target: &mut MediaTarget<'_>,
    progress: &mut MediaLibraryProgress<'_>,
    import_cache: &mut MigrationImportCache,
    page: PrefetchedSourcePage,
    hierarchy: bool,
    cancel_rx: &mut ImportCancellation,
    reporter: &mut ProgressReporter<'_>,
) -> bool {
    let start = page.start;
    let page_len = page.items.len();
    let pass_total = page.pass_total();
    let page_started_at = Instant::now();
    let mut targets = match target.page_targets(&page, hierarchy).await {
        Ok(targets) => targets,
        Err(error) => {
            progress.failed = true;
            reporter
                .progress
                .record_library_failure("library", progress.library, &error);
            reporter.progress.enter_phase(
                "library",
                Some(&progress.library.name),
                Some("Library"),
                format!("批量查询媒体目标失败：{error}"),
            );
            reporter.report_progress(true).await;
            return false;
        }
    };
    // Only folders receiving metadata need cast lookups. Keep the full page
    // for progress accounting and source-to-target mappings.
    progress
        .prepare_page_people(
            source,
            &page,
            |item| {
                !hierarchy
                    || hierarchy_target(item, &target.context)
                        .is_some_and(|id| !targets.locked_hierarchy.contains_key(&id))
            },
            &mut import_cache.people,
            cancel_rx,
            reporter,
        )
        .await;
    for (offset, item) in page.items.into_iter().enumerate() {
        if is_cancelled(cancel_rx)
            || !import_media_page_item(
                target,
                progress,
                import_cache,
                &mut targets,
                item,
                hierarchy,
                start.saturating_add(offset + 1),
                pass_total,
                cancel_rx,
                reporter,
            )
            .await
        {
            return false;
        }
    }
    tracing::info!(
        library = %progress.library.name,
        hierarchy,
        start_index = start,
        item_count = page_len,
        elapsed_ms = page_started_at.elapsed().as_millis() as u64,
        "Emby import source page processed"
    );
    true
}

async fn finalize_hierarchy(
    source: &SourceEmby,
    target: &mut MediaTarget<'_>,
    progress: &mut MediaLibraryProgress<'_>,
    import_cache: &mut MigrationImportCache,
    cancel_rx: &mut ImportCancellation,
    reporter: &mut ProgressReporter<'_>,
) {
    let prefetched = std::mem::take(&mut target.context.prefetched_hierarchy_items);
    if prefetched.is_empty() || is_cancelled(cancel_rx) {
        return;
    }
    // The ordered values now belong to the finalization pages.
    target.context.source_series_items.clear();
    target.context.source_season_items.clear();
    target.context.source_series_season_items.clear();
    let total = prefetched.len();
    progress
        .budget
        .add_pass_estimate(&mut reporter.progress, total);
    let mut items = prefetched.into_iter();
    for start in (0..total).step_by(SOURCE_PAGE_SIZE) {
        if is_cancelled(cancel_rx) {
            return;
        }
        let page = PrefetchedSourcePage {
            start,
            items: items.by_ref().take(SOURCE_PAGE_SIZE).collect(),
            expected_total: Some(total),
        };
        if !import_media_page(
            source,
            target,
            progress,
            import_cache,
            page,
            true,
            cancel_rx,
            reporter,
        )
        .await
        {
            return;
        }
    }
}

pub(super) async fn import_media_library(
    context: ImportContext<'_>,
    source_library: &SourceLibrary,
    source_library_targets: &mut HashMap<String, i64>,
    import_cache: &mut MigrationImportCache,
    cancel_rx: &mut ImportCancellation,
    reporter: &mut ProgressReporter<'_>,
) {
    let ImportContext {
        state,
        source,
        source_server_id,
        mappings,
        job_id,
    } = context;
    let Some(mut target) = prepare_media_target(
        state,
        source_library,
        source_server_id,
        mappings,
        job_id,
        source_library_targets,
        reporter,
    )
    .await
    else {
        return;
    };
    let library_id = target.library_id;
    let artwork_state = state.clone();
    let artwork_source = source.clone();
    let artwork_images = Arc::clone(&import_cache.imported_images);
    let artwork = BoundedStreamPipeline::spawn(
        IMPORT_IMAGE_CONCURRENCY,
        ARTWORK_PIPELINE_BUFFER,
        move |(source_item, entity_id, info): (Value, i64, MediaItemInfo)| {
            let state = artwork_state.clone();
            let source = artwork_source.clone();
            let imported_images = Arc::clone(&artwork_images);
            async move {
                let result = import_artwork(
                    &state,
                    &source,
                    &source_item,
                    "Entity",
                    entity_id,
                    &imported_images,
                )
                .await;
                (info, result)
            }
        },
    );

    let mut progress = MediaLibraryProgress {
        library: source_library,
        server_id: source_server_id,
        failed: false,
        budget: LibraryProgressBudget::new(),
        artwork,
    };
    let tvshows = source_library.collection_type == "tvshows";
    if tvshows {
        progress
            .prefetch_hierarchy(source, &mut target.context, cancel_rx, reporter)
            .await;
        if is_cancelled(cancel_rx) {
            progress.artwork.abort();
            return;
        }
    }

    let mut pages = spawn_source_page_stream(
        source.clone(),
        source_library.item_id.clone(),
        source_library.name.clone(),
        "Movie,Episode,Video",
        cancel_rx.clone(),
    );
    while let Some(page) = progress.next_page(&mut pages, cancel_rx, reporter).await {
        if page.start == 0 {
            let estimate = page.expected_total.unwrap_or(page.items.len());
            progress
                .budget
                .add_pass_estimate(&mut reporter.progress, estimate);
        }
        if page.items.is_empty()
            || !import_media_page(
                source,
                &mut target,
                &mut progress,
                import_cache,
                page,
                false,
                cancel_rx,
                reporter,
            )
            .await
        {
            break;
        }
    }
    drop(pages);
    if tvshows {
        finalize_hierarchy(
            source,
            &mut target,
            &mut progress,
            import_cache,
            cancel_rx,
            reporter,
        )
        .await;
    }

    progress.drain_artwork(cancel_rx, reporter).await;
    if is_cancelled(cancel_rx) {
        progress.artwork.abort();
        return;
    }
    progress.artwork.join().await;

    progress.budget.finish(&mut reporter.progress);
    finish_media_library(
        source,
        source_library,
        library_id,
        progress.failed,
        cancel_rx,
        reporter,
    )
    .await;
}

async fn finish_media_library(
    source: &SourceEmby,
    source_library: &SourceLibrary,
    library_id: i64,
    mut library_failed: bool,
    cancel_rx: &mut ImportCancellation,
    reporter: &mut ProgressReporter<'_>,
) {
    let state = reporter.state;
    if let Err(error) = items::refresh_library_item_counts(&state.db, library_id).await {
        tracing::warn!(
            library = %source_library.name,
            library_id,
            %error,
            "Emby import could not refresh library item counts"
        );
    } else {
        reporter.dirty_libraries.remove(&library_id);
    }

    let artwork = import_library_artwork(state, source, source_library, library_id);
    let Some(result) = until_cancelled(cancel_rx, artwork).await else {
        return;
    };
    if let Err(error) = result {
        reporter
            .progress
            .record_library_failure("artwork", source_library, &error);
        library_failed = true;
        reporter.progress.enter_phase(
            "artwork",
            Some(&source_library.name),
            Some("Library"),
            format!("媒体库 {} 的封面导入失败：{}", source_library.name, error),
        );
        tracing::warn!(library = %source_library.name, %error, "Emby import could not import library artwork");
        reporter.report_progress(true).await;
    }

    reporter
        .finish_library(source_library, LibraryStage::Media, library_failed)
        .await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn inaccessible_smb_library_redacts_credentials_in_failure_and_progress() {
        let library = source_library(&json!({
            "Id": "tv", "Name": "TV", "Locations": ["smb://user:pass@host/share"]
        }))
        .unwrap();
        let error = validate_library_paths(&library.locations)
            .await
            .unwrap_err();
        let mut progress = MigrationProgress::default();
        progress.record_library_failure("library", &library, &error);
        progress.set_message(format!("跳过媒体库 {}：{error}", library.name));
        for text in [&progress.message, &progress.summary.failures[0].error] {
            assert!(text.contains("smb://***@host/share"), "{text}");
            assert!(!text.contains("user:pass"));
        }
    }

    #[tokio::test]
    async fn metadata_and_collected_artwork_errors_keep_the_remapped_item_identity() {
        let library = source_library(&json!({"Id": "tv", "Name": "TV"})).unwrap();
        let mut media = MediaLibraryProgress {
            library: &library,
            server_id: "source",
            failed: false,
            budget: LibraryProgressBudget::new(),
            artwork: ArtworkPipeline::spawn(1, 1, |(_, _, info)| async move {
                (info, Err(AppError::BadGateway("corrupt image".into())))
            }),
        };
        let item = json!({
            "Type": "Episode", "Name": "Pilot token=private",
            "Path": "/source/ep.mkv?sign=signed"
        });
        let mappings = [PathMapping {
            from: "/source".into(),
            to: "/local".into(),
        }];
        let info = MediaItemInfo::new(&item, &mappings);
        let mut progress = MigrationProgress::default();
        media.record_item_failure(
            &mut progress,
            "metadata",
            &info,
            &AppError::ValidationError("invalid metadata".into()),
        );
        media.artwork.send((item, 42, info)).await;
        media.artwork.join().await;
        media.collect_artwork(&mut progress);

        assert!(media.failed);
        assert_eq!(progress.failed, 2);
        assert_eq!(progress.summary.failures.len(), 2);
        assert_eq!(progress.summary.failures[0].stage, "metadata");
        assert_eq!(progress.summary.failures[1].stage, "artwork");
        for failure in &progress.summary.failures {
            assert_eq!(failure.library_name.as_deref(), Some("TV"));
            assert_eq!(failure.item_name, "Pilot token=[REDACTED]");
            assert_eq!(failure.item_type.as_deref(), Some("Episode"));
            assert_eq!(
                failure.path.as_deref(),
                Some("/local/ep.mkv?sign=[REDACTED]")
            );
            assert!(!failure.error.is_empty());
        }
    }
}
