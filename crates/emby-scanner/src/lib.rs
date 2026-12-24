use std::path::Path;

use tokio::io::AsyncWriteExt;

pub mod formats;
pub mod nfo;
pub mod nfo_writer;
pub mod provider_ids;
pub mod scanner;
pub mod watcher;

/// Replace a sidecar by renaming a fully written temporary file in the same directory.
pub async fn atomic_write_bytes(
    path: &Path,
    bytes: &[u8],
    fallback_name: &str,
) -> std::io::Result<()> {
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(fallback_name);
    let temporary_path = path.with_file_name(format!(
        ".{file_name}.linlang-{}.tmp",
        uuid::Uuid::new_v4().simple()
    ));
    let result = async {
        let mut file = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary_path)
            .await?;
        file.write_all(bytes).await?;
        file.flush().await?;
        drop(file);
        tokio::fs::rename(&temporary_path, path).await
    }
    .await;
    if result.is_err() {
        let _ = tokio::fs::remove_file(&temporary_path).await;
    }
    result
}
