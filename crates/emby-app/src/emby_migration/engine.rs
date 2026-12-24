use super::*;
use crate::library_helpers::validate_library_paths;

/// Persists `emby_import_jobs` progress (including structured `SummaryJson`)
/// BEFORE broadcasting the matching `EmbyMigrationProgress` WebSocket event.
struct ProgressReporter<'a> {
    state: &'a AppState,
    job_id: Uuid,
    progress: MigrationProgress,
    dirty_libraries: HashSet<i64>,
    completed: bool,
}

impl<'a> ProgressReporter<'a> {
    fn new(state: &'a AppState, job_id: Uuid) -> Self {
        Self {
            state,
            job_id,
            progress: MigrationProgress {
                phase: "connect".into(),
                message: "正在读取源 Emby 配置".into(),
                ..Default::default()
            },
            dirty_libraries: HashSet::new(),
            completed: false,
        }
    }

    fn snapshot<'s>(&'s self, summary_json: &'s Value) -> import_jobs::ProgressUpdate<'s> {
        import_jobs::ProgressUpdate {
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
            summary_json: Some(summary_json),
        }
    }

    async fn emit(&mut self) {
        let summary_json =
            serde_json::to_value(&self.progress.summary).unwrap_or_else(|_| json!({}));
        let update = self.snapshot(&summary_json);
        if let Err(error) = import_jobs::update(&self.state.db, self.job_id, update).await {
            tracing::error!(job_id = %self.job_id, %error, "Cannot persist Emby import progress");
            if self.progress.done {
                return;
            }
        }
        self.broadcast(summary_json);
    }

    fn broadcast(&mut self, summary_json: Value) {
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

pub(super) async fn fail_job_and_broadcast(state: &AppState, job_id: Uuid, reason: &str) {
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

pub fn is_cancelled(cancel_rx: &ImportCancellation) -> bool {
    cancel_rx.borrow().is_some()
}

pub async fn wait_cancelled(cancel_rx: &mut ImportCancellation) {
    if cancel_rx.wait_for(Option::is_some).await.is_err() {
        std::future::pending::<()>().await;
    }
}

/// Race an upstream operation against cancellation, including a reason sent
/// before the operation started. Dropping the losing future stops its I/O.
pub async fn until_cancelled<T>(
    cancel_rx: &mut ImportCancellation,
    work: impl Future<Output = T>,
) -> Option<T> {
    tokio::select! {
        biased;
        _ = wait_cancelled(cancel_rx) => None,
        value = work => Some(value),
    }
}

async fn finish_cancelled(reporter: &mut ProgressReporter<'_>, reason: CancelReason) {
    let state = reporter.state;
    let job_id = reporter.job_id;
    reporter.progress.cancel(reason);
    let summary_json =
        serde_json::to_value(&reporter.progress.summary).unwrap_or_else(|_| json!({}));
    let update = reporter.snapshot(&summary_json);
    match import_jobs::finish_cancelled_with_progress(&state.db, job_id, &update).await {
        Ok(true) => reporter.broadcast(summary_json),
        Ok(false) => {}
        Err(error) => {
            tracing::error!(%job_id, %error, "Cannot persist Emby import cancellation");
        }
    }
    for library_id in reporter.dirty_libraries.drain() {
        if let Err(error) = items::refresh_library_item_counts(&state.db, library_id).await {
            tracing::warn!(
                %job_id,
                library_id,
                %error,
                "Cannot refresh counts after Emby import cancellation"
            );
        }
    }
    state.invalidate_all_visible_library_ids().await;
    state.invalidate_media_read_cache().await;
}

async fn begin_import_job(
    state: &AppState,
    job_id: Uuid,
    cancel_rx: &ImportCancellation,
    reporter: &mut ProgressReporter<'_>,
) -> bool {
    let initial_reason = *cancel_rx.borrow();
    if let Some(reason) = initial_reason {
        finish_cancelled(reporter, reason).await;
        return false;
    }
    let started = import_jobs::mark_running(&state.db, job_id).await;
    let start_reason = *cancel_rx.borrow();
    if let Some(reason) = start_reason {
        finish_cancelled(reporter, reason).await;
        return false;
    }
    match started {
        Ok(true) => {}
        Ok(false) => {
            tracing::info!(%job_id, "Emby import job is no longer queued; skipping start");
            return false;
        }
        Err(error) => {
            tracing::error!(%job_id, %error, "Cannot mark Emby import job as running");
            fail_job_and_broadcast(state, job_id, "无法启动后台导入任务").await;
            return false;
        }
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
    true
}

pub(super) async fn run_import_job(
    state: AppState,
    source: SourceEmby,
    request: MigrationRequest,
    mappings: Vec<PathMapping>,
    job_id: Uuid,
    mut cancel_rx: ImportCancellation,
) {
    let mut reporter = ProgressReporter::new(&state, job_id);
    if !begin_import_job(&state, job_id, &cancel_rx, &mut reporter).await {
        return;
    }

    // Manual cancellation uses the existing cooperative cleanup points. During
    // shutdown even a stalled upstream request must yield to the terminal write.
    let mut shutdown_rx = state.subscribe_job_shutdown();
    let forced_shutdown = tokio::select! {
        biased;
        Ok(_) = shutdown_rx.wait_for(|&shutting_down| shutting_down) => true,
        () = execute_import_job(
            &state,
            &source,
            &request,
            &mappings,
            job_id,
            &mut cancel_rx,
            &mut reporter,
        ) => false,
    };
    if forced_shutdown {
        let reason = cancel_rx.borrow().unwrap_or(CancelReason::ServerShutdown);
        finish_cancelled(&mut reporter, reason).await;
        return;
    }

    if !reporter.completed {
        let reason = *cancel_rx.borrow();
        if let Some(reason) = reason {
            finish_cancelled(&mut reporter, reason).await;
            return;
        }
        let error = "后台导入任务意外结束";
        tracing::error!(%job_id, error, "Emby import job ended without completion progress");
        fail_job_and_broadcast(&state, job_id, error).await;
    }
}

async fn import_preview(
    source: &SourceEmby,
    request: &MigrationRequest,
    cancel_rx: &mut ImportCancellation,
    reporter: &mut ProgressReporter<'_>,
) -> Option<MigrationPreview> {
    let preview_result = until_cancelled(cancel_rx, source.preview()).await?;
    let source_preview = match preview_result {
        Ok(preview) => preview,
        Err(error) => {
            tracing::warn!(error = %error, "Emby import could not reconnect to source server");
            reporter.fail(error.to_string()).await;
            return None;
        }
    };
    let own_id = &reporter.state.config.server_id;
    if let Err(error) = reject_self_source_server(&source_preview.server_id, own_id) {
        reporter.fail(error.to_string()).await;
        return None;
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
        return None;
    }
    Some(source_preview)
}

struct PreparedImportJob<'a> {
    media_libraries: Vec<&'a SourceLibrary>,
    collection_libraries: Vec<&'a SourceLibrary>,
    selected_users: Vec<&'a SourceUser>,
    user_mapping_by_source: HashMap<String, Option<Uuid>>,
    extra_user_stages: usize,
    source_library_targets: HashMap<String, i64>,
}

async fn validate_import_job_selection<'a>(
    state: &AppState,
    source_preview: &'a MigrationPreview,
    request: &MigrationRequest,
    reporter: &mut ProgressReporter<'_>,
) -> Option<(
    Vec<&'a SourceLibrary>,
    Vec<&'a SourceUser>,
    HashMap<String, Option<Uuid>>,
)> {
    let selected_libraries = select_libraries(source_preview, request);
    let selected_users = select_users(source_preview, request);
    if let Err(error) = validate_selection(
        source_preview,
        request,
        &selected_libraries,
        &selected_users,
    ) {
        tracing::warn!(error = %error, "Emby import source selection is no longer valid");
        reporter.fail(error.to_string()).await;
        return None;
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
        return None;
    }
    Some((selected_libraries, selected_users, user_mapping_by_source))
}

async fn prepare_import_job<'a>(
    state: &AppState,
    source_preview: &'a MigrationPreview,
    request: &MigrationRequest,
    job_id: Uuid,
    reporter: &mut ProgressReporter<'_>,
) -> Option<PreparedImportJob<'a>> {
    let (selected_libraries, selected_users, user_mapping_by_source) =
        validate_import_job_selection(state, source_preview, request, reporter).await?;

    let extra_user_stages = UserSyncStage::enabled(request).count();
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
        return None;
    }
    reporter.progress.total =
        selected_libraries.len() + selected_users.len() * (1 + extra_user_stages);

    let (collection_libraries, media_libraries): (Vec<_>, Vec<_>) = selected_libraries
        .into_iter()
        .partition(|library| library.collection_type == "boxsets");

    let source_library_targets = match imported_library_id_map(state, &source_preview.server_id)
        .await
    {
        Ok(map) => map,
        Err(error) => {
            tracing::warn!(error = %error, "Emby import could not load existing library mappings");
            reporter.fail(error.to_string()).await;
            return None;
        }
    };

    Some(PreparedImportJob {
        media_libraries,
        collection_libraries,
        selected_users,
        user_mapping_by_source,
        extra_user_stages,
        source_library_targets,
    })
}

async fn finish_import_job(state: &AppState, reporter: &mut ProgressReporter<'_>) {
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

async fn execute_import_job(
    state: &AppState,
    source: &SourceEmby,
    request: &MigrationRequest,
    mappings: &[PathMapping],
    job_id: Uuid,
    cancel_rx: &mut ImportCancellation,
    reporter: &mut ProgressReporter<'_>,
) {
    reporter.emit().await;

    let Some(source_preview) = import_preview(source, request, cancel_rx, reporter).await else {
        return;
    };
    let Some(mut prepared) =
        prepare_import_job(state, &source_preview, request, job_id, reporter).await
    else {
        return;
    };
    let mut import_cache = MigrationImportCache::default();

    for source_library in prepared.media_libraries {
        if is_cancelled(cancel_rx) {
            return;
        }
        import_media_library(
            state,
            source,
            source_library,
            &source_preview.server_id,
            mappings,
            job_id,
            &mut prepared.source_library_targets,
            &mut import_cache,
            cancel_rx,
            reporter,
        )
        .await;
    }

    for source_library in prepared.collection_libraries {
        if is_cancelled(cancel_rx) {
            return;
        }
        import_collection_library(
            state,
            source,
            source_library,
            &source_preview.server_id,
            mappings,
            job_id,
            &prepared.source_library_targets,
            &mut import_cache,
            cancel_rx,
            reporter,
        )
        .await;
    }

    if is_cancelled(cancel_rx) {
        return;
    }
    let resolved_users = import_users_stage(
        state,
        source,
        &prepared.selected_users,
        &source_preview.server_id,
        &prepared.source_library_targets,
        &prepared.user_mapping_by_source,
        prepared.extra_user_stages,
        cancel_rx,
        reporter,
    )
    .await;
    if is_cancelled(cancel_rx) {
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
            &prepared.source_library_targets,
            &mut import_cache,
            cancel_rx,
            reporter,
        )
        .await;
        if is_cancelled(cancel_rx) {
            return;
        }
    }

    finish_import_job(state, reporter).await;
}

/// Tracks a library's reserved `1` placeholder slot in `MigrationProgress.total`
/// so each real item is counted once (no 2x metadata+artwork doubling and no `+1`
/// library inflation once items are discovered), while empty libraries still
/// consume their single reserved slot on completion.
#[derive(Default)]
pub struct LibraryProgressBudget {
    reserved_consumed: bool,
    budgeted_items: usize,
    processed_items: usize,
}

impl LibraryProgressBudget {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_pass_estimate(&mut self, progress: &mut MigrationProgress, est: usize) {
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

    pub fn record_item_processed(&mut self, progress: &mut MigrationProgress) {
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

    pub fn finish(&mut self, progress: &mut MigrationProgress) {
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

pub struct PrefetchedSourcePage {
    pub start: usize,
    pub items: Vec<Value>,
    pub expected_total: Option<usize>,
}

/// Streams Emby pages through a bounded `cap = 1` channel so network fetches
/// for page `N + 1` overlap with processing page `N` while keeping memory
/// strictly bounded.
pub fn spawn_source_page_stream(
    source: SourceEmby,
    library_item_id: String,
    library_name: String,
    include_types: &'static str,
    mut cancel_rx: ImportCancellation,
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
            let query = source.item_page(&library_item_id, include_types, start);
            let Some(page_res) = until_cancelled(&mut cancel_rx, query).await else {
                break;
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
            let send = tx.send(Ok(PrefetchedSourcePage {
                start,
                items: page.items,
                expected_total,
            }));
            if !matches!(until_cancelled(&mut cancel_rx, send).await, Some(Ok(()))) || done {
                break;
            }
        }
    });
    rx
}

/// Bounded producer-consumer worker pool backed by `buffer_unordered` so
/// artwork downloads stream concurrently alongside metadata writes without
/// unbounded memory growth or channel deadlocks.
pub struct BoundedStreamPipeline<J, R> {
    job_tx: Option<tokio::sync::mpsc::Sender<J>>,
    done_rx: tokio::sync::mpsc::UnboundedReceiver<R>,
    worker_handle: Option<tokio::task::JoinHandle<()>>,
}

impl<J, R> BoundedStreamPipeline<J, R>
where
    J: Send + 'static,
    R: Send + 'static,
{
    pub fn spawn<F, Fut>(concurrency: usize, buffer: usize, worker: F) -> Self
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

    pub async fn send(&self, job: J) {
        if let Some(tx) = &self.job_tx {
            let _ = tx.send(job).await;
        }
    }

    pub fn try_recv(&mut self) -> Option<R> {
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

    pub async fn finish<F>(&mut self, mut on_result: F)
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

pub fn format_people_progress(library_name: &str, done: usize, total: usize) -> String {
    format!(
        "正在准备媒体库 {library_name} 的人物资料：{} / {total}",
        done.min(total)
    )
}

pub fn format_artwork_progress(name: &str, done: usize, total: usize) -> String {
    format!("正在导入媒体图片：{} / {total}（{name}）", done.min(total))
}

pub(super) fn format_collection_artwork_progress(name: &str, done: usize, total: usize) -> String {
    format!("正在导入合集图片：{} / {total}（{name}）", done.min(total))
}

impl MigrationProgress {
    fn record_library_failure(
        &mut self,
        stage: &str,
        library: &SourceLibrary,
        error: impl ToString,
    ) {
        self.failed += 1;
        self.record_failure_detail(
            stage,
            Some(&library.name),
            &library.name,
            Some("Library"),
            None,
            error,
        );
    }

    fn record_collection_failure(
        &mut self,
        stage: &str,
        library: &SourceLibrary,
        name: &str,
        item_type: &str,
        error: impl ToString,
    ) {
        self.failed += 1;
        self.summary.collections.failed += 1;
        self.record_failure_detail(
            stage,
            Some(&library.name),
            name,
            Some(item_type),
            None,
            error,
        );
    }
}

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
    reporter.progress.message = progress_message;
    if let Err(record_error) =
        import_jobs::mark_library_failed(&state.db, job_id, &source_library.id, db_reason).await
    {
        tracing::warn!(%job_id, library = %source_library.name, %record_error, "Cannot record failed Emby import library status");
    }
    reporter.emit().await;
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

impl MediaTarget<'_> {
    async fn import_item(
        &mut self,
        item: &Value,
        info: &MediaItemInfo,
        hierarchy: bool,
        existing_by_path: &mut HashMap<String, ExistingPhysicalTarget>,
        people: &PersonImportCache,
    ) -> AppResult<Option<(i64, i64)>> {
        let target = if hierarchy {
            let Some(id) = hierarchy_target(item, &self.context) else {
                return Ok(None);
            };
            // Keep the mapping for later collection and user imports without
            // updating a locked sibling as if it were a direct match.
            if let Some(&entity_id) = self.context.preserved_locked_hierarchy_targets.get(&id) {
                return Ok(Some((id, entity_id)));
            }
            MetadataTarget {
                id,
                entity_id: None,
                season_number: None,
            }
        } else {
            let Some(path) = info.path.as_deref() else {
                return Ok(None);
            };
            let Some(existing) = existing_by_path.get(path) else {
                return self.import_new(item, path, existing_by_path, people).await;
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
                entity_id: Some(existing.entity_id),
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
    ) -> AppResult<Option<(i64, i64)>> {
        if !self
            .presence_cache
            .file_exists(Path::new(path), &self.allowed_roots)
            .await
        {
            return Ok(None);
        }
        let target = import_new_physical_item(
            self.state,
            self.library_id,
            item,
            path,
            &self.allowed_roots,
            self.mappings,
            self.source_server_id,
            people,
            &mut self.context,
        )
        .await?;
        let ids = (target.id, target.entity_id);
        existing_by_path.insert(path.to_owned(), target);
        Ok(Some(ids))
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
    reporter.progress.phase = "library".into();
    reporter.progress.current_name = Some(source_library.name.clone());
    reporter.progress.current_type = Some("Library".into());
    reporter.progress.message = format!("正在准备媒体库：{}", source_library.name);
    reporter.emit().await;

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
    last_progress: Instant,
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
            tracing::warn!(item = %item.name, %error, "Emby import could not import item artwork");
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
            if result.is_err()
                || done >= total
                || self.last_progress.elapsed() >= Duration::from_millis(200)
            {
                reporter.emit().await;
                self.last_progress = Instant::now();
            }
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
                reporter.emit().await;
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

    async fn existing_targets(
        &mut self,
        target: &MediaTarget<'_>,
        page: &PrefetchedSourcePage,
        hierarchy: bool,
        reporter: &mut ProgressReporter<'_>,
    ) -> Option<HashMap<String, ExistingPhysicalTarget>> {
        if hierarchy {
            return Some(HashMap::new());
        }
        let paths: Vec<String> = page
            .items
            .iter()
            .filter_map(|item| string_field(item, "Path"))
            .map(|path| remap_path(&path, target.mappings))
            .collect();
        let db = &target.state.db;
        match items::get_scanner_items_by_paths(db, target.library_id, &paths).await {
            Ok(rows) => Some(
                rows.into_iter()
                    .map(|row| {
                        let existing = ExistingPhysicalTarget {
                            id: row.id,
                            entity_id: row.entity_id,
                            item_type: row.r#type,
                            series_id: row.series_id,
                            season_id: row.season_id,
                        };
                        (row.path, existing)
                    })
                    .collect(),
            ),
            Err(error) => {
                self.failed = true;
                reporter
                    .progress
                    .record_library_failure("library", self.library, &error);
                reporter.progress.enter_phase(
                    "library",
                    Some(&self.library.name),
                    Some("Library"),
                    format!("批量查询媒体路径失败：{error}"),
                );
                reporter.emit().await;
                None
            }
        }
    }

    async fn prepare_page_people(
        &mut self,
        source: &SourceEmby,
        page: &PrefetchedSourcePage,
        pass_total: usize,
        people: &mut PersonImportCache,
        cancel_rx: &mut ImportCancellation,
        reporter: &mut ProgressReporter<'_>,
    ) {
        let start = page.start;
        let page_len = page.items.len();
        for (batch_index, source_items) in page.items.chunks(PERSON_ITEM_BATCH_SIZE).enumerate() {
            if is_cancelled(cancel_rx) {
                return;
            }
            self.collect_artwork(&mut reporter.progress);
            if !has_uncached_people(source_items, people) {
                continue;
            }
            let global_before = start.saturating_add(batch_index * PERSON_ITEM_BATCH_SIZE);
            reporter.progress.enter_phase(
                "people",
                Some(&self.library.name),
                Some("Library"),
                format_people_progress(&self.library.name, global_before, pass_total),
            );
            reporter.emit().await;
            let prepare =
                prepare_people(reporter.state, source, source_items, self.server_id, people);
            let Some(people_result) = until_cancelled(cancel_rx, prepare).await else {
                return;
            };
            if let Err(error) = people_result {
                reporter
                    .progress
                    .record_library_failure("people", self.library, &error);
                self.failed = true;
                reporter.progress.message = format!(
                    "媒体库 {} 的人物资料批量导入失败：{}",
                    self.library.name, error
                );
                tracing::warn!(
                    library = %self.library.name,
                    start_index = start,
                    %error,
                    "Emby import could not prepare people for a source page"
                );
            } else {
                let global_after = start
                    .saturating_add(((batch_index + 1) * PERSON_ITEM_BATCH_SIZE).min(page_len));
                reporter.progress.message =
                    format_people_progress(&self.library.name, global_after, pass_total);
            }
            reporter.emit().await;
            self.last_progress = Instant::now();
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn import_media_page_item(
    target: &mut MediaTarget<'_>,
    progress: &mut MediaLibraryProgress<'_>,
    import_cache: &mut MigrationImportCache,
    existing_by_path: &mut HashMap<String, ExistingPhysicalTarget>,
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
            existing_by_path,
            &import_cache.people,
        )
        .await;
    match import_outcome {
        Ok(Some((surviving_target_id, entity_id))) => {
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
            let preserved = hierarchy
                && target
                    .context
                    .preserved_locked_hierarchy_targets
                    .contains_key(&surviving_target_id);
            if preserved || image_descriptors(&source_item).is_empty() {
                progress
                    .budget
                    .record_item_processed(&mut reporter.progress);
            } else {
                let send = progress.artwork.send((source_item, entity_id, info));
                if until_cancelled(cancel_rx, send).await.is_none() {
                    return false;
                }
            }
            if progress.last_progress.elapsed() >= Duration::from_millis(200) {
                reporter.emit().await;
                progress.last_progress = Instant::now();
            }
        }
        Ok(None) => {
            reporter.progress.skipped += 1;
            progress
                .budget
                .record_item_processed(&mut reporter.progress);
            reporter.progress.message = format!("未找到对应的本地媒体文件，已跳过：{name}");
            if reporter.progress.processed.is_multiple_of(25)
                || progress.last_progress.elapsed() >= Duration::from_millis(200)
            {
                reporter.emit().await;
                progress.last_progress = Instant::now();
            }
        }
        Err(error) => {
            progress.record_item_failure(&mut reporter.progress, "metadata", &info, &error);
            reporter.progress.message = format!("导入失败 {name}：{error}");
            progress
                .budget
                .record_item_processed(&mut reporter.progress);
            reporter.emit().await;
            progress.last_progress = Instant::now();
        }
    }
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
    let pass_total = page
        .expected_total
        .unwrap_or(0)
        .max(start.saturating_add(page_len));
    let page_started_at = Instant::now();
    let Some(mut existing_by_path) = progress
        .existing_targets(target, &page, hierarchy, reporter)
        .await
    else {
        return false;
    };
    // Only folders receiving metadata need cast lookups. Keep the full page
    // for progress accounting and source-to-target mappings.
    let people_page = hierarchy.then(|| PrefetchedSourcePage {
        start,
        items: page
            .items
            .iter()
            .filter(|item| {
                hierarchy_target(item, &target.context).is_some_and(|id| {
                    !target
                        .context
                        .preserved_locked_hierarchy_targets
                        .contains_key(&id)
                })
            })
            .filter_map(|item| item.get("People"))
            .map(|people| json!({ "People": people }))
            .collect(),
        expected_total: page.expected_total,
    });
    progress
        .prepare_page_people(
            source,
            people_page.as_ref().unwrap_or(&page),
            pass_total,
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
                &mut existing_by_path,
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
    progress.last_progress = Instant::now();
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
    // Release the lookup copies now that all local episodes have been linked.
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

#[allow(clippy::too_many_arguments)]
async fn import_media_library(
    state: &AppState,
    source: &SourceEmby,
    source_library: &SourceLibrary,
    source_server_id: &str,
    mappings: &[PathMapping],
    job_id: Uuid,
    source_library_targets: &mut HashMap<String, i64>,
    import_cache: &mut MigrationImportCache,
    cancel_rx: &mut ImportCancellation,
    reporter: &mut ProgressReporter<'_>,
) {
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
        last_progress: Instant::now() - Duration::from_secs(1),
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

async fn record_media_library_outcome(
    source_library: &SourceLibrary,
    library_failed: bool,
    reporter: &mut ProgressReporter<'_>,
) {
    let state = reporter.state;
    let job_id = reporter.job_id;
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
        reporter.emit().await;
    }

    record_media_library_outcome(source_library, library_failed, reporter).await;
}

async fn next_collection_page(
    source: &SourceEmby,
    library: &SourceLibrary,
    tracker: &mut PageTracker,
) -> Result<(usize, SourcePage, PageDecision), String> {
    let start = tracker
        .next_start()
        .map_err(|error| format!("合集列表分页失败：{error}"))?;
    let page = source
        .collection_page(&library.item_id, start)
        .await
        .map_err(|error| {
            tracing::warn!(
                library = %library.name,
                start_index = start,
                %error,
                "Emby import could not read a collection page"
            );
            format!("合集列表读取失败：{error}")
        })?;
    let decision = tracker
        .record_page(&page.items, page.total)
        .map_err(|error| format!("合集列表分页异常：{error}"))?;
    Ok((start, page, decision))
}

async fn collection_members_for_import(
    source: &SourceEmby,
    source_id: &str,
    cache: &mut MigrationImportCache,
) -> AppResult<(Vec<SourceMediaDescriptor>, usize)> {
    let members = source.collection_members(source_id).await?;
    let descriptors: Vec<_> = members
        .iter()
        .filter_map(SourceMediaDescriptor::from_value)
        .collect();
    let unmatched = members.len() - descriptors.len();
    ensure_series_providers(source, &descriptors, &mut cache.series_provider_ids).await?;
    Ok((descriptors, unmatched))
}

#[allow(clippy::too_many_arguments)]
async fn import_single_collection(
    source_library: &SourceLibrary,
    source: &SourceEmby,
    source_collection: Value,
    source_server_id: &str,
    mappings: &[PathMapping],
    source_library_targets: &HashMap<String, i64>,
    import_cache: &mut MigrationImportCache,
    budget: &mut LibraryProgressBudget,
    library_failed: &mut bool,
    page_artwork: &mut Vec<(Value, i64)>,
    cancel_rx: &mut ImportCancellation,
    reporter: &mut ProgressReporter<'_>,
) -> bool {
    let state = reporter.state;
    let name = string_field(&source_collection, "Name").unwrap_or_else(|| "未命名合集".into());
    let Some(source_id) = string_field(&source_collection, "Id") else {
        reporter.progress.record_collection_failure(
            "collection",
            source_library,
            &name,
            "BoxSet",
            "合集缺少源 ID",
        );
        *library_failed = true;
        budget.record_item_processed(&mut reporter.progress);
        reporter.progress.enter_phase(
            "collection",
            Some(&name),
            Some("BoxSet"),
            format!("合集 {name} 缺少源 ID，已跳过"),
        );
        reporter.emit().await;
        return true;
    };
    reporter.progress.enter_phase(
        "collection",
        Some(&name),
        Some("BoxSet"),
        format!("正在导入合集：{name}"),
    );
    reporter.emit().await;

    let result = async {
        let members = collection_members_for_import(source, &source_id, import_cache);
        let Some((descriptors, mut unmatched)) =
            until_cancelled(cancel_rx, members).await.transpose()?
        else {
            return Ok(None);
        };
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
        Ok(None) => return false,
        Ok(Some((outcome, unmatched))) => {
            let collection_id = outcome.id();
            import_cache
                .source_collection_targets
                .insert(source_id, collection_id);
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
                        format!("已导入合集：{name}（{member_count} 部，{unmatched} 部未匹配）")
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
            reporter.progress.record_collection_failure(
                "collection",
                source_library,
                &name,
                "BoxSet",
                &error,
            );
            *library_failed = true;
            budget.record_item_processed(&mut reporter.progress);
            reporter.progress.message = format!("合集 {name} 导入失败：{error}");
            tracing::warn!(collection = %name, %error, "Emby collection import failed");
        }
    }
    reporter.emit().await;
    true
}

#[allow(clippy::too_many_arguments)]
async fn import_collection_page_artwork(
    source_library: &SourceLibrary,
    source: &SourceEmby,
    page_artwork: Vec<(Value, i64)>,
    imported_images: &Arc<ImportedImageCache>,
    pass_total: usize,
    collection_artwork_done: &mut usize,
    budget: &mut LibraryProgressBudget,
    library_failed: &mut bool,
    cancel_rx: &mut ImportCancellation,
    reporter: &mut ProgressReporter<'_>,
) {
    let state = reporter.state;
    let artwork_results = futures_util::stream::iter(page_artwork.into_iter().map(
        |(source_collection, collection_id)| {
            let state = state.clone();
            let source = source.clone();
            let imported_images = Arc::clone(imported_images);
            let name =
                string_field(&source_collection, "Name").unwrap_or_else(|| "未命名合集".into());
            async move {
                let result = import_artwork(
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
    while let Some(Some((name, result))) = until_cancelled(cancel_rx, artwork_results.next()).await
    {
        *collection_artwork_done += 1;
        budget.record_item_processed(&mut reporter.progress);
        let msg = if let Err(error) = result {
            reporter.progress.record_collection_failure(
                "artwork",
                source_library,
                &name,
                "Collection",
                &error,
            );
            *library_failed = true;
            tracing::warn!(collection = %name, %error, "Emby import could not import collection artwork");
            format!(
                "合集图片导入失败 {name}（{} / {pass_total}）：{error}",
                (*collection_artwork_done).min(pass_total)
            )
        } else {
            format_collection_artwork_progress(&name, *collection_artwork_done, pass_total)
        };
        reporter
            .progress
            .enter_phase("artwork", Some(&name), Some("CollectionImage"), msg);
        reporter.emit().await;
    }
}

#[allow(clippy::too_many_arguments)]
async fn import_collection_library(
    state: &AppState,
    source: &SourceEmby,
    source_library: &SourceLibrary,
    source_server_id: &str,
    mappings: &[PathMapping],
    job_id: Uuid,
    source_library_targets: &HashMap<String, i64>,
    import_cache: &mut MigrationImportCache,
    cancel_rx: &mut ImportCancellation,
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
        let fetch = next_collection_page(source, source_library, &mut tracker);
        let Some(result) = until_cancelled(cancel_rx, fetch).await else {
            return;
        };
        let (start, page, decision) = match result {
            Ok(page) => page,
            Err(message) => {
                reporter.progress.record_collection_failure(
                    "collection",
                    source_library,
                    &source_library.name,
                    "CollectionLibrary",
                    &message,
                );
                library_failed = true;
                reporter.progress.message = message;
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
            if is_cancelled(cancel_rx)
                || !import_single_collection(
                    source_library,
                    source,
                    source_collection,
                    source_server_id,
                    mappings,
                    source_library_targets,
                    import_cache,
                    &mut budget,
                    &mut library_failed,
                    &mut page_artwork,
                    cancel_rx,
                    reporter,
                )
                .await
            {
                return;
            }
        }

        import_collection_page_artwork(
            source_library,
            source,
            page_artwork,
            &import_cache.imported_images,
            pass_total,
            &mut collection_artwork_done,
            &mut budget,
            &mut library_failed,
            cancel_rx,
            reporter,
        )
        .await;

        if is_cancelled(cancel_rx) {
            return;
        }
        if matches!(decision, PageDecision::Done) {
            break;
        }
    }

    budget.finish(&mut reporter.progress);
    finish_collection_library(reporter, source_library, library_failed).await;
}

async fn finish_collection_library(
    reporter: &mut ProgressReporter<'_>,
    source_library: &SourceLibrary,
    library_failed: bool,
) {
    let state = reporter.state;
    let job_id = reporter.job_id;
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
    state: &AppState,
    source: &SourceEmby,
    selected_users: &[&SourceUser],
    source_server_id: &str,
    source_library_targets: &HashMap<String, i64>,
    user_mapping_by_source: &HashMap<String, Option<Uuid>>,
    extra_user_stages: usize,
    cancel_rx: &mut ImportCancellation,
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
            cancel_rx,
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
                reporter.progress.record_failure_detail(
                    "user",
                    None,
                    &source_user.name,
                    Some("User"),
                    None,
                    &error,
                );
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

impl UserSyncStage {
    fn enabled(request: &MigrationRequest) -> impl Iterator<Item = Self> {
        [
            request.import_user_data.then_some(Self::UserData),
            request.import_playlists.then_some(Self::Playlists),
            request
                .import_playback_history
                .then_some(Self::PlaybackHistory),
        ]
        .into_iter()
        .flatten()
    }

    async fn begin(self, reporter: &mut ProgressReporter<'_>, user_name: &str) {
        let (current_type, message) = match self {
            Self::UserData => ("UserData", "正在同步观影记录与收藏"),
            Self::Playlists => ("Playlist", "正在同步播放列表"),
            Self::PlaybackHistory => ("PlaybackHistory", "正在导入播放统计历史"),
        };
        reporter.progress.phase = self.phase().into();
        reporter.progress.current_name = Some(user_name.to_owned());
        reporter.progress.current_type = Some(current_type.into());
        reporter.progress.message = format!("{message}：{user_name}");
        reporter.emit().await;
    }

    async fn finish(
        self,
        reporter: &mut ProgressReporter<'_>,
        user_name: &str,
        result: AppResult<ModuleSummary>,
    ) {
        reporter.progress.message = match result {
            Ok(stats) => match self {
                Self::UserData => format!(
                    "观影状态已同步（{user_name}）：合并 {}，待后续匹配 {}，跳过 {}",
                    stats.imported, stats.deferred, stats.skipped
                ),
                Self::Playlists => format!(
                    "播放列表已同步（{user_name}）：成功 {}，跳过 {}，失败 {}",
                    stats.imported, stats.skipped, stats.failed
                ),
                Self::PlaybackHistory => format!(
                    "播放统计历史已导入（{user_name}）：写入/更新 {}，跳过 {}",
                    stats.imported, stats.skipped
                ),
            },
            Err(error) => {
                let (err_label, warn_msg) = match self {
                    Self::UserData => ("观影状态同步失败", "Emby migration user data sync failed"),
                    Self::Playlists => ("播放列表同步失败", "Emby migration playlist sync failed"),
                    Self::PlaybackHistory => (
                        "播放统计历史导入失败",
                        "Emby migration playback history sync failed",
                    ),
                };
                tracing::warn!(user = %user_name, %error, "{warn_msg}");
                format!("用户 {user_name} {err_label}：{error}")
            }
        };
        reporter.progress.processed += 1;
        reporter.emit().await;
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_user_sync_stages(
    state: &AppState,
    source: &SourceEmby,
    request: &MigrationRequest,
    resolved_users: &[ResolvedMigrationUser],
    source_server_id: &str,
    mappings: &[PathMapping],
    source_library_targets: &HashMap<String, i64>,
    import_cache: &mut MigrationImportCache,
    cancel_rx: &mut ImportCancellation,
    reporter: &mut ProgressReporter<'_>,
) {
    for stage in UserSyncStage::enabled(request) {
        for user in resolved_users {
            if is_cancelled(cancel_rx) {
                return;
            }
            stage.begin(reporter, &user.target_name).await;
            let mut stats = UserSyncProgress::new(&mut reporter.progress, stage, &user.target_name);
            let sync_res = match stage {
                UserSyncStage::UserData => {
                    sync_user_data_for_user(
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
                    .await
                }
                UserSyncStage::Playlists => {
                    sync_playlists_for_user(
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
                    .await
                }
                UserSyncStage::PlaybackHistory => {
                    sync_playback_history_for_user(
                        state,
                        source,
                        user,
                        source_server_id,
                        request.playback_history_days.unwrap_or(90),
                        request.source_tz_offset_minutes,
                        import_cache,
                        cancel_rx,
                        &mut stats,
                    )
                    .await
                }
            };
            if is_cancelled(cancel_rx) {
                return;
            }
            let result = stats.finish(sync_res);
            stage.finish(reporter, &user.target_name, result).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn metadata_and_collected_artwork_errors_keep_the_remapped_item_identity() {
        let library = source_library(&json!({"Id": "tv", "Name": "TV"})).unwrap();
        let mut media = MediaLibraryProgress {
            library: &library,
            server_id: "source",
            failed: false,
            last_progress: Instant::now(),
            budget: LibraryProgressBudget::new(),
            artwork: ArtworkPipeline::spawn(1, 1, |(_, _, info)| async move {
                (info, Err(AppError::BadGateway("corrupt image".into())))
            }),
        };
        let item = json!({"Type": "Episode", "Name": "Pilot", "Path": "/source/ep.mkv"});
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
            assert_eq!(failure.item_name, "Pilot");
            assert_eq!(failure.item_type.as_deref(), Some("Episode"));
            assert_eq!(failure.path.as_deref(), Some("/local/ep.mkv"));
            assert!(!failure.error.is_empty());
        }
    }
}
