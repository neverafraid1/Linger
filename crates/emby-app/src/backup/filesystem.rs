use super::*;

pub(super) async fn ensure_no_symlinks(root: &Path) -> AppResult<()> {
    let mut pending = vec![root.to_owned()];
    while let Some(directory) = pending.pop() {
        let mut entries = tokio::fs::read_dir(&directory).await?;
        while let Some(entry) = entries.next_entry().await? {
            let kind = entry.file_type().await?;
            if kind.is_symlink() {
                return Err(AppError::ValidationError(
                    "Backup archive contains symbolic links".into(),
                ));
            }
            if kind.is_dir() {
                pending.push(entry.path());
            } else if !kind.is_file() {
                return Err(AppError::ValidationError(
                    "Backup archive contains unsupported file types".into(),
                ));
            }
        }
    }
    Ok(())
}

/// Only new archives have limits. Recovery copies must preserve the entire
/// previous tree even if it is larger than the incoming archive. During online
/// backup of `cache`, transient files/subdirectories that disappear concurrently
/// with `ErrorKind::NotFound` are skipped at `debug!` instead of aborting.
pub(super) async fn copy_directory(
    source: &Path,
    destination: &Path,
    mut limits: Option<&mut ArchiveLimits>,
    allow_transient_missing: bool,
) -> AppResult<()> {
    let mut pending = vec![(source.to_owned(), destination.to_owned())];
    while let Some((from, to)) = pending.pop() {
        let mut entries = match tokio::fs::read_dir(&from).await {
            Ok(entries) => entries,
            Err(error)
                if allow_transient_missing
                    && from != source
                    && error.kind() == std::io::ErrorKind::NotFound =>
            {
                debug!(
                    path = %from.display(),
                    "Skipping transient cache directory removed during online backup"
                );
                continue;
            }
            Err(error) => return Err(error.into()),
        };
        if let Some(budget) = limits.as_deref_mut() {
            budget.record_entry(0)?;
        }
        tokio::fs::create_dir_all(&to).await?;
        while let Some(entry) = entries.next_entry().await? {
            copy_directory_entry(
                entry,
                &to,
                &mut pending,
                limits.as_deref_mut(),
                allow_transient_missing,
            )
            .await?;
        }
    }
    Ok(())
}

async fn copy_directory_entry(
    entry: tokio::fs::DirEntry,
    to: &Path,
    pending: &mut Vec<(PathBuf, PathBuf)>,
    mut limits: Option<&mut ArchiveLimits>,
    allow_transient_missing: bool,
) -> AppResult<()> {
    let entry_path = entry.path();
    let kind = match entry.file_type().await {
        Ok(kind) => kind,
        Err(error) if allow_transient_missing && error.kind() == std::io::ErrorKind::NotFound => {
            debug!(
                path = %entry_path.display(),
                "Skipping transient cache file removed during online backup"
            );
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };
    let destination = to.join(entry.file_name());
    if kind.is_dir() {
        pending.push((entry_path, destination));
        return Ok(());
    }
    if !kind.is_file() {
        return Err(AppError::ValidationError(format!(
            "Cannot snapshot unsupported file {}",
            entry_path.display()
        )));
    }
    let recorded_len = if let Some(budget) = limits.as_deref_mut() {
        let len = match entry.metadata().await {
            Ok(meta) => meta.len(),
            Err(error)
                if allow_transient_missing && error.kind() == std::io::ErrorKind::NotFound =>
            {
                debug!(
                    path = %entry_path.display(),
                    "Skipping transient cache file removed during online backup"
                );
                return Ok(());
            }
            Err(error) => return Err(error.into()),
        };
        budget.record_entry(len)?;
        Some(len)
    } else {
        None
    };
    if let Err(error) = tokio::fs::copy(&entry_path, &destination).await {
        if allow_transient_missing && error.kind() == std::io::ErrorKind::NotFound {
            if let (Some(budget), Some(len)) = (limits, recorded_len) {
                budget.entries = budget.entries.saturating_sub(1);
                budget.uncompressed_bytes = budget.uncompressed_bytes.saturating_sub(len);
            }
            let _ = tokio::fs::remove_file(&destination).await;
            debug!(
                path = %entry_path.display(),
                "Skipping transient cache file removed during online backup"
            );
            return Ok(());
        }
        return Err(error.into());
    }
    Ok(())
}

pub(super) fn is_cross_device_or_busy(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::CrossesDevices | std::io::ErrorKind::ResourceBusy
    ) || matches!(error.raw_os_error(), Some(16 | 18))
}

pub(super) async fn clear_directory_contents(dir: &Path) -> std::io::Result<()> {
    let mut entries = tokio::fs::read_dir(dir).await?;
    while let Some(entry) = entries.next_entry().await? {
        let kind = entry.file_type().await?;
        let path = entry.path();
        if kind.is_dir() {
            tokio::fs::remove_dir_all(&path).await?;
        } else {
            tokio::fs::remove_file(&path).await?;
        }
    }
    Ok(())
}

pub(super) async fn directory_exists(path: &Path) -> std::io::Result<bool> {
    match tokio::fs::symlink_metadata(path).await {
        Ok(metadata) if metadata.is_dir() => Ok(true),
        Ok(_) => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("Expected a directory at {}", path.display()),
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

pub(super) async fn install_directory(restored: &Path, live: &Path) -> AppResult<()> {
    if directory_exists(live).await? {
        clear_directory_contents(live).await?;
        return copy_directory(restored, live, None, false).await;
    }
    if let Some(parent) = live.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    match tokio::fs::rename(restored, live).await {
        Ok(()) => Ok(()),
        Err(error) if is_cross_device_or_busy(&error) => {
            copy_directory(restored, live, None, false).await
        }
        Err(error) => Err(error.into()),
    }
}
