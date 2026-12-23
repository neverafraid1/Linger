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
            cancelled: self.progress.cancelled,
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
            if self.progress.cancelled {
                "Cancelled"
            } else if self.progress.error.is_some() {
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

pub(super) async fn fail_job_and_broadcast(state: &ApiState, job_id: Uuid, reason: &str) {
    if let Err(update_error) = import_jobs::mark_failed(&state.db, job_id, reason).await {
        tracing::error!(%job_id, %update_error, "Cannot mark Emby import job as failed");
    }
    state.broadcast_admin_ws(emby_core::state::WsMessage {
        message_type: "EmbyMigrationProgress".into(),
        data: json!({
            "JobId": job_id,
            "State": "Failed",
            "Done": true,
            "Error": reason,
        }),
        message_id: Uuid::new_v4().to_string(),
    });
}

pub(super) fn is_cancelled(cancel_rx: &tokio::sync::watch::Receiver<bool>) -> bool {
    *cancel_rx.borrow()
}

pub(super) async fn wait_cancelled(cancel_rx: &mut tokio::sync::watch::Receiver<bool>) {
    if *cancel_rx.borrow() {
        return;
    }
    while cancel_rx.changed().await.is_ok() {
        if *cancel_rx.borrow() {
            return;
        }
    }
    std::future::pending::<()>().await;
}

async fn finish_cancelled(state: &ApiState, job_id: Uuid, reporter: &mut ProgressReporter<'_>) {
    if let Err(error) =
        import_jobs::cancel_unfinished_libraries(&state.db, job_id, "任务已手动停止").await
    {
        tracing::warn!(%job_id, %error, "Cannot mark unfinished Emby import libraries as cancelled");
    }
    state.invalidate_all_visible_library_ids().await;
    state.invalidate_media_read_cache().await;
    reporter.progress.cancel("已手动停止导入任务");
    reporter.emit().await;
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn run_import_job(
    state: ApiState,
    source: SourceEmby,
    request: MigrationRequest,
    mappings: Vec<PathMapping>,
    permit: tokio::sync::OwnedSemaphorePermit,
    job_id: Uuid,
    mut cancel_rx: tokio::sync::watch::Receiver<bool>,
    cancel_guard: crate::state::EmbyMigrationCancelGuard,
) {
    let _permit = permit;
    let _cancel_guard = cancel_guard;
    let mut reporter = ProgressReporter::new(&state, job_id);
    if is_cancelled(&cancel_rx) {
        finish_cancelled(&state, job_id, &mut reporter).await;
        return;
    }
    match import_jobs::mark_running(&state.db, job_id).await {
        Ok(true) => {}
        Ok(false) => {
            tracing::info!(%job_id, "Emby import job is no longer queued; skipping start");
            return;
        }
        Err(error) => {
            tracing::error!(%job_id, %error, "Cannot mark Emby import job as running");
            fail_job_and_broadcast(&state, job_id, "无法启动后台导入任务").await;
            return;
        }
    }
    if is_cancelled(&cancel_rx) {
        finish_cancelled(&state, job_id, &mut reporter).await;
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

    execute_import_job(
        &state,
        &source,
        &request,
        &mappings,
        job_id,
        &mut cancel_rx,
        &mut reporter,
    )
    .await;

    if !reporter.completed {
        if is_cancelled(&cancel_rx) {
            finish_cancelled(&state, job_id, &mut reporter).await;
            return;
        }
        let error = "后台导入任务意外结束";
        tracing::error!(%job_id, error, "Emby import job ended without completion progress");
        fail_job_and_broadcast(&state, job_id, error).await;
    }
}

#[expect(
    clippy::cognitive_complexity,
    reason = "subproject-3: decompose into emby-app"
)]
async fn execute_import_job(
    state: &ApiState,
    source: &SourceEmby,
    request: &MigrationRequest,
    mappings: &[PathMapping],
    job_id: Uuid,
    cancel_rx: &mut tokio::sync::watch::Receiver<bool>,
    reporter: &mut ProgressReporter<'_>,
) {
    reporter.emit().await;

    let preview_result = tokio::select! {
        biased;
        _ = wait_cancelled(cancel_rx) => {
            finish_cancelled(state, job_id, reporter).await;
            return;
        }
        result = source.preview() => result,
    };
    let source_preview = match preview_result {
        Ok(preview) => preview,
        Err(error) => {
            tracing::warn!(error = %error, "Emby import could not reconnect to source server");
            reporter.fail(error.to_string()).await;
            return;
        }
    };
    if let Err(error) =
        reject_self_source_server(&source_preview.server_id, &state.inner.config.server_id)
    {
        reporter.fail(error.to_string()).await;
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
        if is_cancelled(cancel_rx) {
            finish_cancelled(state, job_id, reporter).await;
            return;
        }
        import_media_library(
            state,
            source,
            source_library,
            &source_preview.server_id,
            mappings,
            job_id,
            &mut source_library_targets,
            &mut import_cache,
            cancel_rx,
            reporter,
        )
        .await;
        if is_cancelled(cancel_rx) {
            finish_cancelled(state, job_id, reporter).await;
            return;
        }
    }

    for source_library in collection_libraries {
        if is_cancelled(cancel_rx) {
            finish_cancelled(state, job_id, reporter).await;
            return;
        }
        import_collection_library(
            state,
            source,
            source_library,
            &source_preview.server_id,
            mappings,
            job_id,
            &source_library_targets,
            &mut import_cache,
            cancel_rx,
            reporter,
        )
        .await;
        if is_cancelled(cancel_rx) {
            finish_cancelled(state, job_id, reporter).await;
            return;
        }
    }

    if is_cancelled(cancel_rx) {
        finish_cancelled(state, job_id, reporter).await;
        return;
    }
    let resolved_users = import_users_stage(
        state,
        source,
        &selected_users,
        &source_preview.server_id,
        &source_library_targets,
        &user_mapping_by_source,
        extra_user_stages,
        cancel_rx,
        reporter,
    )
    .await;
    if is_cancelled(cancel_rx) {
        finish_cancelled(state, job_id, reporter).await;
        return;
    }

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
            cancel_rx,
            reporter,
        )
        .await;
        if is_cancelled(cancel_rx) {
            finish_cancelled(state, job_id, reporter).await;
            return;
        }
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

/// Tracks a library's reserved `1` placeholder slot in `MigrationProgress.total`
/// so each real item is counted once (no 2x metadata+artwork doubling and no `+1`
/// library inflation once items are discovered), while empty libraries still
/// consume their single reserved slot on completion.
#[derive(Default)]
pub(super) struct LibraryProgressBudget {
    reserved_consumed: bool,
    budgeted_items: usize,
    processed_items: usize,
}

impl LibraryProgressBudget {
    pub(super) fn new() -> Self {
        Self::default()
    }

    pub(super) fn add_pass_estimate(&mut self, progress: &mut MigrationProgress, est: usize) {
        if est == 0 {
            return;
        }
        if !self.reserved_consumed {
            progress.total = progress.total.saturating_add(est.saturating_sub(1));
            self.reserved_consumed = true;
        } else {
            progress.total = progress.total.saturating_add(est);
        }
        self.budgeted_items = self.budgeted_items.saturating_add(est);
    }

    pub(super) fn record_item_processed(&mut self, progress: &mut MigrationProgress) {
        self.processed_items += 1;
        if !self.reserved_consumed {
            self.reserved_consumed = true;
            self.budgeted_items = self.budgeted_items.max(1);
        }
        if self.processed_items > self.budgeted_items {
            self.budgeted_items += 1;
            progress.total = progress.total.saturating_add(1);
        }
        progress.processed = progress.processed.saturating_add(1);
        progress.total = progress.total.max(progress.processed);
    }

    pub(super) fn finish(&mut self, progress: &mut MigrationProgress) {
        if !self.reserved_consumed {
            progress.processed = progress.processed.saturating_add(1);
            progress.total = progress.total.max(progress.processed);
            self.reserved_consumed = true;
        }
    }

    pub(super) fn processed_items(&self) -> usize {
        self.processed_items
    }

    pub(super) fn budgeted_items(&self) -> usize {
        self.budgeted_items.max(self.processed_items)
    }
}

pub(super) struct PrefetchedSourcePage {
    pub(super) start: usize,
    pub(super) items: Vec<Value>,
    pub(super) expected_total: Option<usize>,
}

/// Streams Emby pages through a bounded `cap = 1` channel so network fetches
/// for page `N + 1` overlap with processing page `N` while keeping memory
/// strictly bounded.
pub(super) fn spawn_source_page_stream(
    source: SourceEmby,
    library_item_id: String,
    library_name: String,
    include_types: &'static str,
    mut cancel_rx: tokio::sync::watch::Receiver<bool>,
) -> tokio::sync::mpsc::Receiver<Result<PrefetchedSourcePage, String>> {
    let (tx, rx) = tokio::sync::mpsc::channel(1);
    tokio::spawn(async move {
        let mut tracker = PageTracker::new(format!("library {library_name} items"));
        loop {
            if is_cancelled(&cancel_rx) {
                break;
            }
            let start = match tracker.next_start() {
                Ok(start) => start,
                Err(error) => {
                    let _ = tx
                        .send(Err(format!(
                            "媒体库 {library_name} 的条目列表分页失败：{error}"
                        )))
                        .await;
                    break;
                }
            };
            let page_res = tokio::select! {
                biased;
                _ = wait_cancelled(&mut cancel_rx) => break,
                res = source.item_page(&library_item_id, include_types, start) => res,
            };
            let page = match page_res {
                Ok(page) => page,
                Err(error) => {
                    tracing::warn!(
                        library = %library_name,
                        include_types,
                        start_index = start,
                        %error,
                        "Emby import could not read a source item page"
                    );
                    let _ = tx
                        .send(Err(format!(
                            "媒体库 {library_name} 的条目列表读取失败：{error}"
                        )))
                        .await;
                    break;
                }
            };
            let decision = match tracker.record_page(&page.items, page.total) {
                Ok(decision) => decision,
                Err(error) => {
                    let _ = tx
                        .send(Err(format!("媒体库 {library_name} 分页异常：{error}")))
                        .await;
                    break;
                }
            };
            let expected_total = tracker.expected_total();
            let done = page.items.is_empty() || matches!(decision, PageDecision::Done);
            let sent = tokio::select! {
                biased;
                _ = wait_cancelled(&mut cancel_rx) => break,
                res = tx.send(Ok(PrefetchedSourcePage {
                    start,
                    items: page.items,
                    expected_total,
                })) => res.is_ok(),
            };
            if !sent || done {
                break;
            }
        }
    });
    rx
}

/// Bounded producer-consumer worker pool backed by `buffer_unordered` so
/// artwork downloads stream concurrently alongside metadata writes without
/// unbounded memory growth or channel deadlocks.
pub(super) struct BoundedStreamPipeline<J, R> {
    job_tx: Option<tokio::sync::mpsc::Sender<J>>,
    done_rx: tokio::sync::mpsc::UnboundedReceiver<R>,
    worker_handle: Option<tokio::task::JoinHandle<()>>,
}

impl<J, R> BoundedStreamPipeline<J, R>
where
    J: Send + 'static,
    R: Send + 'static,
{
    pub(super) fn spawn<F, Fut>(concurrency: usize, buffer: usize, worker: F) -> Self
    where
        F: Fn(J) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = R> + Send + 'static,
    {
        let (job_tx, job_rx) = tokio::sync::mpsc::channel::<J>(buffer.max(1));
        let (done_tx, done_rx) = tokio::sync::mpsc::unbounded_channel::<R>();
        let worker = Arc::new(worker);
        let worker_handle = tokio::spawn(async move {
            let stream = futures_util::stream::unfold(job_rx, |mut rx| async move {
                rx.recv().await.map(|job| (job, rx))
            })
            .map(|job| {
                let worker = Arc::clone(&worker);
                async move { worker(job).await }
            })
            .buffer_unordered(concurrency.max(1));
            tokio::pin!(stream);
            while let Some(result) = stream.next().await {
                if done_tx.send(result).is_err() {
                    break;
                }
            }
        });
        Self {
            job_tx: Some(job_tx),
            done_rx,
            worker_handle: Some(worker_handle),
        }
    }

    pub(super) async fn send(&self, job: J) {
        if let Some(tx) = &self.job_tx {
            let _ = tx.send(job).await;
        }
    }

    pub(super) fn try_recv(&mut self) -> Option<R> {
        self.done_rx.try_recv().ok()
    }

    pub(super) fn close_inputs(&mut self) {
        self.job_tx.take();
    }

    pub(super) async fn recv(&mut self) -> Option<R> {
        self.done_rx.recv().await
    }

    pub(super) async fn join(&mut self) {
        self.job_tx.take();
        if let Some(handle) = self.worker_handle.take() {
            let _ = handle.await;
        }
    }

    pub(super) fn abort(&mut self) {
        self.job_tx.take();
        if let Some(handle) = self.worker_handle.take() {
            handle.abort();
        }
    }

    #[cfg(test)]
    pub(super) async fn finish<F>(&mut self, mut on_result: F)
    where
        F: FnMut(R),
    {
        self.close_inputs();
        while let Some(result) = self.recv().await {
            on_result(result);
        }
        self.join().await;
    }
}

impl<J, R> Drop for BoundedStreamPipeline<J, R> {
    fn drop(&mut self) {
        self.job_tx.take();
        if let Some(handle) = self.worker_handle.take() {
            handle.abort();
        }
    }
}

pub(super) fn format_people_progress(library_name: &str, done: usize, total: usize) -> String {
    format!(
        "正在准备媒体库 {library_name} 的人物资料：{} / {total}",
        done.min(total)
    )
}

pub(super) fn format_artwork_progress(name: &str, done: usize, total: usize) -> String {
    format!("正在导入媒体图片：{} / {total}（{name}）", done.min(total))
}

pub(super) fn format_collection_artwork_progress(name: &str, done: usize, total: usize) -> String {
    format!("正在导入合集图片：{} / {total}（{name}）", done.min(total))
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
#[expect(
    clippy::cognitive_complexity,
    reason = "subproject-3: decompose into emby-app"
)]
async fn import_media_library(
    state: &ApiState,
    source: &SourceEmby,
    source_library: &SourceLibrary,
    source_server_id: &str,
    mappings: &[PathMapping],
    job_id: Uuid,
    source_library_targets: &mut HashMap<String, i64>,
    import_cache: &mut MigrationImportCache,
    cancel_rx: &mut tokio::sync::watch::Receiver<bool>,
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

    let allowed_roots: Vec<std::path::PathBuf> =
        target_paths.iter().map(std::path::PathBuf::from).collect();
    let mut presence_cache = DirectoryPresenceCache::default();
    let mut context = LibraryImportContext::default();
    let mut library_failed = false;
    let mut library_imported_any = false;
    let mut budget = LibraryProgressBudget::new();
    let mut last_item_progress = Instant::now() - Duration::from_secs(1);

    let artwork_state = state.clone();
    let artwork_source = source.clone();
    let artwork_images = Arc::clone(&import_cache.imported_images);
    let mut artwork_pipeline = BoundedStreamPipeline::spawn(
        IMPORT_IMAGE_CONCURRENCY,
        ARTWORK_PIPELINE_BUFFER,
        move |(source_item, entity_id, name): (Value, i64, String)| {
            let state = artwork_state.clone();
            let source = artwork_source.clone();
            let imported_images = Arc::clone(&artwork_images);
            async move {
                let result = import_entity_artwork(
                    &state,
                    &source,
                    &source_item,
                    entity_id,
                    &imported_images,
                )
                .await;
                (name, result)
            }
        },
    );

    let passes: &[(&'static str, bool)] = if source_library.collection_type == "tvshows" {
        &[("Movie,Episode,Video", false), ("Series,Season", true)]
    } else {
        &[("Movie,Episode,Video", false)]
    };

    for &(include_types, hierarchy) in passes {
        let mut page_rx = spawn_source_page_stream(
            source.clone(),
            source_library.item_id.clone(),
            source_library.name.clone(),
            include_types,
            cancel_rx.clone(),
        );
        let mut total_added = false;
        while let Some(page_result) = tokio::select! {
            biased;
            _ = wait_cancelled(cancel_rx) => None,
            page = page_rx.recv() => page,
        } {
            if is_cancelled(cancel_rx) {
                if library_imported_any {
                    let _ = items::refresh_library_item_counts(&state.db, library_id).await;
                }
                return;
            }
            let page = match page_result {
                Ok(page) => page,
                Err(message) => {
                    reporter.progress.failed += 1;
                    library_failed = true;
                    reporter.progress.enter_phase(
                        "library",
                        Some(&source_library.name),
                        Some("Library"),
                        message,
                    );
                    reporter.emit().await;
                    break;
                }
            };
            let start = page.start;
            if !total_added {
                let est = page.expected_total.unwrap_or(page.items.len());
                budget.add_pass_estimate(&mut reporter.progress, est);
                total_added = true;
            }
            if page.items.is_empty() {
                break;
            }
            let page_len = page.items.len();
            let pass_total = page
                .expected_total
                .unwrap_or(start.saturating_add(page_len))
                .max(start.saturating_add(page_len));
            let page_started_at = Instant::now();

            let mut existing_by_path: HashMap<String, ExistingPhysicalTarget> = if hierarchy {
                HashMap::new()
            } else {
                let page_paths: Vec<String> = page
                    .items
                    .iter()
                    .filter_map(|item| string_field(item, "Path"))
                    .map(|path| remap_path(&path, mappings))
                    .collect();
                match items::get_scanner_items_by_paths(&state.db, library_id, &page_paths).await {
                    Ok(rows) => rows
                        .into_iter()
                        .map(|row| {
                            (
                                row.path,
                                ExistingPhysicalTarget {
                                    id: row.id,
                                    entity_id: row.entity_id,
                                    item_type: row.r#type,
                                    series_id: row.series_id,
                                    season_id: row.season_id,
                                },
                            )
                        })
                        .collect(),
                    Err(error) => {
                        reporter.progress.failed += 1;
                        library_failed = true;
                        reporter.progress.enter_phase(
                            "library",
                            Some(&source_library.name),
                            Some("Library"),
                            format!("批量查询媒体路径失败：{error}"),
                        );
                        reporter.emit().await;
                        break;
                    }
                }
            };

            for (batch_index, source_items) in page.items.chunks(PERSON_ITEM_BATCH_SIZE).enumerate()
            {
                if is_cancelled(cancel_rx) {
                    if library_imported_any {
                        let _ = items::refresh_library_item_counts(&state.db, library_id).await;
                    }
                    return;
                }
                while let Some((art_name, art_result)) = artwork_pipeline.try_recv() {
                    budget.record_item_processed(&mut reporter.progress);
                    if let Err(error) = art_result {
                        reporter.progress.failed += 1;
                        library_failed = true;
                        tracing::warn!(item = %art_name, %error, "Emby import could not import item artwork");
                    }
                }
                if !has_uncached_people(source_items, &import_cache.people) {
                    continue;
                }
                let global_before = start.saturating_add(batch_index * PERSON_ITEM_BATCH_SIZE);
                reporter.progress.enter_phase(
                    "people",
                    Some(&source_library.name),
                    Some("Library"),
                    format_people_progress(&source_library.name, global_before, pass_total),
                );
                reporter.emit().await;
                let people_result = tokio::select! {
                    biased;
                    _ = wait_cancelled(cancel_rx) => {
                        if library_imported_any {
                            let _ = items::refresh_library_item_counts(&state.db, library_id).await;
                        }
                        return;
                    }
                    result = prepare_people(
                        state,
                        source,
                        source_items,
                        source_server_id,
                        &mut import_cache.people,
                    ) => result,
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
                    let global_after = start
                        .saturating_add(((batch_index + 1) * PERSON_ITEM_BATCH_SIZE).min(page_len));
                    reporter.progress.message =
                        format_people_progress(&source_library.name, global_after, pass_total);
                }
                reporter.emit().await;
                last_item_progress = Instant::now();
            }

            for (item_offset, source_item) in page.items.into_iter().enumerate() {
                if is_cancelled(cancel_rx) {
                    if library_imported_any {
                        let _ = items::refresh_library_item_counts(&state.db, library_id).await;
                    }
                    return;
                }
                while let Some((art_name, art_result)) = artwork_pipeline.try_recv() {
                    budget.record_item_processed(&mut reporter.progress);
                    if let Err(error) = art_result {
                        reporter.progress.failed += 1;
                        library_failed = true;
                        tracing::warn!(item = %art_name, %error, "Emby import could not import item artwork");
                    }
                }
                let name =
                    string_field(&source_item, "Name").unwrap_or_else(|| "未命名媒体".into());
                let item_type =
                    string_field(&source_item, "Type").unwrap_or_else(|| "Video".into());
                let global_index = start.saturating_add(item_offset + 1);
                reporter.progress.enter_phase(
                    "metadata",
                    Some(&name),
                    Some(&item_type),
                    format!(
                        "正在导入：{name}（{} / {pass_total}）",
                        global_index.min(pass_total)
                    ),
                );

                let import_outcome: AppResult<Option<(i64, i64)>> = if hierarchy {
                    match hierarchy_target(&source_item, &context) {
                        Some(target_id) => import_source_item(
                            state,
                            &source_item,
                            target_id,
                            None,
                            mappings,
                            source_server_id,
                            &import_cache.people,
                        )
                        .await
                        .map(Some),
                        None => Ok(None),
                    }
                } else {
                    match string_field(&source_item, "Path") {
                        None => Ok(None),
                        Some(source_path) => {
                            let target_path = remap_path(&source_path, mappings);
                            if let Some(existing) = existing_by_path.get(&target_path) {
                                if existing.item_type == "Episode" {
                                    record_episode_hierarchy_context(
                                        &source_item,
                                        existing.series_id,
                                        existing.season_id,
                                        &mut context,
                                    );
                                }
                                import_source_item(
                                    state,
                                    &source_item,
                                    existing.id,
                                    Some(existing.entity_id),
                                    mappings,
                                    source_server_id,
                                    &import_cache.people,
                                )
                                .await
                                .map(Some)
                            } else if !presence_cache
                                .file_exists(Path::new(&target_path), &allowed_roots)
                                .await
                            {
                                Ok(None)
                            } else {
                                let res = import_new_physical_item(
                                    state,
                                    library_id,
                                    &source_item,
                                    &target_path,
                                    &allowed_roots,
                                    mappings,
                                    source_server_id,
                                    &import_cache.people,
                                    &mut context,
                                )
                                .await;
                                if let Ok((version_id, entity_id)) = res {
                                    let (series_id, season_id) = if item_type == "Episode" {
                                        (
                                            string_field(&source_item, "SeriesId").and_then(
                                                |sid| {
                                                    context.source_series_targets.get(&sid).copied()
                                                },
                                            ),
                                            string_field(&source_item, "ParentId")
                                                .and_then(|pid| {
                                                    context.source_season_targets.get(&pid).copied()
                                                })
                                                .or_else(|| {
                                                    string_field(&source_item, "SeriesId").and_then(
                                                        |sid| {
                                                            context
                                                                .source_series_season_targets
                                                                .get(&(
                                                                    sid,
                                                                    i32_field(
                                                                        &source_item,
                                                                        "ParentIndexNumber",
                                                                    ),
                                                                ))
                                                                .copied()
                                                        },
                                                    )
                                                }),
                                        )
                                    } else {
                                        (None, None)
                                    };
                                    existing_by_path.insert(
                                        target_path,
                                        ExistingPhysicalTarget {
                                            id: version_id,
                                            entity_id,
                                            item_type: item_type.clone(),
                                            series_id,
                                            season_id,
                                        },
                                    );
                                }
                                res.map(Some)
                            }
                        }
                    }
                };

                match import_outcome {
                    Ok(Some((surviving_target_id, entity_id))) => {
                        library_imported_any = true;
                        if let Some(source_id) = string_field(&source_item, "Id") {
                            import_cache
                                .source_item_targets
                                .insert(source_id, surviving_target_id);
                        }
                        reporter.progress.imported += 1;
                        reporter.progress.message = format!(
                            "已导入：{name}（{} / {pass_total}）",
                            global_index.min(pass_total)
                        );
                        if !image_descriptors(&source_item).is_empty() {
                            tokio::select! {
                                biased;
                                _ = wait_cancelled(cancel_rx) => {
                                    artwork_pipeline.abort();
                                    if library_imported_any {
                                        let _ = items::refresh_library_item_counts(&state.db, library_id).await;
                                    }
                                    return;
                                }
                                _ = artwork_pipeline.send((source_item, entity_id, name)) => {}
                            }
                        } else {
                            budget.record_item_processed(&mut reporter.progress);
                        }
                        if last_item_progress.elapsed() >= Duration::from_millis(200) {
                            reporter.emit().await;
                            last_item_progress = Instant::now();
                        }
                    }
                    Ok(None) => {
                        reporter.progress.skipped += 1;
                        budget.record_item_processed(&mut reporter.progress);
                        reporter.progress.message =
                            format!("未找到对应的本地媒体文件，已跳过：{name}");
                        if reporter.progress.processed.is_multiple_of(25)
                            || last_item_progress.elapsed() >= Duration::from_millis(200)
                        {
                            reporter.emit().await;
                            last_item_progress = Instant::now();
                        }
                    }
                    Err(error) => {
                        reporter.progress.failed += 1;
                        library_failed = true;
                        reporter.progress.message = format!("导入失败 {name}：{error}");
                        budget.record_item_processed(&mut reporter.progress);
                        reporter.emit().await;
                        last_item_progress = Instant::now();
                    }
                }
            }

            tracing::info!(
                library = %source_library.name,
                include_types,
                start_index = start,
                item_count = page_len,
                elapsed_ms = page_started_at.elapsed().as_millis() as u64,
                "Emby import source page processed"
            );
            last_item_progress = Instant::now();
        }
        if is_cancelled(cancel_rx) {
            if library_imported_any {
                let _ = items::refresh_library_item_counts(&state.db, library_id).await;
            }
            return;
        }
    }

    artwork_pipeline.close_inputs();
    while let Some((name, result)) = tokio::select! {
        biased;
        _ = wait_cancelled(cancel_rx) => None,
        next = artwork_pipeline.recv() => next,
    } {
        budget.record_item_processed(&mut reporter.progress);
        let done = budget.processed_items();
        let total = budget.budgeted_items();
        let had_error = result.is_err();
        let msg = if let Err(error) = result {
            reporter.progress.failed += 1;
            library_failed = true;
            tracing::warn!(item = %name, %error, "Emby import could not import item artwork");
            format!(
                "图片导入失败 {name}（{} / {total}）：{error}",
                done.min(total)
            )
        } else {
            format_artwork_progress(&name, done, total)
        };
        reporter
            .progress
            .enter_phase("artwork", Some(&name), Some("Image"), msg);
        if had_error || done >= total || last_item_progress.elapsed() >= Duration::from_millis(200)
        {
            reporter.emit().await;
            last_item_progress = Instant::now();
        }
    }
    if is_cancelled(cancel_rx) {
        artwork_pipeline.abort();
        if library_imported_any {
            let _ = items::refresh_library_item_counts(&state.db, library_id).await;
        }
        return;
    }
    artwork_pipeline.join().await;

    if let Err(error) = items::refresh_library_item_counts(&state.db, library_id).await {
        tracing::warn!(
            library = %source_library.name,
            library_id,
            %error,
            "Emby import could not refresh library item counts"
        );
    }

    if let Err(error) = import_library_artwork(state, source, source_library, library_id).await {
        reporter.progress.failed += 1;
        library_failed = true;
        reporter.progress.enter_phase(
            "artwork",
            Some(&source_library.name),
            Some("Library"),
            format!("媒体库 {} 的封面导入失败：{}", source_library.name, error),
        );
        tracing::warn!(library = %source_library.name, %error, "Emby import could not import library artwork");
        reporter.emit().await;
    }

    budget.finish(&mut reporter.progress);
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
        reporter.progress.enter_phase(
            "library",
            Some(&source_library.name),
            Some("Library"),
            format!("媒体库 {} 导入完成，但有部分失败", source_library.name),
        );
    } else {
        reporter.progress.summary.libraries.imported += 1;
        if let Err(record_error) =
            import_jobs::mark_library_completed(&state.db, job_id, &source_library.id).await
        {
            tracing::warn!(%job_id, library = %source_library.name, %record_error, "Cannot record completed Emby import library status");
        }
        reporter.progress.enter_phase(
            "library",
            Some(&source_library.name),
            Some("Library"),
            format!("媒体库 {} 导入完成", source_library.name),
        );
    }
    reporter.emit().await;
}

#[allow(clippy::too_many_arguments)]
#[expect(
    clippy::cognitive_complexity,
    reason = "subproject-3: decompose into emby-app"
)]
async fn import_collection_library(
    state: &ApiState,
    source: &SourceEmby,
    source_library: &SourceLibrary,
    source_server_id: &str,
    mappings: &[PathMapping],
    job_id: Uuid,
    source_library_targets: &HashMap<String, i64>,
    import_cache: &mut MigrationImportCache,
    cancel_rx: &mut tokio::sync::watch::Receiver<bool>,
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
    let mut budget = LibraryProgressBudget::new();
    let mut collection_artwork_done = 0usize;

    loop {
        if is_cancelled(cancel_rx) {
            return;
        }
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
        let page_res = tokio::select! {
            biased;
            _ = wait_cancelled(cancel_rx) => return,
            res = source.collection_page(&source_library.item_id, start) => res,
        };
        let page = match page_res {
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
            budget.add_pass_estimate(&mut reporter.progress, est);
            total_added = true;
        }
        if page.items.is_empty() {
            break;
        }
        let page_len = page.items.len();
        let pass_total = tracker
            .expected_total()
            .unwrap_or(start.saturating_add(page_len))
            .max(start.saturating_add(page_len));
        let mut page_artwork = Vec::with_capacity(page_len);
        for source_collection in page.items {
            if is_cancelled(cancel_rx) {
                return;
            }
            let name =
                string_field(&source_collection, "Name").unwrap_or_else(|| "未命名合集".into());
            let Some(source_id) = string_field(&source_collection, "Id") else {
                reporter.progress.failed += 1;
                reporter.progress.summary.collections.failed += 1;
                library_failed = true;
                budget.record_item_processed(&mut reporter.progress);
                reporter.progress.enter_phase(
                    "collection",
                    Some(&name),
                    Some("BoxSet"),
                    format!("合集 {name} 缺少源 ID，已跳过"),
                );
                reporter.emit().await;
                continue;
            };
            reporter.progress.enter_phase(
                "collection",
                Some(&name),
                Some("BoxSet"),
                format!("正在导入合集：{name}"),
            );
            reporter.emit().await;

            let result = async {
                let source_members = tokio::select! {
                    biased;
                    _ = wait_cancelled(cancel_rx) => return Ok(None),
                    res = source.collection_members(&source_id) => res?,
                };
                let mut descriptors = Vec::with_capacity(source_members.len());
                let mut unmatched = 0usize;
                for member in &source_members {
                    match SourceMediaDescriptor::from_value(member) {
                        Some(desc) => descriptors.push(desc),
                        None => unmatched += 1,
                    }
                }
                tokio::select! {
                    biased;
                    _ = wait_cancelled(cancel_rx) => return Ok(None),
                    res = ensure_series_providers(
                        source,
                        &descriptors,
                        &mut import_cache.series_provider_ids,
                    ) => res?,
                }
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
                Ok::<_, AppError>(Some((outcome, unmatched)))
            }
            .await;

            match result {
                Ok(None) => return,
                Ok(Some((outcome, unmatched))) => {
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
                    budget.record_item_processed(&mut reporter.progress);
                    reporter.progress.message = format!("合集 {name} 导入失败：{error}");
                    tracing::warn!(collection = %name, %error, "Emby collection import failed");
                }
            }
            reporter.emit().await;
        }

        let artwork_results = futures_util::stream::iter(page_artwork.into_iter().map(
            |(source_collection, collection_id)| {
                let state = state.clone();
                let source = source.clone();
                let imported_images = Arc::clone(&import_cache.imported_images);
                let name =
                    string_field(&source_collection, "Name").unwrap_or_else(|| "未命名合集".into());
                async move {
                    let result = import_artwork(
                        &state,
                        &source,
                        &source_collection,
                        "Collection",
                        collection_id,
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
        while let Some((name, result)) = tokio::select! {
            biased;
            _ = wait_cancelled(cancel_rx) => None,
            next = artwork_results.next() => next,
        } {
            collection_artwork_done += 1;
            budget.record_item_processed(&mut reporter.progress);
            let msg = if let Err(error) = result {
                reporter.progress.failed += 1;
                reporter.progress.summary.collections.failed += 1;
                library_failed = true;
                tracing::warn!(collection = %name, %error, "Emby import could not import collection artwork");
                format!(
                    "合集图片导入失败 {name}（{} / {pass_total}）：{error}",
                    collection_artwork_done.min(pass_total)
                )
            } else {
                format_collection_artwork_progress(&name, collection_artwork_done, pass_total)
            };
            reporter
                .progress
                .enter_phase("artwork", Some(&name), Some("CollectionImage"), msg);
            reporter.emit().await;
        }

        if is_cancelled(cancel_rx) {
            return;
        }
        if matches!(decision, PageDecision::Done) {
            break;
        }
    }

    budget.finish(&mut reporter.progress);
    if !library_failed {
        reporter.progress.summary.libraries.imported += 1;
        reporter.progress.enter_phase(
            "collection",
            Some(&source_library.name),
            Some("CollectionLibrary"),
            format!("合集 {} 导入完成", source_library.name),
        );
        if let Err(record_error) =
            import_jobs::mark_library_completed(&state.db, job_id, &source_library.id).await
        {
            tracing::warn!(%job_id, library = %source_library.name, %record_error, "Cannot record completed Emby collection library status");
        }
    } else {
        reporter.progress.summary.libraries.failed += 1;
        reporter.progress.enter_phase(
            "collection",
            Some(&source_library.name),
            Some("CollectionLibrary"),
            format!("合集 {} 导入完成，但有部分失败", source_library.name),
        );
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
    source_library_targets: &HashMap<String, i64>,
    user_mapping_by_source: &HashMap<String, Option<Uuid>>,
    extra_user_stages: usize,
    cancel_rx: &tokio::sync::watch::Receiver<bool>,
    reporter: &mut ProgressReporter<'_>,
) -> Vec<ResolvedMigrationUser> {
    let mut resolved_users = Vec::new();
    for source_user in selected_users {
        if is_cancelled(cancel_rx) {
            return resolved_users;
        }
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

async fn begin_user_sync_step(
    reporter: &mut ProgressReporter<'_>,
    phase: &str,
    current_type: &str,
    user_name: &str,
    message: String,
) {
    reporter.progress.phase = phase.into();
    reporter.progress.current_name = Some(user_name.to_owned());
    reporter.progress.current_type = Some(current_type.into());
    reporter.progress.message = message;
    reporter.emit().await;
}

async fn finish_user_sync_step(
    reporter: &mut ProgressReporter<'_>,
    select_summary: impl FnOnce(&mut MigrationSummary) -> &mut ModuleSummary,
    user_name: &str,
    stats: &ModuleSummary,
    result: AppResult<String>,
    err_label: &str,
    warn_msg: &str,
) {
    reporter.progress.imported += stats.imported;
    reporter.progress.skipped += stats.skipped;
    reporter.progress.failed += stats.failed;
    let summary = select_summary(&mut reporter.progress.summary);
    summary.merge_from(stats);
    match result {
        Ok(ok_message) => reporter.progress.message = ok_message,
        Err(error) => {
            reporter.progress.failed += 1;
            summary.failed += 1;
            reporter.progress.message = format!("用户 {user_name} {err_label}：{error}");
            tracing::warn!(user = %user_name, %error, "{warn_msg}");
        }
    }
    reporter.progress.processed += 1;
    reporter.emit().await;
}

#[allow(clippy::too_many_arguments)]
async fn run_user_sync_stages(
    state: &ApiState,
    source: &SourceEmby,
    request: &MigrationRequest,
    resolved_users: &[ResolvedMigrationUser],
    source_server_id: &str,
    mappings: &[PathMapping],
    source_library_targets: &HashMap<String, i64>,
    import_cache: &mut MigrationImportCache,
    cancel_rx: &mut tokio::sync::watch::Receiver<bool>,
    reporter: &mut ProgressReporter<'_>,
) {
    if request.import_user_data {
        for user in resolved_users {
            if is_cancelled(cancel_rx) {
                return;
            }
            begin_user_sync_step(
                reporter,
                "user_data",
                "UserData",
                &user.target_name,
                format!("正在同步观影记录与收藏：{}", user.target_name),
            )
            .await;
            let mut stats = ModuleSummary::default();
            let sync_res = sync_user_data_for_user(
                state,
                source,
                user,
                source_server_id,
                mappings,
                source_library_targets,
                import_cache,
                cancel_rx,
                &mut stats,
            )
            .await;
            if is_cancelled(cancel_rx) {
                return;
            }
            finish_user_sync_step(
                reporter,
                |s| &mut s.user_data,
                &user.target_name,
                &stats,
                sync_res.map(|()| {
                    format!(
                        "观影状态已同步（{}）：合并 {}，待后续匹配 {}，跳过 {}",
                        user.target_name, stats.imported, stats.deferred, stats.skipped
                    )
                }),
                "观影状态同步失败",
                "Emby migration user data sync failed",
            )
            .await;
        }
    }

    if request.import_playlists {
        for user in resolved_users {
            if is_cancelled(cancel_rx) {
                return;
            }
            begin_user_sync_step(
                reporter,
                "playlist",
                "Playlist",
                &user.target_name,
                format!("正在同步播放列表：{}", user.target_name),
            )
            .await;
            let mut stats = ModuleSummary::default();
            let sync_res = sync_playlists_for_user(
                state,
                source,
                user,
                source_server_id,
                mappings,
                source_library_targets,
                request.replace_existing_playlists,
                import_cache,
                cancel_rx,
                &mut stats,
            )
            .await;
            if is_cancelled(cancel_rx) {
                return;
            }
            finish_user_sync_step(
                reporter,
                |s| &mut s.playlists,
                &user.target_name,
                &stats,
                sync_res.map(|()| {
                    format!(
                        "播放列表已同步（{}）：成功 {}，跳过 {}，失败 {}",
                        user.target_name, stats.imported, stats.skipped, stats.failed
                    )
                }),
                "播放列表同步失败",
                "Emby migration playlist sync failed",
            )
            .await;
        }
    }

    if request.import_playback_history {
        let history_days = request.playback_history_days.unwrap_or(90);
        for user in resolved_users {
            if is_cancelled(cancel_rx) {
                return;
            }
            begin_user_sync_step(
                reporter,
                "playback_history",
                "PlaybackHistory",
                &user.target_name,
                format!("正在导入播放统计历史：{}", user.target_name),
            )
            .await;
            let mut stats = ModuleSummary::default();
            let sync_res = sync_playback_history_for_user(
                state,
                source,
                user,
                source_server_id,
                history_days,
                request.source_tz_offset_minutes,
                import_cache,
                cancel_rx,
                &mut stats,
            )
            .await;
            if is_cancelled(cancel_rx) {
                return;
            }
            finish_user_sync_step(
                reporter,
                |s| &mut s.playback_history,
                &user.target_name,
                &stats,
                sync_res.map(|()| {
                    format!(
                        "播放统计历史已导入（{}）：写入/更新 {}，跳过 {}",
                        user.target_name, stats.imported, stats.skipped
                    )
                }),
                "播放统计历史导入失败",
                "Emby migration playback history sync failed",
            )
            .await;
        }
    }
}
