use super::*;
use crate::image_store::save_user_image_bytes;
use crate::user_helpers::{effective_user_configuration, effective_user_policy, password_hash_for};

pub(super) enum UserImportOutcome {
    Imported {
        target_user_id: Uuid,
        target_name: String,
    },
    LinkedExisting {
        target_user_id: Uuid,
        target_name: String,
    },
    Skipped,
}

pub(super) async fn import_user(
    state: &AppState,
    source: &SourceEmby,
    source_user: &SourceUser,
    source_server_id: &str,
    source_library_targets: &HashMap<String, i64>,
    explicit_target_user_id: Option<Uuid>,
    cancel_rx: &mut ImportCancellation,
) -> AppResult<UserImportOutcome> {
    // 1. Explicit mapping to an existing Linlang user: NEVER mutate credentials,
    //    enabled state, policy, configuration, or avatar.
    if let Some(target_id) = explicit_target_user_id {
        let target = emby_db::repo::users::get_by_id(&state.db, target_id)
            .await?
            .ok_or_else(|| {
                AppError::ValidationError(format!("Target user {target_id} no longer exists"))
            })?;
        return Ok(UserImportOutcome::LinkedExisting {
            target_user_id: target.id,
            target_name: target.name,
        });
    }

    // 2. Server-managed source identity match: safely resume/continue a user
    //    created by a previous migration from this same source Emby server.
    if let Some(existing) =
        emby_db::repo::users::find_by_source_identity(&state.db, source_server_id, &source_user.id)
            .await?
    {
        return Ok(UserImportOutcome::LinkedExisting {
            target_user_id: existing.id,
            target_name: existing.name,
        });
    }

    // 3. Unmapped same-name local user: refuse to implicitly write data without
    //    explicit administrator confirmation via `UserMappings`.
    if emby_db::repo::users::name_exists(&state.db, &source_user.name).await? {
        return Ok(UserImportOutcome::Skipped);
    }

    let mut policy = effective_user_policy(&source_user.policy);
    rewrite_user_library_policy(&mut policy, source_library_targets);
    if let Some(policy) = policy.as_object_mut() {
        // Authentication providers are server-local implementations. Copying
        // Emby's provider identifier would make the imported account advertise
        // a provider Linlang cannot execute.
        policy.remove("AuthenticationProviderId");
        policy.insert("IsDisabled".into(), json!(true));
    }
    let mut configuration = effective_user_configuration(&source_user.configuration);
    rewrite_user_library_configuration(&mut configuration, source_library_targets);
    if let Some(configuration) = configuration.as_object_mut() {
        configuration.insert(
            "LinlangEmbyImport".into(),
            json!({ "ServerId": source_server_id, "UserId": source_user.id }),
        );
    }
    let random_password = Uuid::new_v4().to_string();
    let password_hash = tokio::task::spawn_blocking(move || password_hash_for(&random_password))
        .await
        .map_err(|error| {
            AppError::InternalError(format!("Imported user password task failed: {error}"))
        })??;
    let user_id = emby_db::repo::users::insert_imported(
        &state.db,
        &source_user.name,
        &password_hash,
        &policy,
        &configuration,
        source_server_id,
        &source_user.id,
    )
    .await?;
    if source_user.primary_image_tag.is_some()
        && let Err(error) = import_user_image(state, source, source_user, user_id, cancel_rx).await
    {
        // The account itself is valid and intentionally disabled. Do not turn
        // a transient avatar failure into a partially-created import that a
        // retry can only see as a name conflict.
        tracing::warn!(user = %source_user.name, %error, "Cannot import Emby user image");
    }
    Ok(UserImportOutcome::Imported {
        target_user_id: user_id,
        target_name: source_user.name.clone(),
    })
}

pub(super) async fn import_user_image(
    state: &AppState,
    source: &SourceEmby,
    source_user: &SourceUser,
    user_id: Uuid,
    cancel_rx: &mut ImportCancellation,
) -> AppResult<()> {
    let download = source.image("Users", &source_user.id, "Primary", 0);
    let Some(Some(image)) = until_cancelled(cancel_rx, download).await.transpose()? else {
        return Ok(());
    };
    save_user_image_bytes(
        state,
        user_id,
        "Primary",
        0,
        &image.bytes,
        image.content_type.as_deref(),
    )
    .await
}

fn map_library_id_list(entries: &[Value], mappings: &HashMap<String, i64>) -> Vec<Value> {
    let mut out = Vec::with_capacity(entries.len());
    let mut seen = HashSet::new();
    for source_id in entries.iter().filter_map(Value::as_str) {
        if let Some(library_id) = lookup_source_library_target(mappings, source_id)
            && seen.insert(library_id)
        {
            out.push(Value::String(library_id.to_string()));
        }
    }
    out
}

pub fn rewrite_user_library_policy(policy: &mut Value, mappings: &HashMap<String, i64>) {
    let Some(policy) = policy.as_object_mut() else {
        return;
    };
    for key in ["EnabledFolders", "EnableContentDeletionFromFolders"] {
        let source_entries = policy
            .get(key)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mapped = map_library_id_list(&source_entries, mappings);
        if key == "EnabledFolders"
            && policy
                .get("EnableAllFolders")
                .and_then(Value::as_bool)
                .is_some_and(|all| !all)
            && !source_entries.is_empty()
            && mapped.is_empty()
        {
            tracing::warn!(
                "Imported restricted user had EnabledFolders that did not match any mapped Linlang library; keeping EnabledFolders empty"
            );
        }
        policy.insert(key.into(), Value::Array(mapped));
    }
    // `BlockedMediaFolders` is an Emby compatibility field that may hold either
    // library IDs/GUIDs or library names (used by external bots/plugins).
    // Rewrite recognized IDs to Linlang library IDs while preserving unmapped names.
    if let Some(blocked) = policy
        .get("BlockedMediaFolders")
        .and_then(Value::as_array)
        .cloned()
    {
        let mut rewritten = Vec::with_capacity(blocked.len());
        for entry in blocked {
            if let Some(raw) = entry.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                let value = lookup_source_library_target(mappings, raw)
                    .map(|id| id.to_string())
                    .unwrap_or_else(|| raw.to_string());
                if !rewritten
                    .iter()
                    .any(|v: &Value| v.as_str() == Some(value.as_str()))
                {
                    rewritten.push(Value::String(value));
                }
            }
        }
        policy.insert("BlockedMediaFolders".into(), Value::Array(rewritten));
    }
}

pub fn rewrite_user_library_configuration(
    configuration: &mut Value,
    mappings: &HashMap<String, i64>,
) {
    let Some(configuration) = configuration.as_object_mut() else {
        return;
    };
    for key in [
        "OrderedViews",
        "LinlangLibraryDisplayOrder",
        "LatestItemsExcludes",
        "MyMediaExcludes",
    ] {
        let source_entries = configuration
            .get(key)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mapped = map_library_id_list(&source_entries, mappings);
        configuration.insert(key.into(), Value::Array(mapped));
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn import_users_stage(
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
        reporter.progress.enter_phase(
            "user",
            Some(&source_user.name),
            Some("User"),
            format!("正在处理用户：{}", source_user.name),
        );
        reporter.report_progress(false).await;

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
                reporter
                    .progress
                    .set_message(format!("用户 {} 已导入并默认禁用", source_user.name));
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
                reporter.progress.set_message(format!(
                    "源用户 {} 已关联到 Linlang 用户 {}",
                    source_user.name, target_name
                ));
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
                reporter.progress.set_message(format!(
                    "用户 {} 已存在且未指定映射，已跳过",
                    source_user.name
                ));
            }
            Err(error) => {
                reporter.progress.failed += 1;
                reporter.progress.summary.users.failed += 1;
                tracing::warn!(
                    user = %sanitized_display(&source_user.name, MAX_LABEL_CHARS),
                    error = %sanitized_display(&error.to_string(), MAX_DETAIL_CHARS),
                    "Emby user import failed"
                );
                reporter.progress.record_failure_detail(
                    "user",
                    None,
                    &source_user.name,
                    Some("User"),
                    None,
                    &error,
                );
                reporter.progress.processed += extra_user_stages;
                reporter
                    .progress
                    .set_message(format!("用户 {} 导入失败：{}", source_user.name, error));
            }
        }
        reporter.progress.processed += 1;
        reporter.report_progress(false).await;
    }
    resolved_users
}

impl UserSyncStage {
    pub(super) fn enabled(request: &MigrationRequest) -> impl Iterator<Item = Self> {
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
        reporter.progress.enter_phase(
            self.phase(),
            Some(user_name),
            Some(current_type),
            format!("{message}：{user_name}"),
        );
        reporter.report_progress(true).await;
    }

    async fn finish(
        self,
        reporter: &mut ProgressReporter<'_>,
        user_name: &str,
        result: AppResult<ModuleSummary>,
    ) {
        let message = match result {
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
        reporter.progress.set_message(message);
        reporter.progress.processed += 1;
        reporter.report_progress(true).await;
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn run_user_sync_stages(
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
