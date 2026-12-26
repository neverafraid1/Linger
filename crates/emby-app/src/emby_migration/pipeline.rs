use super::*;

pub struct PrefetchedSourcePage {
    pub start: usize,
    pub items: Vec<Value>,
    pub expected_total: Option<usize>,
}

impl PrefetchedSourcePage {
    pub(super) fn pass_total(&self) -> usize {
        self.expected_total
            .unwrap_or(0)
            .max(self.start.saturating_add(self.items.len()))
    }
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
}

impl<J, R> Drop for BoundedStreamPipeline<J, R> {
    fn drop(&mut self) {
        self.job_tx.take();
        if let Some(handle) = self.worker_handle.take() {
            handle.abort();
        }
    }
}
