use std::io::ErrorKind;
use std::path::{Path, PathBuf};

/// Removes an unpublished temporary file on error, timeout or cancellation.
pub struct TempFileGuard {
    path: Option<PathBuf>,
}

impl TempFileGuard {
    pub fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    pub fn disarm(&mut self) {
        self.path = None;
    }

    pub async fn remove_now(mut self) {
        if let Some(path) = self.path.take() {
            Self::log_removal_error(&path, tokio::fs::remove_file(&path).await);
        }
    }

    fn log_removal_error(path: &Path, result: std::io::Result<()>) {
        if let Err(error) = result
            && error.kind() != ErrorKind::NotFound
        {
            tracing::warn!(path = %path.display(), %error, "Cannot remove temporary file");
        }
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let Some(path) = self.path.take() else {
            return;
        };
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn_blocking(move || {
                // runtime-guard: allow-blocking(spawn_blocking)
                Self::log_removal_error(&path, std::fs::remove_file(&path));
            });
        } else {
            // runtime-guard: allow-blocking(drop-fallback-without-tokio-runtime)
            Self::log_removal_error(&path, std::fs::remove_file(&path));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::TempFileGuard;
    use std::time::Duration;

    #[tokio::test]
    async fn temp_file_guard_remove_now_deletes_file_asynchronously() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pending.tmp");
        tokio::fs::write(&path, b"data").await.unwrap();
        let guard = TempFileGuard::new(path.clone());

        guard.remove_now().await;

        assert!(!tokio::fs::try_exists(&path).await.unwrap());
    }

    #[tokio::test]
    async fn temp_file_guard_drop_inside_tokio_removes_file_off_worker_thread() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pending.tmp");
        tokio::fs::write(&path, b"data").await.unwrap();
        let guard = TempFileGuard::new(path.clone());

        drop(guard);

        tokio::time::timeout(Duration::from_secs(2), async {
            while tokio::fs::try_exists(&path).await.unwrap() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("temporary file still exists two seconds after dropping the guard");
    }
}
