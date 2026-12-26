use super::*;

#[derive(Clone, Copy)]
pub(super) struct ImportContext<'a> {
    pub(super) state: &'a AppState,
    pub(super) source: &'a SourceEmby,
    pub(super) source_server_id: &'a str,
    pub(super) mappings: &'a [PathMapping],
    pub(super) job_id: Uuid,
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
    reporter.pending_hierarchy.cleanup(&state.db).await;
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
    let display_libraries: Vec<_> = selected_libraries
        .iter()
        .map(|library| {
            (
                &library.id,
                sanitized_display(&library.name, MAX_LABEL_CHARS),
                sanitized_display(&library.collection_type, MAX_LABEL_CHARS),
            )
        })
        .collect();
    let tracked_libraries: Vec<_> = display_libraries
        .iter()
        .map(|(id, name, collection_type)| import_jobs::ImportLibrary {
            source_library_id: id,
            name,
            collection_type,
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
    reporter.progress.set_message(format!(
        "导入完成：成功 {}，跳过 {}，失败 {}",
        reporter.progress.imported, reporter.progress.skipped, reporter.progress.failed
    ));
    if reporter.progress.failed > 0 {
        tracing::warn!(
            imported = reporter.progress.imported,
            skipped = reporter.progress.skipped,
            failed = reporter.progress.failed,
            "Emby import completed with failures"
        );
    }
    reporter.report_progress(true).await;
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
    reporter.report_progress(true).await;

    let Some(source_preview) = import_preview(source, request, cancel_rx, reporter).await else {
        return;
    };
    let Some(mut prepared) =
        prepare_import_job(state, &source_preview, request, job_id, reporter).await
    else {
        return;
    };
    let context = ImportContext {
        state,
        source,
        source_server_id: &source_preview.server_id,
        mappings,
        job_id,
    };
    let mut import_cache = MigrationImportCache::default();

    for source_library in prepared.media_libraries {
        if is_cancelled(cancel_rx) {
            return;
        }
        import_media_library(
            context,
            source_library,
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
            context,
            source_library,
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
