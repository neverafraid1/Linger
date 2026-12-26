use super::*;

/// Persists `emby_import_jobs` progress (including structured `SummaryJson`)
/// BEFORE broadcasting the matching `EmbyMigrationProgress` WebSocket event.
pub(super) struct ProgressReporter<'a> {
    pub(super) state: &'a AppState,
    pub(super) job_id: Uuid,
    pub(super) progress: MigrationProgress,
    pub(super) dirty_libraries: HashSet<i64>,
    pub(super) pending_hierarchy: PendingHierarchy,
    pub(super) completed: bool,
    last_report: Option<(Instant, String)>,
}

impl<'a> ProgressReporter<'a> {
    pub(super) fn new(state: &'a AppState, job_id: Uuid) -> Self {
        Self {
            state,
            job_id,
            progress: MigrationProgress {
                phase: "connect".into(),
                message: "正在读取源 Emby 配置".into(),
                ..Default::default()
            },
            dirty_libraries: HashSet::new(),
            pending_hierarchy: PendingHierarchy::default(),
            completed: false,
            last_report: None,
        }
    }

    pub(super) fn snapshot<'s>(
        &'s self,
        summary_json: &'s Value,
    ) -> import_jobs::ProgressUpdate<'s> {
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

    pub(super) async fn report_progress(&mut self, force: bool) {
        let now = Instant::now();
        if !force && !self.progress.due_for_report(self.last_report.as_ref(), now) {
            return;
        }
        self.last_report = Some((now, self.progress.phase.clone()));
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

    pub(super) fn broadcast(&mut self, summary_json: Value) {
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

    pub(super) async fn fail(&mut self, message: impl Into<String>) {
        self.progress.fail(message);
        self.report_progress(true).await;
    }
}

pub(super) async fn fail_job_and_broadcast(state: &AppState, job_id: Uuid, reason: &str) {
    let reason = sanitized_display(reason, MAX_DETAIL_CHARS);
    if let Err(update_error) = import_jobs::mark_failed(&state.db, job_id, &reason).await {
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
    fn due_for_report(&self, last: Option<&(Instant, String)>, now: Instant) -> bool {
        self.done
            || last.is_none_or(|(time, phase)| {
                phase != &self.phase || now.duration_since(*time) >= Duration::from_millis(200)
            })
    }

    pub(super) fn record_library_failure(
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

    pub(super) fn record_collection_failure(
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

pub(super) enum LibraryStage {
    Media,
    Collections,
}

impl ProgressReporter<'_> {
    pub(super) async fn finish_library(
        &mut self,
        library: &SourceLibrary,
        stage: LibraryStage,
        failed: bool,
    ) {
        let (phase, kind, label, reason) = match stage {
            LibraryStage::Media => (
                "library",
                "Library",
                "媒体库",
                "部分项目未成功导入，可重新导入此媒体库",
            ),
            LibraryStage::Collections => (
                "collection",
                "CollectionLibrary",
                "合集",
                "部分合集或图片未成功导入，可重新导入此媒体库",
            ),
        };
        let job_id = self.job_id;
        let result = if failed {
            self.progress.summary.libraries.failed += 1;
            import_jobs::mark_library_failed(&self.state.db, job_id, &library.id, reason).await
        } else {
            self.progress.summary.libraries.imported += 1;
            import_jobs::mark_library_completed(&self.state.db, job_id, &library.id).await
        };
        if let Err(error) = result {
            tracing::warn!(%job_id, library = %library.name, %error, "Cannot record Emby library outcome");
        }
        let suffix = if failed { "，但有部分失败" } else { "" };
        self.progress.enter_phase(
            phase,
            Some(&library.name),
            Some(kind),
            format!("{label} {} 导入完成{suffix}", library.name),
        );
        self.report_progress(true).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_failures_wait_for_the_interval_but_phase_changes_and_terminal_states_flush() {
        let mut progress = MigrationProgress::default();
        progress.enter_phase("metadata", None, None, "importing");
        let now = Instant::now();
        assert!(progress.due_for_report(None, now));
        let last = (now, progress.phase.clone());
        progress.failed += 1;
        assert!(!progress.due_for_report(Some(&last), now + Duration::from_millis(199)));
        assert!(progress.due_for_report(Some(&last), now + Duration::from_millis(200)));
        progress.enter_phase("artwork", None, None, "artwork");
        assert!(progress.due_for_report(Some(&last), now));
        progress.done = true;
        assert!(progress.due_for_report(Some(&(now, progress.phase.clone())), now));
    }
}
