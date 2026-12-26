use super::*;

pub async fn list_fonts(data_dir: &Path) -> AppResult<Vec<CoverFontInfo>> {
    let dir = data_dir.to_path_buf();
    tokio::task::spawn_blocking(move || list_available_fonts(&dir))
        .await
        .map_err(|error| AppError::InternalError(format!("Font listing task failed: {error}")))
}

pub async fn save_custom_font(
    data_dir: &Path,
    raw_filename: &str,
    bytes: Vec<u8>,
) -> AppResult<CoverFontInfo> {
    let clean_name =
        sanitize_custom_font_filename(raw_filename).map_err(AppError::ValidationError)?;
    let permit = Arc::clone(cover_render_semaphore())
        .acquire_owned()
        .await
        .map_err(|_| AppError::InternalError("Cover render semaphore closed".into()))?;
    let bytes = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        validate_font_bytes(&bytes).map(|()| bytes)
    })
    .await
    .map_err(|error| AppError::InternalError(format!("Font validation task failed: {error}")))?
    .map_err(AppError::ValidationError)?;

    let fonts_dir = data_dir.join("fonts");
    tokio::fs::create_dir_all(&fonts_dir).await?;
    let final_path = fonts_dir.join(&clean_name);
    let temp_path = fonts_dir.join(format!(".{}.tmp", Uuid::new_v4()));
    let mut temp_guard = crate::temp_file::TempFileGuard::new(temp_path.clone());
    tokio::fs::write(&temp_path, &bytes).await?;
    tokio::fs::rename(&temp_path, &final_path).await?;
    temp_guard.disarm();
    evict_cached_font(&final_path);

    let display_name = Path::new(&clean_name)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .filter(|stem| !stem.is_empty())
        .unwrap_or(&clean_name)
        .to_string();

    Ok(CoverFontInfo {
        id: format!("{CUSTOM_FONT_PREFIX}{clean_name}"),
        name: display_name,
        file_name: clean_name,
        builtin: false,
        supports_cjk: true,
        available: true,
    })
}

pub async fn delete_custom_font(data_dir: &Path, raw_filename_or_id: &str) -> AppResult<String> {
    let clean_name = parse_deletable_custom_font_filename(raw_filename_or_id)?;
    let path: PathBuf = data_dir.join("fonts").join(&clean_name);
    match tokio::fs::remove_file(&path).await {
        Ok(()) => {
            evict_cached_font(&path);
            Ok(format!("{CUSTOM_FONT_PREFIX}{clean_name}"))
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Err(AppError::NotFound(format!(
            "Custom font '{clean_name}' not found"
        ))),
        Err(error) => Err(AppError::IoError(error)),
    }
}

pub async fn cleanup_deleted_font_references(state: &AppState, font_id: &str) -> AppResult<()> {
    let _guard = config_lock().lock().await;
    let mut cfg = load_config(state).await?;
    let mut changed = false;

    if cfg.default_font == font_id {
        cfg.default_font = DEFAULT_COVER_FONT.to_string();
        changed = true;
    }
    if cfg.default_english_font == font_id {
        cfg.default_english_font = DEFAULT_COVER_ENGLISH_FONT.to_string();
        changed = true;
    }
    for target in cfg.targets.values_mut() {
        if target.font.as_deref() == Some(font_id) {
            target.font = None;
            changed = true;
        }
        if target.english_font.as_deref() == Some(font_id) {
            target.english_font = None;
            changed = true;
        }
    }
    if changed {
        save_config(state, &cfg).await?;
    }
    Ok(())
}

fn parse_deletable_custom_font_filename(raw: &str) -> AppResult<String> {
    let stripped = raw.strip_prefix(CUSTOM_FONT_PREFIX).unwrap_or(raw);
    sanitize_custom_font_filename(stripped).map_err(AppError::ValidationError)
}
