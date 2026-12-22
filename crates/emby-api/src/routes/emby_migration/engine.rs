use super::*;

pub(super) async fn run_import_job(
    state: ApiState,
    source: SourceEmby,
    request: MigrationRequest,
    mappings: Vec<PathMapping>,
    permit: tokio::sync::OwnedSemaphorePermit,
    job_id: Uuid,
) {
    let _permit = permit;
    let db = state.db.clone();
    let broadcast_state = state.clone();
    if let Err(error) = import_jobs::mark_running(&db, job_id).await {
        tracing::error!(%job_id, %error, "Cannot mark Emby import job as running");
        if let Err(record_error) =
            import_jobs::mark_failed(&db, job_id, "无法启动后台导入任务").await
        {
            tracing::warn!(%job_id, %record_error, "Cannot mark Emby import job as failed");
        }
        broadcast_state.broadcast_admin_ws(emby_core::state::WsMessage {
            message_type: "EmbyMigrationProgress".into(),
            data: json!({
                "JobId": job_id,
                "State": "Failed",
                "Done": true,
                "Error": "无法启动后台导入任务",
            }),
            message_id: Uuid::new_v4().to_string(),
        });
        return;
    }
    broadcast_state.broadcast_admin_ws(emby_core::state::WsMessage {
        message_type: "EmbyMigrationProgress".into(),
        data: json!({
            "JobId": job_id,
            "State": "Running",
            "Done": false,
        }),
        message_id: Uuid::new_v4().to_string(),
    });
    let output = stream! {
        let mut progress = MigrationProgress {
            phase: "connect".into(),
            message: "正在读取源 Emby 配置".into(),
            ..Default::default()
        };
        yield Ok::<Bytes, Infallible>(progress.line());

        let source_preview = match source.preview().await {
            Ok(preview) => preview,
            Err(error) => {
                tracing::warn!(error = %error, "Emby import could not reconnect to source server");
                progress.fail(error.to_string());
                yield Ok(progress.line());
                return;
            }
        };
        let selected_libraries = select_libraries(&source_preview, &request);
        let selected_users = select_users(&source_preview, &request);
        if let Err(error) = validate_selection(&source_preview, &request, &selected_libraries, &selected_users) {
            tracing::warn!(error = %error, "Emby import source selection is no longer valid");
            progress.fail(error.to_string());
            yield Ok(progress.line());
            return;
        }
        let tracked_libraries: Vec<_> = selected_libraries
            .iter()
            .map(|library| import_jobs::ImportLibrary {
                source_library_id: &library.id,
                name: &library.name,
                collection_type: &library.collection_type,
            })
            .collect();
        if let Err(error) = import_jobs::register_libraries(&state.db, job_id, &tracked_libraries).await {
            tracing::error!(%job_id, %error, "Cannot register Emby import library status");
            progress.fail("无法记录导入媒体库状态");
            yield Ok(progress.line());
            return;
        }
        progress.total = selected_libraries.len() + selected_users.len();
        let (collection_libraries, media_libraries): (Vec<_>, Vec<_>) = selected_libraries
            .into_iter()
            .partition(|library| library.collection_type == "boxsets");

        let mut source_library_targets = match imported_library_id_map(&state, &source_preview.server_id).await {
            Ok(map) => map,
            Err(error) => {
                tracing::warn!(error = %error, "Emby import could not load existing library mappings");
                progress.fail(error.to_string());
                yield Ok(progress.line());
                return;
            }
        };
        // A person or canonical work can occur in several selected libraries.
        // Keep these caches for the whole request so their details and artwork
        // are fetched from the source only once per import.
        let mut import_cache = MigrationImportCache::default();

        for source_library in media_libraries {
            if let Err(error) = import_jobs::mark_library_running(&state.db, job_id, &source_library.id).await {
                tracing::error!(%job_id, library = %source_library.name, %error, "Cannot mark Emby import library as running");
            }
            progress.phase = "library".into();
            progress.current_name = Some(source_library.name.clone());
            progress.current_type = Some("Library".into());
            progress.message = format!("正在准备媒体库：{}", source_library.name);
            yield Ok(progress.line());

            let target_paths: Vec<String> = source_library
                .locations
                .iter()
                .map(|path| remap_path(path, &mappings))
                .collect();
            if target_paths.is_empty() {
                progress.failed += 1;
                progress.processed += 1;
                progress.message = format!("跳过媒体库 {}：源媒体库未配置路径", source_library.name);
                tracing::warn!(
                    library = %source_library.name,
                    "Emby import skipped source library without a media path"
                );
                if let Err(record_error) = import_jobs::mark_library_failed(
                    &state.db,
                    job_id,
                    &source_library.id,
                    "源媒体库未配置路径",
                )
                .await
                {
                    tracing::warn!(%job_id, library = %source_library.name, %record_error, "Cannot record failed Emby import library status");
                }
                yield Ok(progress.line());
                continue;
            }
            if let Err(error) = library::validate_library_paths(&target_paths).await {
                progress.failed += 1;
                progress.processed += 1;
                progress.message = format!("跳过媒体库 {}：{}", source_library.name, error);
                tracing::warn!(
                    library = %source_library.name,
                    paths = ?target_paths,
                    error = %error,
                    "Emby import target path validation failed"
                );
                if let Err(record_error) = import_jobs::mark_library_failed(
                    &state.db,
                    job_id,
                    &source_library.id,
                    "Linlang 目标路径无效或不可访问",
                )
                .await
                {
                    tracing::warn!(%job_id, library = %source_library.name, %record_error, "Cannot record failed Emby import library status");
                }
                yield Ok(progress.line());
                continue;
            }

            let final_options = imported_library_options(
                source_library,
                &target_paths,
                &source_preview.server_id,
            );

            let (library_id, _library_import_guard) = match upsert_imported_library(
                &state,
                source_library,
                &target_paths,
                &final_options,
                &source_preview.server_id,
            ).await {
                Ok(id) => id,
                Err(error) => {
                    progress.failed += 1;
                    progress.processed += 1;
                    progress.message = format!("媒体库 {} 创建失败：{}", source_library.name, error);
                    tracing::warn!(
                        library = %source_library.name,
                        error = %error,
                        "Emby import could not create target library"
                    );
                    if let Err(record_error) = import_jobs::mark_library_failed(
                        &state.db,
                        job_id,
                        &source_library.id,
                        "无法创建或更新媒体库",
                    )
                    .await
                    {
                        tracing::warn!(%job_id, library = %source_library.name, %record_error, "Cannot record failed Emby import library status");
                    }
                    yield Ok(progress.line());
                    continue;
                }
            };
            source_library_targets.insert(source_library.id.clone(), library_id);
            source_library_targets.insert(source_library.item_id.clone(), library_id);
            if let Some(guid) = &source_library.guid {
                source_library_targets.insert(guid.clone(), library_id);
            }

            progress.phase = "scan".into();
            progress.message = format!("正在扫描媒体库：{}", source_library.name);
            yield Ok(progress.line());
            let scan_started_at = Instant::now();
            let mut scan_heartbeat = tokio::time::interval(Duration::from_secs(5));
            scan_heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            // `interval` ticks immediately. Consume that first tick because the
            // initial scan progress line was just sent above.
            scan_heartbeat.tick().await;
            let mut scan = Box::pin(state.scan_library_and_wait(library_id));
            let scan_result = loop {
                tokio::select! {
                    result = &mut scan => break result,
                    _ = scan_heartbeat.tick() => {
                        progress.message = format!(
                            "正在扫描媒体库：{}（已等待 {} 秒）",
                            source_library.name,
                            scan_started_at.elapsed().as_secs(),
                        );
                        yield Ok(progress.line());
                    }
                }
            };
            if let Err(error) = scan_result {
                progress.failed += 1;
                progress.processed += 1;
                progress.message = format!("媒体库 {} 扫描失败：{}", source_library.name, error);
                tracing::warn!(
                    library = %source_library.name,
                    error = %error,
                    "Emby import target library scan failed"
                );
                if let Err(record_error) = import_jobs::mark_library_failed(
                    &state.db,
                    job_id,
                    &source_library.id,
                    "扫描媒体库失败",
                )
                .await
                {
                    tracing::warn!(%job_id, library = %source_library.name, %record_error, "Cannot record failed Emby import library status");
                }
                yield Ok(progress.line());
                continue;
            }

            let mut context = LibraryImportContext::default();
            let mut library_failed = false;
            let mut last_item_progress = Instant::now() - Duration::from_secs(1);
            for (include_types, hierarchy) in [
                ("Movie,Episode,Video", false),
                ("Series,Season", true),
            ] {
                let mut start = 0usize;
                let mut total_added = false;
                loop {
                    let page = match source
                        .item_page(&source_library.item_id, include_types, start)
                        .await
                    {
                        Ok(page) => page,
                        Err(error) => {
                            progress.failed += 1;
                            library_failed = true;
                            progress.message = format!(
                                "媒体库 {} 的条目列表读取失败：{}",
                                source_library.name, error
                            );
                            tracing::warn!(
                                library = %source_library.name,
                                include_types,
                                start_index = start,
                                error = %error,
                                "Emby import could not read a source item page"
                            );
                            yield Ok(progress.line());
                            break;
                        }
                    };
                    if !total_added {
                        // Each source item has two visible work units:
                        // metadata and artwork. Reserve both up front so the
                        // progress bar never moves backwards when artwork
                        // starts after the metadata pass.
                        progress.total = progress.total.saturating_add(page.total.saturating_mul(2));
                        total_added = true;
                    }
                    if page.items.is_empty() {
                        break;
                    }
                    let page_len = page.items.len();
                    let page_started_at = Instant::now();
                    // Resolve every distinct person for the whole source page.
                    // Doing this per item turns a 250-item page into hundreds
                    // of small Emby and PostgreSQL round trips.
                    for (batch_index, source_items) in
                        page.items.chunks(PERSON_ITEM_BATCH_SIZE).enumerate()
                    {
                        progress.phase = "people".into();
                        progress.message = format!(
                            "正在准备媒体库 {} 的人物资料：{} / {}",
                            source_library.name,
                            (batch_index * PERSON_ITEM_BATCH_SIZE).min(page_len),
                            page_len,
                        );
                        yield Ok(progress.line());
                        let people_started_at = Instant::now();
                        let mut people_heartbeat = tokio::time::interval(Duration::from_secs(5));
                        people_heartbeat
                            .set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                        people_heartbeat.tick().await;
                        let mut people_import = Box::pin(prepare_people(
                            &state,
                            &source,
                            source_items,
                            &source_preview.server_id,
                            &mut import_cache.people,
                        ));
                        let people_result = loop {
                            tokio::select! {
                                result = &mut people_import => break result,
                                _ = people_heartbeat.tick() => {
                                    progress.message = format!(
                                        "正在准备媒体库 {} 的人物资料：{} / {}（已等待 {} 秒）",
                                        source_library.name,
                                        (batch_index * PERSON_ITEM_BATCH_SIZE).min(page_len),
                                        page_len,
                                        people_started_at.elapsed().as_secs(),
                                    );
                                    yield Ok(progress.line());
                                }
                            }
                        };
                        if let Err(error) = people_result {
                            progress.failed += 1;
                            library_failed = true;
                            progress.message = format!(
                                "媒体库 {} 的人物资料批量导入失败：{}",
                                source_library.name, error
                            );
                            tracing::warn!(
                                library = %source_library.name,
                                start_index = start,
                                error = %error,
                                "Emby import could not prepare people for a source page"
                            );
                        } else {
                            progress.message = format!(
                                "正在准备媒体库 {} 的人物资料：{} / {}",
                                source_library.name,
                                ((batch_index + 1) * PERSON_ITEM_BATCH_SIZE).min(page_len),
                                page_len,
                            );
                        }
                        yield Ok(progress.line());
                        last_item_progress = Instant::now();
                    }
                    let mut page_artwork = Vec::with_capacity(page_len);
                    for source_item in page.items {
                        let name = string_field(&source_item, "Name")
                            .unwrap_or_else(|| "未命名媒体".into());
                        let item_type = string_field(&source_item, "Type")
                            .unwrap_or_else(|| "Video".into());
                        progress.phase = "metadata".into();
                        progress.current_name = Some(name.clone());
                        progress.current_type = Some(item_type);
                        progress.message = format!("正在导入：{name}");

                        let target = if hierarchy {
                            Ok(hierarchy_target(&source_item, &context))
                        } else {
                            physical_target(
                                &state,
                                library_id,
                                &source_item,
                                &mappings,
                                &mut context,
                            ).await
                        };
                        let target_id = match target {
                            Ok(Some(target_id)) => target_id,
                            Ok(None) => {
                                progress.skipped += 1;
                                progress.processed += 2;
                                progress.message = format!(
                                    "未找到对应的 Linlang 媒体，已跳过：{name}"
                                );
                                if progress.processed % 25 == 0
                                    || last_item_progress.elapsed() >= Duration::from_millis(200)
                                {
                                    yield Ok(progress.line());
                                    last_item_progress = Instant::now();
                                }
                                continue;
                            }
                            Err(error) => {
                                progress.failed += 1;
                                library_failed = true;
                                progress.processed += 2;
                                progress.message = format!("匹配失败 {name}：{error}");
                                yield Ok(progress.line());
                                continue;
                            }
                        };
                        if !hierarchy
                            && let Some(source_id) = string_field(&source_item, "Id")
                        {
                            import_cache.source_item_targets.insert(source_id, target_id);
                        }
                        if last_item_progress.elapsed() >= Duration::from_millis(200) {
                            yield Ok(progress.line());
                            last_item_progress = Instant::now();
                        }
                        match import_source_item(
                            &state,
                            &source_item,
                            target_id,
                            &mappings,
                            &source_preview.server_id,
                            &import_cache.people,
                        ).await {
                            Ok(()) => {
                                progress.imported += 1;
                                progress.message = format!("已导入：{name}");
                                page_artwork.push((source_item, target_id));
                            }
                            Err(error) => {
                                progress.failed += 1;
                                library_failed = true;
                                progress.message = format!("导入失败 {name}：{error}");
                                progress.processed += 2;
                                yield Ok(progress.line());
                                last_item_progress = Instant::now();
                                continue;
                            }
                        }
                        progress.processed += 1;
                    }
                    let artwork_total = page_artwork.len();
                    let artwork_results = futures_util::stream::iter(
                        page_artwork.into_iter().map(|(source_item, target_id)| {
                            let state = state.clone();
                            let source = source.clone();
                            let imported_images = Arc::clone(&import_cache.imported_images);
                            let name = string_field(&source_item, "Name")
                                .unwrap_or_else(|| "未命名媒体".into());
                            async move {
                                let result = import_item_artwork(
                                    &state,
                                    &source,
                                    &source_item,
                                    target_id,
                                    &imported_images,
                                )
                                .await;
                                (name, result)
                            }
                        }),
                    )
                    .buffer_unordered(IMPORT_IMAGE_CONCURRENCY);
                    tokio::pin!(artwork_results);
                    let mut artwork_processed = 0usize;
                    while let Some((name, result)) = artwork_results.next().await {
                        artwork_processed += 1;
                        progress.processed += 1;
                        progress.phase = "artwork".into();
                        progress.current_name = Some(name.clone());
                        progress.current_type = Some("Image".into());
                        let had_error = result.is_err();
                        if let Err(error) = result {
                            progress.failed += 1;
                            library_failed = true;
                            progress.message = format!(
                                "图片导入失败 {name}（{artwork_processed} / {artwork_total}）：{error}"
                            );
                            tracing::warn!(item = %name, %error, "Emby import could not import item artwork");
                        } else {
                            progress.message = format!(
                                "正在导入媒体图片：{artwork_processed} / {artwork_total}（{name}）"
                            );
                        }
                        if had_error
                            || artwork_processed == artwork_total
                            || last_item_progress.elapsed() >= Duration::from_millis(200)
                        {
                            yield Ok(progress.line());
                            last_item_progress = Instant::now();
                        }
                    }
                    progress.message = format!(
                        "媒体库 {}：已处理 {} / {} 个源条目",
                        source_library.name,
                        start.saturating_add(page_len).min(page.total),
                        page.total,
                    );
                    yield Ok(progress.line());
                    tracing::info!(
                        library = %source_library.name,
                        include_types,
                        start_index = start,
                        item_count = page_len,
                        elapsed_ms = page_started_at.elapsed().as_millis() as u64,
                        "Emby import source page completed"
                    );
                    last_item_progress = Instant::now();
                    start = start.saturating_add(page_len);
                    if start >= page.total {
                        break;
                    }
                }
            }

            if let Err(error) = import_library_artwork(&state, &source, source_library, library_id).await {
                progress.failed += 1;
                library_failed = true;
                progress.message = format!("媒体库 {} 的封面导入失败：{}", source_library.name, error);
                tracing::warn!(
                    library = %source_library.name,
                    error = %error,
                    "Emby import could not import library artwork"
                );
                yield Ok(progress.line());
            }
            progress.imported += 1;
            progress.processed += 1;
            if library_failed {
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
                progress.message = format!("媒体库 {} 导入完成，但有部分失败", source_library.name);
            } else {
                if let Err(record_error) =
                    import_jobs::mark_library_completed(&state.db, job_id, &source_library.id).await
                {
                    tracing::warn!(%job_id, library = %source_library.name, %record_error, "Cannot record completed Emby import library status");
                }
                progress.message = format!("媒体库 {} 导入完成", source_library.name);
            }
            yield Ok(progress.line());
        }

        for source_library in collection_libraries {
            if let Err(error) = import_jobs::mark_library_running(&state.db, job_id, &source_library.id).await {
                tracing::error!(%job_id, library = %source_library.name, %error, "Cannot mark Emby collection library as running");
            }
            progress.phase = "collection".into();
            progress.current_name = Some(source_library.name.clone());
            progress.current_type = Some("CollectionLibrary".into());
            progress.message = format!("正在读取合集：{}", source_library.name);
            yield Ok(progress.line());

            let mut start = 0usize;
            let mut total_added = false;
            let mut library_failed = false;
            loop {
                let page = match source.collection_page(&source_library.item_id, start).await {
                    Ok(page) => page,
                    Err(error) => {
                        progress.failed += 1;
                        progress.message = format!("合集列表读取失败：{error}");
                        tracing::warn!(
                            library = %source_library.name,
                            start_index = start,
                            %error,
                            "Emby import could not read a collection page"
                        );
                        yield Ok(progress.line());
                        library_failed = true;
                        break;
                    }
                };
                if !total_added {
                    progress.total = progress.total.saturating_add(page.total.saturating_mul(2));
                    total_added = true;
                }
                if page.items.is_empty() {
                    break;
                }
                let page_len = page.items.len();
                let mut page_artwork = Vec::with_capacity(page_len);
                for source_collection in page.items {
                    let name = string_field(&source_collection, "Name")
                        .unwrap_or_else(|| "未命名合集".into());
                    let Some(source_id) = string_field(&source_collection, "Id") else {
                        progress.failed += 1;
                        library_failed = true;
                        progress.processed += 2;
                        progress.message = format!("合集 {name} 缺少源 ID，已跳过");
                        yield Ok(progress.line());
                        continue;
                    };
                    progress.current_name = Some(name.clone());
                    progress.current_type = Some("BoxSet".into());
                    progress.message = format!("正在导入合集：{name}");
                    yield Ok(progress.line());

                    let result = async {
                        let source_members = source.collection_members(&source_id).await?;
                        let (member_ids, unmatched) = resolve_collection_members(
                            &state,
                            &source_members,
                            &mappings,
                            &import_cache.source_item_targets,
                        ).await?;
                        let provider_ids = source_collection
                            .get("ProviderIds")
                            .cloned()
                            .unwrap_or_else(|| json!({}));
                        let is_locked = source_collection
                            .get("LockData")
                            .or_else(|| source_collection.get("IsLocked"))
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        let collection_id = collections::upsert_imported(
                            &state.db,
                            &source_preview.server_id,
                            &source_id,
                            &name,
                            string_field(&source_collection, "Overview").as_deref(),
                            &provider_ids,
                            is_locked,
                            &member_ids,
                        ).await?;
                        Ok::<_, AppError>((collection_id, member_ids.len(), unmatched))
                    }.await;
                    match result {
                        Ok((collection_id, member_count, unmatched)) => {
                            progress.imported += 1;
                            progress.message = if unmatched == 0 {
                                format!("已导入合集：{name}（{member_count} 部）")
                            } else {
                                format!(
                                    "已导入合集：{name}（{member_count} 部，{} 部未找到本地媒体）",
                                    unmatched
                                )
                            };
                            page_artwork.push((source_collection, collection_id));
                        }
                        Err(error) => {
                            progress.failed += 1;
                            library_failed = true;
                            // This collection has no artwork task after a
                            // metadata failure, so complete both reserved
                            // work units here.
                            progress.processed += 1;
                            progress.message = format!("合集 {name} 导入失败：{error}");
                            tracing::warn!(collection = %name, %error, "Emby collection import failed");
                        }
                    }
                    progress.processed += 1;
                    yield Ok(progress.line());
                }
                let artwork_total = page_artwork.len();
                let artwork_results = futures_util::stream::iter(
                    page_artwork.into_iter().map(|(source_collection, collection_id)| {
                        let state = state.clone();
                        let source = source.clone();
                        let imported_images = Arc::clone(&import_cache.imported_images);
                        let name = string_field(&source_collection, "Name")
                            .unwrap_or_else(|| "未命名合集".into());
                        async move {
                            let result = import_owner_artwork(
                                &state,
                                &source,
                                &source_collection,
                                "Collection",
                                collection_id,
                                &imported_images,
                            ).await;
                            (name, result)
                        }
                    }),
                )
                .buffer_unordered(IMPORT_IMAGE_CONCURRENCY);
                tokio::pin!(artwork_results);
                let mut artwork_processed = 0usize;
                while let Some((name, result)) = artwork_results.next().await {
                    artwork_processed += 1;
                    progress.processed += 1;
                    progress.phase = "artwork".into();
                    progress.current_name = Some(name.clone());
                    progress.current_type = Some("CollectionImage".into());
                    if let Err(error) = result {
                        progress.failed += 1;
                        library_failed = true;
                        progress.message = format!(
                            "合集图片导入失败 {name}（{artwork_processed} / {artwork_total}）：{error}"
                        );
                        tracing::warn!(collection = %name, %error, "Emby import could not import collection artwork");
                    } else {
                        progress.message = format!(
                            "正在导入合集图片：{artwork_processed} / {artwork_total}（{name}）"
                        );
                    }
                    yield Ok(progress.line());
                }
                start = start.saturating_add(page_len);
                if start >= page.total {
                    break;
                }
            }
            progress.processed += 1;
            if !library_failed {
                progress.imported += 1;
                progress.message = format!("合集 {} 导入完成", source_library.name);
                if let Err(record_error) =
                    import_jobs::mark_library_completed(&state.db, job_id, &source_library.id).await
                {
                    tracing::warn!(%job_id, library = %source_library.name, %record_error, "Cannot record completed Emby collection library status");
                }
            } else if let Err(record_error) = import_jobs::mark_library_failed(
                &state.db,
                job_id,
                &source_library.id,
                "部分合集或图片未成功导入，可重新导入此媒体库",
            )
            .await
            {
                tracing::warn!(%job_id, library = %source_library.name, %record_error, "Cannot record failed Emby collection library status");
            }
            yield Ok(progress.line());
        }

        for source_user in selected_users {
            progress.phase = "user".into();
            progress.current_name = Some(source_user.name.clone());
            progress.current_type = Some("User".into());
            progress.message = format!("正在导入用户：{}", source_user.name);
            yield Ok(progress.line());
            match import_user(
                &state,
                &source,
                source_user,
                &source_preview.server_id,
                &source_library_targets,
            ).await {
                Ok(UserImportOutcome::Imported) => {
                    progress.imported += 1;
                    progress.message = format!("用户 {} 已导入并默认禁用", source_user.name);
                }
                Ok(UserImportOutcome::Skipped) => {
                    progress.skipped += 1;
                    progress.message = format!("用户 {} 已存在，未覆盖", source_user.name);
                }
                Err(error) => {
                    progress.failed += 1;
                    progress.message = format!("用户 {} 导入失败：{}", source_user.name, error);
                }
            }
            progress.processed += 1;
            yield Ok(progress.line());
        }

        state.invalidate_all_visible_library_ids().await;
        state.invalidate_media_read_cache().await;
        progress.phase = "complete".into();
        progress.current_name = None;
        progress.current_type = None;
        progress.done = true;
        progress.message = format!(
            "导入完成：成功 {}，跳过 {}，失败 {}",
            progress.imported, progress.skipped, progress.failed
        );
        if progress.failed > 0 {
            tracing::warn!(
                imported = progress.imported,
                skipped = progress.skipped,
                failed = progress.failed,
                "Emby import completed with failures"
            );
        }
        yield Ok(progress.line());
    };

    tokio::pin!(output);
    let mut completed = false;
    while let Some(line) = output.next().await {
        let line = match line {
            Ok(line) => line,
            Err(never) => match never {},
        };
        let Ok(progress) = serde_json::from_slice::<MigrationProgress>(&line) else {
            tracing::error!(%job_id, "Cannot decode generated Emby import progress");
            continue;
        };
        let update = import_jobs::ProgressUpdate {
            phase: &progress.phase,
            current_name: progress.current_name.as_deref(),
            current_type: progress.current_type.as_deref(),
            processed: progress.processed,
            total: progress.total,
            imported: progress.imported,
            skipped: progress.skipped,
            failed: progress.failed,
            message: &progress.message,
            done: progress.done,
            error: progress.error.as_deref(),
        };
        if let Err(error) = import_jobs::update(&db, job_id, update).await {
            tracing::error!(%job_id, %error, "Cannot persist Emby import progress");
        }
        let job_state = if progress.done {
            if progress.error.is_some() {
                "Failed"
            } else {
                "Completed"
            }
        } else {
            "Running"
        };
        broadcast_state.broadcast_admin_ws(emby_core::state::WsMessage {
            message_type: "EmbyMigrationProgress".into(),
            data: json!({
                "JobId": job_id,
                "State": job_state,
                "Phase": progress.phase,
                "Processed": progress.processed,
                "Total": progress.total,
                "Imported": progress.imported,
                "Skipped": progress.skipped,
                "Failed": progress.failed,
                "Message": progress.message,
                "Done": progress.done,
                "Error": progress.error,
            }),
            message_id: Uuid::new_v4().to_string(),
        });
        completed = progress.done;
    }
    if !completed {
        let error = "后台导入任务意外结束";
        tracing::error!(%job_id, error, "Emby import job ended without completion progress");
        if let Err(update_error) = import_jobs::mark_failed(&db, job_id, error).await {
            tracing::error!(%job_id, %update_error, "Cannot mark unfinished Emby import as failed");
        }
        broadcast_state.broadcast_admin_ws(emby_core::state::WsMessage {
            message_type: "EmbyMigrationProgress".into(),
            data: json!({
                "JobId": job_id,
                "State": "Failed",
                "Done": true,
                "Error": error,
            }),
            message_id: Uuid::new_v4().to_string(),
        });
    }
}
