use super::*;

/// Persists `emby_import_jobs` progress (including structured `SummaryJson`)
/// BEFORE broadcasting the matching `EmbyMigrationProgress` WebSocket event.
struct ProgressReporter<'a> {
    state: &'a ApiState,
    job_id: Uuid,
    progress: MigrationProgress,
    completed: bool,
}

impl<'a> ProgressReporter<'a> {
    fn new(state: &'a ApiState, job_id: Uuid) -> Self {
        Self {
            state,
            job_id,
            progress: MigrationProgress {
                phase: "connect".into(),
                message: "正在读取源 Emby 配置".into(),
                ..Default::default()
            },
            completed: false,
        }
    }

    async fn emit(&mut self) {
        let summary_json =
            serde_json::to_value(&self.progress.summary).unwrap_or_else(|_| json!({}));
        let update = import_jobs::ProgressUpdate {
            phase: &self.progress.phase,
            current_name: self.progress.current_name.as_deref(),
            current_type: self.progress.current_type.as_deref(),
            processed: self.progress.processed,
            total: self.progress.total,
            imported: self.progress.imported,
            skipped: self.progress.skipped,
            failed: self.progress.failed,
            message: &self.progress.message,
            done: self.progress.done,
            error: self.progress.error.as_deref(),
            summary_json: Some(&summary_json),
        };
        if let Err(error) = import_jobs::update(&self.state.db, self.job_id, update).await {
            tracing::error!(job_id = %self.job_id, %error, "Cannot persist Emby import progress");
            if self.progress.done {
                return;
            }
        }
        let job_state = if self.progress.done {
            if self.progress.error.is_some() {
                "Failed"
            } else {
                "Completed"
            }
        } else {
            "Running"
        };
        self.state.broadcast_admin_ws(emby_core::state::WsMessage {
            message_type: "EmbyMigrationProgress".into(),
            data: json!({
                "JobId": self.job_id,
                "State": job_state,
                "Phase": self.progress.phase,
                "CurrentName": self.progress.current_name,
                "CurrentType": self.progress.current_type,
                "Processed": self.progress.processed,
                "Total": self.progress.total,
                "Imported": self.progress.imported,
                "Skipped": self.progress.skipped,
                "Failed": self.progress.failed,
                "Message": self.progress.message,
                "Done": self.progress.done,
                "Error": self.progress.error,
                "SummaryJson": summary_json,
            }),
            message_id: Uuid::new_v4().to_string(),
        });
        self.completed = self.progress.done;
    }

    async fn fail(&mut self, message: impl Into<String>) {
        self.progress.fail(message);
        self.emit().await;
    }
}

pub(super) async fn run_import_job(
    state: ApiState,
    source: SourceEmby,
    request: MigrationRequest,
    mappings: Vec<PathMapping>,
    permit: tokio::sync::OwnedSemaphorePermit,
    job_id: Uuid,
) {
    let _permit = permit;
    if let Err(error) = import_jobs::mark_running(&state.db, job_id).await {
        tracing::error!(%job_id, %error, "Cannot mark Emby import job as running");
        if let Err(record_error) =
            import_jobs::mark_failed(&state.db, job_id, "无法启动后台导入任务").await
        {
            tracing::warn!(%job_id, %record_error, "Cannot mark Emby import job as failed");
        }
        state.broadcast_admin_ws(emby_core::state::WsMessage {
            message_type: "EmbyMigrationProgress".into(),
            data: json!({
                "JobId": job_id,
                "State": "Failed",
                "Done": true,
                "Error": "无法启动后台导入任务",
            }),
            message_id: Uuid::new_v4().to_string(),
        });
        return;
    }
    state.broadcast_admin_ws(emby_core::state::WsMessage {
        message_type: "EmbyMigrationProgress".into(),
        data: json!({
            "JobId": job_id,
            "State": "Running",
            "Done": false,
        }),
        message_id: Uuid::new_v4().to_string(),
    });

    let mut reporter = ProgressReporter::new(&state, job_id);
    execute_import_job(&state, &source, &request, &mappings, job_id, &mut reporter).await;

    if !reporter.completed {
        let error = "后台导入任务意外结束";
        tracing::error!(%job_id, error, "Emby import job ended without completion progress");
        if let Err(update_error) = import_jobs::mark_failed(&state.db, job_id, error).await {
            tracing::error!(%job_id, %update_error, "Cannot mark unfinished Emby import as failed");
        }
        state.broadcast_admin_ws(emby_core::state::WsMessage {
            message_type: "EmbyMigrationProgress".into(),
            data: json!({
                "JobId": job_id,
                "State": "Failed",
                "Done": true,
                "Error": error,
            }),
            message_id: Uuid::new_v4().to_string(),
        });
    }
}

async fn execute_import_job(
    state: &ApiState,
    source: &SourceEmby,
    request: &MigrationRequest,
    mappings: &[PathMapping],
    job_id: Uuid,
    reporter: &mut ProgressReporter<'_>,
) {
    reporter.emit().await;

    let source_preview = match source.preview().await {
        Ok(preview) => preview,
        Err(error) => {
            tracing::warn!(error = %error, "Emby import could not reconnect to source server");
            reporter.fail(error.to_string()).await;
            return;
        }
    };
    if source_preview
        .server_id
        .eq_ignore_ascii_case(&state.inner.config.server_id)
    {
        reporter.fail("不能将当前 Linlang 实例自身作为迁移源").await;
        return;
    }
    if let Some(expected) = request
        .expected_server_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        && !source_preview.server_id.eq_ignore_ascii_case(expected)
    {
        reporter
            .fail("源 Emby 服务器身份与预览时不一致，请重新连接并核对映射后再导入")
            .await;
        return;
    }
    let selected_libraries = select_libraries(&source_preview, request);
    let selected_users = select_users(&source_preview, request);
    if let Err(error) = validate_selection(
        &source_preview,
        request,
        &selected_libraries,
        &selected_users,
    ) {
        tracing::warn!(error = %error, "Emby import source selection is no longer valid");
        reporter.fail(error.to_string()).await;
        return;
    }
    let user_mapping_by_source: HashMap<String, Option<Uuid>> = request
        .user_mappings
        .iter()
        .map(|m| (m.source_user_id.trim().to_owned(), m.target_user_id))
        .collect();
    let selected_source_user_ids: Vec<String> =
        selected_users.iter().map(|u| u.id.clone()).collect();
    if let Err(error) = validate_effective_user_targets(
        &state.db,
        &source_preview.server_id,
        &selected_source_user_ids,
        &user_mapping_by_source,
    )
    .await
    {
        tracing::warn!(error = %error, "Emby import effective user target collision");
        reporter.fail(error.to_string()).await;
        return;
    }

    let extra_user_stages = usize::from(request.import_user_data)
        + usize::from(request.import_playlists)
        + usize::from(request.import_playback_history);
    let tracked_libraries: Vec<_> = selected_libraries
        .iter()
        .map(|library| import_jobs::ImportLibrary {
            source_library_id: &library.id,
            name: &library.name,
            collection_type: &library.collection_type,
        })
        .collect();
    if let Err(error) = import_jobs::register_libraries(&state.db, job_id, &tracked_libraries).await
    {
        tracing::error!(%job_id, %error, "Cannot register Emby import library status");
        reporter.fail("无法记录导入媒体库状态").await;
        return;
    }
    reporter.progress.total =
        selected_libraries.len() + selected_users.len() * (1 + extra_user_stages);

    let (collection_libraries, media_libraries): (Vec<_>, Vec<_>) = selected_libraries
        .into_iter()
        .partition(|library| library.collection_type == "boxsets");

    let mut source_library_targets = match imported_library_id_map(state, &source_preview.server_id)
        .await
    {
        Ok(map) => map,
        Err(error) => {
            tracing::warn!(error = %error, "Emby import could not load existing library mappings");
            reporter.fail(error.to_string()).await;
            return;
        }
    };
    let mut import_cache = MigrationImportCache::default();

    for source_library in media_libraries {
        import_media_library(
            state,
            source,
            source_library,
            &source_preview.server_id,
            mappings,
            job_id,
            &mut source_library_targets,
            &mut import_cache,
            reporter,
        )
        .await;
    }

    for source_library in collection_libraries {
        import_collection_library(
            state,
            source,
            source_library,
            &source_preview.server_id,
            mappings,
            job_id,
            &source_library_targets,
            &mut import_cache,
            reporter,
        )
        .await;
    }

    let resolved_users = import_users_stage(
        state,
        source,
        &selected_users,
        &source_preview.server_id,
        &source_library_targets,
        &user_mapping_by_source,
        extra_user_stages,
        reporter,
    )
    .await;

    if !resolved_users.is_empty() {
        run_user_sync_stages(
            state,
            source,
            request,
            &resolved_users,
            &source_preview.server_id,
            mappings,
            &source_library_targets,
            &mut import_cache,
            reporter,
        )
        .await;
    }

    state.invalidate_all_visible_library_ids().await;
    state.invalidate_media_read_cache().await;
    reporter.progress.phase = "complete".into();
    reporter.progress.current_name = None;
    reporter.progress.current_type = None;
    reporter.progress.done = true;
    reporter.progress.message = format!(
        "导入完成：成功 {}，跳过 {}，失败 {}",
        reporter.progress.imported, reporter.progress.skipped, reporter.progress.failed
    );
    if reporter.progress.failed > 0 {
        tracing::warn!(
            imported = reporter.progress.imported,
            skipped = reporter.progress.skipped,
            failed = reporter.progress.failed,
            "Emby import completed with failures"
        );
    }
    reporter.emit().await;
}

async fn fail_library_early(
    state: &ApiState,
    job_id: Uuid,
    source_library: &SourceLibrary,
    progress_message: String,
    db_reason: &str,
    reporter: &mut ProgressReporter<'_>,
) {
    reporter.progress.failed += 1;
    reporter.progress.summary.libraries.failed += 1;
    reporter.progress.processed += 1;
    reporter.progress.message = progress_message;
    if let Err(record_error) =
        import_jobs::mark_library_failed(&state.db, job_id, &source_library.id, db_reason).await
    {
        tracing::warn!(%job_id, library = %source_library.name, %record_error, "Cannot record failed Emby import library status");
    }
    reporter.emit().await;
}

#[allow(clippy::too_many_arguments)]
async fn import_media_library(
    state: &ApiState,
    source: &SourceEmby,
    source_library: &SourceLibrary,
    source_server_id: &str,
    mappings: &[PathMapping],
    job_id: Uuid,
    source_library_targets: &mut HashMap<String, Uuid>,
    import_cache: &mut MigrationImportCache,
    reporter: &mut ProgressReporter<'_>,
) {
    if let Err(error) =
        import_jobs::mark_library_running(&state.db, job_id, &source_library.id).await
    {
        tracing::error!(%job_id, library = %source_library.name, %error, "Cannot mark Emby import library as running");
    }
    reporter.progress.phase = "library".into();
    reporter.progress.current_name = Some(source_library.name.clone());
    reporter.progress.current_type = Some("Library".into());
    reporter.progress.message = format!("正在准备媒体库：{}", source_library.name);
    reporter.emit().await;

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
        fail_library_early(
            state,
            job_id,
            source_library,
            format!("跳过媒体库 {}：源媒体库未配置路径", source_library.name),
            "源媒体库未配置路径",
            reporter,
        )
        .await;
        return;
    }
    if let Err(error) = library::validate_library_paths(&target_paths).await {
        tracing::warn!(
            library = %source_library.name,
            paths = ?target_paths,
            %error,
            "Emby import target path validation failed"
        );
        fail_library_early(
            state,
            job_id,
            source_library,
            format!("跳过媒体库 {}：{}", source_library.name, error),
            "Linlang 目标路径无效或不可访问",
            reporter,
        )
        .await;
        return;
    }

    let final_options = imported_library_options(source_library, &target_paths, source_server_id);
    let (library_id, _library_import_guard) = match upsert_imported_library(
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
                reporter,
            )
            .await;
            return;
        }
    };
    register_source_library_target(source_library_targets, &source_library.id, library_id);
    register_source_library_target(source_library_targets, &source_library.item_id, library_id);
    if let Some(guid) = &source_library.guid {
        register_source_library_target(source_library_targets, guid, library_id);
    }

    reporter.progress.phase = "scan".into();
    reporter.progress.message = format!("正在扫描媒体库：{}", source_library.name);
    reporter.emit().await;
    let scan_started_at = Instant::now();
    let mut scan_heartbeat = tokio::time::interval(Duration::from_secs(5));
    scan_heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    scan_heartbeat.tick().await;
    let mut scan = Box::pin(state.scan_library_and_wait(library_id));
    let scan_result = loop {
        tokio::select! {
            result = &mut scan => break result,
            _ = scan_heartbeat.tick() => {
                reporter.progress.message = format!(
                    "正在扫描媒体库：{}（已等待 {} 秒）",
                    source_library.name,
                    scan_started_at.elapsed().as_secs(),
                );
                reporter.emit().await;
            }
        }
    };
    if let Err(error) = scan_result {
        tracing::warn!(library = %source_library.name, %error, "Emby import target library scan failed");
        fail_library_early(
            state,
            job_id,
            source_library,
            format!("媒体库 {} 扫描失败：{}", source_library.name, error),
            "扫描媒体库失败",
            reporter,
        )
        .await;
        return;
    }

    let mut context = LibraryImportContext::default();
    let mut library_failed = false;
    let mut last_item_progress = Instant::now() - Duration::from_secs(1);

    for (include_types, hierarchy) in [("Movie,Episode,Video", false), ("Series,Season", true)] {
        let mut tracker = PageTracker::new(format!("library {} items", source_library.name));
        let mut total_added = false;
        loop {
            let start = match tracker.next_start() {
                Ok(start) => start,
                Err(error) => {
                    reporter.progress.failed += 1;
                    library_failed = true;
                    reporter.progress.message = format!(
                        "媒体库 {} 的条目列表分页失败：{}",
                        source_library.name, error
                    );
                    reporter.emit().await;
                    break;
                }
            };
            let page = match source
                .item_page(&source_library.item_id, include_types, start)
                .await
            {
                Ok(page) => page,
                Err(error) => {
                    reporter.progress.failed += 1;
                    library_failed = true;
                    reporter.progress.message = format!(
                        "媒体库 {} 的条目列表读取失败：{}",
                        source_library.name, error
                    );
                    tracing::warn!(
                        library = %source_library.name,
                        include_types,
                        start_index = start,
                        %error,
                        "Emby import could not read a source item page"
                    );
                    reporter.emit().await;
                    break;
                }
            };
            let decision = match tracker.record_page(&page.items, page.total) {
                Ok(decision) => decision,
                Err(error) => {
                    reporter.progress.failed += 1;
                    library_failed = true;
                    reporter.progress.message =
                        format!("媒体库 {} 分页异常：{}", source_library.name, error);
                    reporter.emit().await;
                    break;
                }
            };
            if !total_added {
                let est = tracker.expected_total().unwrap_or(page.items.len());
                reporter.progress.total = reporter
                    .progress
                    .total
                    .saturating_add(est.saturating_mul(2));
                total_added = true;
            }
            if page.items.is_empty() {
                break;
            }
            let page_len = page.items.len();
            let page_started_at = Instant::now();

            for (batch_index, source_items) in page.items.chunks(PERSON_ITEM_BATCH_SIZE).enumerate()
            {
                reporter.progress.phase = "people".into();
                reporter.progress.message = format!(
                    "正在准备媒体库 {} 的人物资料：{} / {}",
                    source_library.name,
                    (batch_index * PERSON_ITEM_BATCH_SIZE).min(page_len),
                    page_len,
                );
                reporter.emit().await;
                let people_started_at = Instant::now();
                let mut people_heartbeat = tokio::time::interval(Duration::from_secs(5));
                people_heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                people_heartbeat.tick().await;
                let mut people_import = Box::pin(prepare_people(
                    state,
                    source,
                    source_items,
                    source_server_id,
                    &mut import_cache.people,
                ));
                let people_result = loop {
                    tokio::select! {
                        result = &mut people_import => break result,
                        _ = people_heartbeat.tick() => {
                            reporter.progress.message = format!(
                                "正在准备媒体库 {} 的人物资料：{} / {}（已等待 {} 秒）",
                                source_library.name,
                                (batch_index * PERSON_ITEM_BATCH_SIZE).min(page_len),
                                page_len,
                                people_started_at.elapsed().as_secs(),
                            );
                            reporter.emit().await;
                        }
                    }
                };
                if let Err(error) = people_result {
                    reporter.progress.failed += 1;
                    library_failed = true;
                    reporter.progress.message = format!(
                        "媒体库 {} 的人物资料批量导入失败：{}",
                        source_library.name, error
                    );
                    tracing::warn!(
                        library = %source_library.name,
                        start_index = start,
                        %error,
                        "Emby import could not prepare people for a source page"
                    );
                } else {
                    reporter.progress.message = format!(
                        "正在准备媒体库 {} 的人物资料：{} / {}",
                        source_library.name,
                        ((batch_index + 1) * PERSON_ITEM_BATCH_SIZE).min(page_len),
                        page_len,
                    );
                }
                reporter.emit().await;
                last_item_progress = Instant::now();
            }

            let mut page_artwork = Vec::with_capacity(page_len);
            for source_item in page.items {
                let name =
                    string_field(&source_item, "Name").unwrap_or_else(|| "未命名媒体".into());
                let item_type =
                    string_field(&source_item, "Type").unwrap_or_else(|| "Video".into());
                reporter.progress.phase = "metadata".into();
                reporter.progress.current_name = Some(name.clone());
                reporter.progress.current_type = Some(item_type);
                reporter.progress.message = format!("正在导入：{name}");

                let target = if hierarchy {
                    Ok(hierarchy_target(&source_item, &context))
                } else {
                    physical_target(state, library_id, &source_item, mappings, &mut context).await
                };
                let target_id = match target {
                    Ok(Some(target_id)) => target_id,
                    Ok(None) => {
                        reporter.progress.skipped += 1;
                        reporter.progress.processed += 2;
                        reporter.progress.message =
                            format!("未找到对应的 Linlang 媒体，已跳过：{name}");
                        if reporter.progress.processed.is_multiple_of(25)
                            || last_item_progress.elapsed() >= Duration::from_millis(200)
                        {
                            reporter.emit().await;
                            last_item_progress = Instant::now();
                        }
                        continue;
                    }
                    Err(error) => {
                        reporter.progress.failed += 1;
                        library_failed = true;
                        reporter.progress.processed += 2;
                        reporter.progress.message = format!("匹配失败 {name}：{error}");
                        reporter.emit().await;
                        continue;
                    }
                };
                if last_item_progress.elapsed() >= Duration::from_millis(200) {
                    reporter.emit().await;
                    last_item_progress = Instant::now();
                }
                match import_source_item(
                    state,
                    &source_item,
                    target_id,
                    mappings,
                    source_server_id,
                    &import_cache.people,
                )
                .await
                {
                    Ok(surviving_target_id) => {
                        if let Some(source_id) = string_field(&source_item, "Id") {
                            import_cache
                                .source_item_targets
                                .insert(source_id, surviving_target_id);
                        }
                        reporter.progress.imported += 1;
                        reporter.progress.message = format!("已导入：{name}");
                        page_artwork.push((source_item, surviving_target_id));
                    }
                    Err(error) => {
                        reporter.progress.failed += 1;
                        library_failed = true;
                        reporter.progress.message = format!("导入失败 {name}：{error}");
                        reporter.progress.processed += 2;
                        reporter.emit().await;
                        last_item_progress = Instant::now();
                        continue;
                    }
                }
                reporter.progress.processed += 1;
            }

            let artwork_total = page_artwork.len();
            let artwork_results = futures_util::stream::iter(page_artwork.into_iter().map(
                |(source_item, target_id)| {
                    let state = state.clone();
                    let source = source.clone();
                    let imported_images = Arc::clone(&import_cache.imported_images);
                    let name =
                        string_field(&source_item, "Name").unwrap_or_else(|| "未命名媒体".into());
                    async move {
                        let result = import_item_artwork(
                            &state,
                            &source,
                            &source_item,
                            target_id,
                            &imported_images,
                        )
                        .await;
                        (name, result)
                    }
                },
            ))
            .buffer_unordered(IMPORT_IMAGE_CONCURRENCY);
            tokio::pin!(artwork_results);
            let mut artwork_processed = 0usize;
            while let Some((name, result)) = artwork_results.next().await {
                artwork_processed += 1;
                reporter.progress.processed += 1;
                reporter.progress.phase = "artwork".into();
                reporter.progress.current_name = Some(name.clone());
                reporter.progress.current_type = Some("Image".into());
                let had_error = result.is_err();
                if let Err(error) = result {
                    reporter.progress.failed += 1;
                    library_failed = true;
                    reporter.progress.message = format!(
                        "图片导入失败 {name}（{artwork_processed} / {artwork_total}）：{error}"
                    );
                    tracing::warn!(item = %name, %error, "Emby import could not import item artwork");
                } else {
                    reporter.progress.message = format!(
                        "正在导入媒体图片：{artwork_processed} / {artwork_total}（{name}）"
                    );
                }
                if had_error
                    || artwork_processed == artwork_total
                    || last_item_progress.elapsed() >= Duration::from_millis(200)
                {
                    reporter.emit().await;
                    last_item_progress = Instant::now();
                }
            }

            let processed_items = start.saturating_add(page_len);
            reporter.progress.message = if let Some(total) = tracker.expected_total() {
                format!(
                    "媒体库 {}：已处理 {} / {} 个源条目",
                    source_library.name,
                    processed_items.min(total),
                    total,
                )
            } else {
                format!(
                    "媒体库 {}：已处理 {} 个源条目",
                    source_library.name, processed_items,
                )
            };
            reporter.emit().await;
            tracing::info!(
                library = %source_library.name,
                include_types,
                start_index = start,
                item_count = page_len,
                elapsed_ms = page_started_at.elapsed().as_millis() as u64,
                "Emby import source page completed"
            );
            last_item_progress = Instant::now();
            if matches!(decision, PageDecision::Done) {
                break;
            }
        }
    }

    if let Err(error) = import_library_artwork(state, source, source_library, library_id).await {
        reporter.progress.failed += 1;
        library_failed = true;
        reporter.progress.message =
            format!("媒体库 {} 的封面导入失败：{}", source_library.name, error);
        tracing::warn!(library = %source_library.name, %error, "Emby import could not import library artwork");
        reporter.emit().await;
    }

    reporter.progress.processed += 1;
    if library_failed {
        reporter.progress.summary.libraries.failed += 1;
        if let Err(record_error) = import_jobs::mark_library_failed(
            &state.db,
            job_id,
            &source_library.id,
            "部分项目未成功导入，可重新导入此媒体库",
        )
        .await
        {
            tracing::warn!(%job_id, library = %source_library.name, %record_error, "Cannot record failed Emby import library status");
        }
        reporter.progress.message =
            format!("媒体库 {} 导入完成，但有部分失败", source_library.name);
    } else {
        reporter.progress.imported += 1;
        reporter.progress.summary.libraries.imported += 1;
        if let Err(record_error) =
            import_jobs::mark_library_completed(&state.db, job_id, &source_library.id).await
        {
            tracing::warn!(%job_id, library = %source_library.name, %record_error, "Cannot record completed Emby import library status");
        }
        reporter.progress.message = format!("媒体库 {} 导入完成", source_library.name);
    }
    reporter.emit().await;
}

#[allow(clippy::too_many_arguments)]
async fn import_collection_library(
    state: &ApiState,
    source: &SourceEmby,
    source_library: &SourceLibrary,
    source_server_id: &str,
    mappings: &[PathMapping],
    job_id: Uuid,
    source_library_targets: &HashMap<String, Uuid>,
    import_cache: &mut MigrationImportCache,
    reporter: &mut ProgressReporter<'_>,
) {
    if let Err(error) =
        import_jobs::mark_library_running(&state.db, job_id, &source_library.id).await
    {
        tracing::error!(%job_id, library = %source_library.name, %error, "Cannot mark Emby collection library as running");
    }
    reporter.progress.phase = "collection".into();
    reporter.progress.current_name = Some(source_library.name.clone());
    reporter.progress.current_type = Some("CollectionLibrary".into());
    reporter.progress.message = format!("正在读取合集：{}", source_library.name);
    reporter.emit().await;

    let mut tracker = PageTracker::new(format!("collection library {}", source_library.name));
    let mut total_added = false;
    let mut library_failed = false;

    loop {
        let start = match tracker.next_start() {
            Ok(start) => start,
            Err(error) => {
                reporter.progress.failed += 1;
                reporter.progress.summary.collections.failed += 1;
                library_failed = true;
                reporter.progress.message = format!("合集列表分页失败：{error}");
                reporter.emit().await;
                break;
            }
        };
        let page = match source.collection_page(&source_library.item_id, start).await {
            Ok(page) => page,
            Err(error) => {
                reporter.progress.failed += 1;
                reporter.progress.summary.collections.failed += 1;
                library_failed = true;
                reporter.progress.message = format!("合集列表读取失败：{error}");
                tracing::warn!(
                    library = %source_library.name,
                    start_index = start,
                    %error,
                    "Emby import could not read a collection page"
                );
                reporter.emit().await;
                break;
            }
        };
        let decision = match tracker.record_page(&page.items, page.total) {
            Ok(decision) => decision,
            Err(error) => {
                reporter.progress.failed += 1;
                reporter.progress.summary.collections.failed += 1;
                library_failed = true;
                reporter.progress.message = format!("合集列表分页异常：{error}");
                reporter.emit().await;
                break;
            }
        };
        if !total_added {
            let est = tracker.expected_total().unwrap_or(page.items.len());
            reporter.progress.total = reporter
                .progress
                .total
                .saturating_add(est.saturating_mul(2));
            total_added = true;
        }
        if page.items.is_empty() {
            break;
        }
        let mut page_artwork = Vec::with_capacity(page.items.len());
        for source_collection in page.items {
            let name =
                string_field(&source_collection, "Name").unwrap_or_else(|| "未命名合集".into());
            let Some(source_id) = string_field(&source_collection, "Id") else {
                reporter.progress.failed += 1;
                reporter.progress.summary.collections.failed += 1;
                library_failed = true;
                reporter.progress.processed += 2;
                reporter.progress.message = format!("合集 {name} 缺少源 ID，已跳过");
                reporter.emit().await;
                continue;
            };
            reporter.progress.current_name = Some(name.clone());
            reporter.progress.current_type = Some("BoxSet".into());
            reporter.progress.message = format!("正在导入合集：{name}");
            reporter.emit().await;

            let result = async {
                let source_members = source.collection_members(&source_id).await?;
                let mut descriptors = Vec::with_capacity(source_members.len());
                let mut unmatched = 0usize;
                for member in &source_members {
                    match SourceMediaDescriptor::from_value(member) {
                        Some(desc) => descriptors.push(desc),
                        None => unmatched += 1,
                    }
                }
                ensure_series_providers(
                    source,
                    &descriptors,
                    &mut import_cache.series_provider_ids,
                )
                .await?;
                let resolved = resolve_media_batch(
                    state,
                    source_server_id,
                    &descriptors,
                    mappings,
                    &import_cache.source_item_targets,
                    source_library_targets,
                    &import_cache.series_provider_ids,
                )
                .await?;
                let mut member_refs = Vec::with_capacity(resolved.len());
                for maybe_ref in resolved {
                    match maybe_ref {
                        Some(r) => member_refs.push(r),
                        None => unmatched += 1,
                    }
                }
                let provider_ids = source_collection
                    .get("ProviderIds")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                let is_locked = source_collection
                    .get("LockData")
                    .or_else(|| source_collection.get("IsLocked"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let replace_existing_members = unmatched == 0;
                let outcome = collections::upsert_imported_with_refs(
                    &state.db,
                    source_server_id,
                    &source_id,
                    &name,
                    string_field(&source_collection, "Overview").as_deref(),
                    &provider_ids,
                    is_locked,
                    &member_refs,
                    replace_existing_members,
                )
                .await?;
                Ok::<_, AppError>((outcome, unmatched))
            }
            .await;

            match result {
                Ok((outcome, unmatched)) => {
                    let collection_id = outcome.id();
                    import_cache
                        .source_collection_targets
                        .insert(source_id.clone(), collection_id);
                    match outcome {
                        collections::CollectionUpsertOutcome::Created {
                            member_count,
                            deferred_count,
                            ..
                        }
                        | collections::CollectionUpsertOutcome::Replaced {
                            member_count,
                            deferred_count,
                            ..
                        } => {
                            reporter.progress.imported += 1;
                            reporter.progress.summary.collections.imported += 1;
                            if deferred_count > 0 {
                                reporter.progress.summary.collections.deferred += 1;
                            }
                            reporter.progress.message = if unmatched == 0 {
                                format!("已导入合集：{name}（{member_count} 部）")
                            } else {
                                format!(
                                    "已导入合集：{name}（{member_count} 部，{unmatched} 部未匹配）"
                                )
                            };
                        }
                        collections::CollectionUpsertOutcome::PreservedIncomplete { .. } => {
                            reporter.progress.skipped += 1;
                            reporter.progress.summary.collections.skipped += 1;
                            reporter.progress.message =
                                format!("合集 {name} 存在未解析成员，已保留现有成员");
                        }
                    }
                    page_artwork.push((source_collection, collection_id));
                }
                Err(error) => {
                    reporter.progress.failed += 1;
                    reporter.progress.summary.collections.failed += 1;
                    library_failed = true;
                    reporter.progress.processed += 1;
                    reporter.progress.message = format!("合集 {name} 导入失败：{error}");
                    tracing::warn!(collection = %name, %error, "Emby collection import failed");
                }
            }
            reporter.progress.processed += 1;
            reporter.emit().await;
        }

        let artwork_total = page_artwork.len();
        let artwork_results = futures_util::stream::iter(page_artwork.into_iter().map(
            |(source_collection, collection_id)| {
                let state = state.clone();
                let source = source.clone();
                let imported_images = Arc::clone(&import_cache.imported_images);
                let name =
                    string_field(&source_collection, "Name").unwrap_or_else(|| "未命名合集".into());
                async move {
                    let result = import_owner_artwork(
                        &state,
                        &source,
                        &source_collection,
                        "Collection",
                        collection_id,
                        &imported_images,
                    )
                    .await;
                    (name, result)
                }
            },
        ))
        .buffer_unordered(IMPORT_IMAGE_CONCURRENCY);
        tokio::pin!(artwork_results);
        let mut artwork_processed = 0usize;
        while let Some((name, result)) = artwork_results.next().await {
            artwork_processed += 1;
            reporter.progress.processed += 1;
            reporter.progress.phase = "artwork".into();
            reporter.progress.current_name = Some(name.clone());
            reporter.progress.current_type = Some("CollectionImage".into());
            if let Err(error) = result {
                reporter.progress.failed += 1;
                reporter.progress.summary.collections.failed += 1;
                library_failed = true;
                reporter.progress.message = format!(
                    "合集图片导入失败 {name}（{artwork_processed} / {artwork_total}）：{error}"
                );
                tracing::warn!(collection = %name, %error, "Emby import could not import collection artwork");
            } else {
                reporter.progress.message =
                    format!("正在导入合集图片：{artwork_processed} / {artwork_total}（{name}）");
            }
            reporter.emit().await;
        }

        if matches!(decision, PageDecision::Done) {
            break;
        }
    }

    reporter.progress.processed += 1;
    if !library_failed {
        reporter.progress.imported += 1;
        reporter.progress.summary.libraries.imported += 1;
        reporter.progress.message = format!("合集 {} 导入完成", source_library.name);
        if let Err(record_error) =
            import_jobs::mark_library_completed(&state.db, job_id, &source_library.id).await
        {
            tracing::warn!(%job_id, library = %source_library.name, %record_error, "Cannot record completed Emby collection library status");
        }
    } else {
        reporter.progress.summary.libraries.failed += 1;
        reporter.progress.message = format!("合集 {} 导入完成，但有部分失败", source_library.name);
        if let Err(record_error) = import_jobs::mark_library_failed(
            &state.db,
            job_id,
            &source_library.id,
            "部分合集或图片未成功导入，可重新导入此媒体库",
        )
        .await
        {
            tracing::warn!(%job_id, library = %source_library.name, %record_error, "Cannot record failed Emby collection library status");
        }
    }
    reporter.emit().await;
}

#[allow(clippy::too_many_arguments)]
async fn import_users_stage(
    state: &ApiState,
    source: &SourceEmby,
    selected_users: &[&SourceUser],
    source_server_id: &str,
    source_library_targets: &HashMap<String, Uuid>,
    user_mapping_by_source: &HashMap<String, Option<Uuid>>,
    extra_user_stages: usize,
    reporter: &mut ProgressReporter<'_>,
) -> Vec<ResolvedMigrationUser> {
    let mut resolved_users = Vec::new();
    for source_user in selected_users {
        reporter.progress.phase = "user".into();
        reporter.progress.current_name = Some(source_user.name.clone());
        reporter.progress.current_type = Some("User".into());
        reporter.progress.message = format!("正在处理用户：{}", source_user.name);
        reporter.emit().await;

        let explicit_target = user_mapping_by_source
            .get(&source_user.id)
            .copied()
            .flatten();
        match import_user(
            state,
            source,
            source_user,
            source_server_id,
            source_library_targets,
            explicit_target,
        )
        .await
        {
            Ok(UserImportOutcome::Imported {
                target_user_id,
                target_name,
            }) => {
                reporter.progress.imported += 1;
                reporter.progress.summary.users.imported += 1;
                reporter.progress.message = format!("用户 {} 已导入并默认禁用", source_user.name);
                resolved_users.push(ResolvedMigrationUser {
                    source_user_id: source_user.id.clone(),
                    target_user_id,
                    target_name,
                });
            }
            Ok(UserImportOutcome::LinkedExisting {
                target_user_id,
                target_name,
            }) => {
                reporter.progress.imported += 1;
                reporter.progress.summary.users.linked += 1;
                reporter.progress.message = format!(
                    "源用户 {} 已关联到 Linlang 用户 {}",
                    source_user.name, target_name
                );
                resolved_users.push(ResolvedMigrationUser {
                    source_user_id: source_user.id.clone(),
                    target_user_id,
                    target_name,
                });
            }
            Ok(UserImportOutcome::Skipped) => {
                reporter.progress.skipped += 1;
                reporter.progress.summary.users.skipped += 1;
                reporter.progress.processed += extra_user_stages;
                reporter.progress.message =
                    format!("用户 {} 已存在且未指定映射，已跳过", source_user.name);
            }
            Err(error) => {
                reporter.progress.failed += 1;
                reporter.progress.summary.users.failed += 1;
                reporter.progress.processed += extra_user_stages;
                reporter.progress.message =
                    format!("用户 {} 导入失败：{}", source_user.name, error);
            }
        }
        reporter.progress.processed += 1;
        reporter.emit().await;
    }
    resolved_users
}

#[allow(clippy::too_many_arguments)]
async fn run_user_sync_stages(
    state: &ApiState,
    source: &SourceEmby,
    request: &MigrationRequest,
    resolved_users: &[ResolvedMigrationUser],
    source_server_id: &str,
    mappings: &[PathMapping],
    source_library_targets: &HashMap<String, Uuid>,
    import_cache: &mut MigrationImportCache,
    reporter: &mut ProgressReporter<'_>,
) {
    if request.import_user_data {
        for user in resolved_users {
            reporter.progress.phase = "user_data".into();
            reporter.progress.current_name = Some(user.target_name.clone());
            reporter.progress.current_type = Some("UserData".into());
            reporter.progress.message = format!("正在同步观影记录与收藏：{}", user.target_name);
            reporter.emit().await;

            let mut stats = UserDataSyncStats::default();
            let sync_res = sync_user_data_for_user(
                state,
                source,
                user,
                source_server_id,
                mappings,
                source_library_targets,
                import_cache,
                &mut stats,
            )
            .await;
            reporter.progress.imported += stats.imported;
            reporter.progress.skipped += stats.skipped;
            reporter.progress.failed += stats.failed;
            reporter.progress.summary.user_data.imported += stats.imported;
            reporter.progress.summary.user_data.deferred += stats.deferred;
            reporter.progress.summary.user_data.skipped += stats.skipped;
            reporter.progress.summary.user_data.failed += stats.failed;
            match sync_res {
                Ok(()) => {
                    reporter.progress.message = format!(
                        "观影状态已同步（{}）：合并 {}，待后续匹配 {}，跳过 {}",
                        user.target_name, stats.imported, stats.deferred, stats.skipped
                    );
                }
                Err(error) => {
                    reporter.progress.failed += 1;
                    reporter.progress.summary.user_data.failed += 1;
                    reporter.progress.message =
                        format!("用户 {} 观影状态同步失败：{}", user.target_name, error);
                    tracing::warn!(user = %user.target_name, %error, "Emby migration user data sync failed");
                }
            }
            reporter.progress.processed += 1;
            reporter.emit().await;
        }
    }

    if request.import_playlists {
        for user in resolved_users {
            reporter.progress.phase = "playlist".into();
            reporter.progress.current_name = Some(user.target_name.clone());
            reporter.progress.current_type = Some("Playlist".into());
            reporter.progress.message = format!("正在同步播放列表：{}", user.target_name);
            reporter.emit().await;

            let mut stats = PlaylistSyncStats::default();
            let sync_res = sync_playlists_for_user(
                state,
                source,
                user,
                source_server_id,
                mappings,
                source_library_targets,
                request.replace_existing_playlists,
                import_cache,
                &mut stats,
            )
            .await;
            reporter.progress.imported += stats.imported;
            reporter.progress.skipped += stats.skipped;
            reporter.progress.failed += stats.failed;
            reporter.progress.summary.playlists.imported += stats.imported;
            reporter.progress.summary.playlists.deferred += stats.deferred;
            reporter.progress.summary.playlists.skipped += stats.skipped;
            reporter.progress.summary.playlists.failed += stats.failed;
            match sync_res {
                Ok(()) => {
                    reporter.progress.message = format!(
                        "播放列表已同步（{}）：成功 {}，跳过 {}，失败 {}",
                        user.target_name, stats.imported, stats.skipped, stats.failed
                    );
                }
                Err(error) => {
                    reporter.progress.failed += 1;
                    reporter.progress.summary.playlists.failed += 1;
                    reporter.progress.message =
                        format!("用户 {} 播放列表同步失败：{}", user.target_name, error);
                    tracing::warn!(user = %user.target_name, %error, "Emby migration playlist sync failed");
                }
            }
            reporter.progress.processed += 1;
            reporter.emit().await;
        }
    }

    if request.import_playback_history {
        let history_days = request.playback_history_days.unwrap_or(90);
        for user in resolved_users {
            reporter.progress.phase = "playback_history".into();
            reporter.progress.current_name = Some(user.target_name.clone());
            reporter.progress.current_type = Some("PlaybackHistory".into());
            reporter.progress.message = format!("正在导入播放统计历史：{}", user.target_name);
            reporter.emit().await;

            let mut stats = PlaybackHistorySyncStats::default();
            let sync_res = sync_playback_history_for_user(
                state,
                source,
                user,
                source_server_id,
                history_days,
                request.source_tz_offset_minutes,
                import_cache,
                &mut stats,
            )
            .await;
            reporter.progress.imported += stats.imported;
            reporter.progress.skipped += stats.skipped;
            reporter.progress.failed += stats.failed;
            reporter.progress.summary.playback_history.imported += stats.imported;
            reporter.progress.summary.playback_history.skipped += stats.skipped;
            reporter.progress.summary.playback_history.failed += stats.failed;
            match sync_res {
                Ok(()) => {
                    reporter.progress.message = format!(
                        "播放统计历史已导入（{}）：写入/更新 {}，跳过 {}",
                        user.target_name, stats.imported, stats.skipped
                    );
                }
                Err(error) => {
                    reporter.progress.failed += 1;
                    reporter.progress.summary.playback_history.failed += 1;
                    reporter.progress.message =
                        format!("用户 {} 播放统计历史导入失败：{}", user.target_name, error);
                    tracing::warn!(user = %user.target_name, %error, "Emby migration playback history sync failed");
                }
            }
            reporter.progress.processed += 1;
            reporter.emit().await;
        }
    }
}
