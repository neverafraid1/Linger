use super::*;

impl RestorePoint {
    pub(super) async fn create(backups: &Path) -> AppResult<Self> {
        let root = backups.join(format!(".pre-restore-{}", Uuid::new_v4()));
        tokio::fs::create_dir(&root).await?;
        Ok(Self {
            root,
            directories: Vec::new(),
        })
    }

    pub(super) fn database(&self) -> PathBuf {
        self.root.join("database-before-restore.dump")
    }

    pub(super) async fn snapshot_directory(&mut self, live: &Path, name: &str) -> AppResult<()> {
        let previous = if directory_exists(live).await? {
            let previous = self.root.join(name);
            match tokio::fs::rename(live, &previous).await {
                Ok(()) => {}
                Err(error) if is_cross_device_or_busy(&error) => {
                    // A bind mount cannot move. Do not touch its contents until
                    // the copy is complete and the snapshot is registered.
                    copy_directory(live, &previous, None, false).await?;
                }
                Err(error) => return Err(error.into()),
            }
            Some(previous)
        } else {
            None
        };
        self.directories.push(ReplacedDirectory {
            live: live.to_owned(),
            previous,
        });
        Ok(())
    }

    pub(super) async fn replace_directories(
        &mut self,
        config: &AppConfig,
        restored_data: &Path,
    ) -> AppResult<()> {
        for spec in &BACKUP_DIRECTORIES {
            let restored = restored_data.join(spec.name);
            // Legacy v1 omitted absent trees. Materialize an empty snapshot in
            // staging so clearing stale live files uses the usual rollback path.
            let present = directory_exists(&restored).await?;
            if !present && spec.preserve_if_missing {
                continue;
            }
            if !present {
                tokio::fs::create_dir_all(&restored).await?;
            }
            let live = (spec.live_path)(config);
            self.snapshot_directory(&live, spec.name)
                .await
                .map_err(|error| {
                    AppError::InternalError(format!("Cannot snapshot {}: {error}", live.display()))
                })?;
            install_directory(&restored, &live).await.map_err(|error| {
                AppError::InternalError(format!("Cannot install {}: {error}", live.display()))
            })?;
        }
        Ok(())
    }

    pub(super) async fn rollback_directories(&self) -> AppResult<()> {
        let mut failures = Vec::new();
        for directory in self.directories.iter().rev() {
            if let Err(error) = directory.rollback().await {
                warn!(path = %directory.live.display(), %error, "Cannot roll back persistent directory");
                failures.push(format!("{}: {error}", directory.live.display()));
            }
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(AppError::InternalError(failures.join(", ")))
        }
    }

    pub(super) fn check_rollback(
        &self,
        original: &AppError,
        files: AppResult<()>,
        database: AppResult<()>,
    ) -> AppResult<()> {
        let mut failures = Vec::new();
        if let Err(error) = files {
            failures.push(format!("file rollback failed ({error})"));
        }
        if let Err(error) = database {
            failures.push(format!("database rollback failed ({error})"));
        }
        if failures.is_empty() {
            return Ok(());
        }
        let message = format!(
            "Restore failed ({original}). {}. Automatic restart disabled. Recovery files retained at {}",
            failures.join(", "),
            self.root.display()
        );
        tracing::error!("{message}");
        Err(AppError::InternalError(message))
    }
}

impl ReplacedDirectory {
    pub(super) async fn rollback(&self) -> AppResult<()> {
        let exists = directory_exists(&self.live).await?;
        let Some(previous) = &self.previous else {
            if exists {
                tokio::fs::remove_dir_all(&self.live).await?;
            }
            return Ok(());
        };
        // Never consume the recovery copy. Database rollback may still fail.
        let _ = tokio::fs::read_dir(previous).await?;
        if exists {
            clear_directory_contents(&self.live).await?;
        }
        copy_directory(previous, &self.live, None, false).await
    }
}
