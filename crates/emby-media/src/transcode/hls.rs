use super::*;

impl TranscodeManager {
    /// Start an HLS transcode. Returns the playlist path and a process-exit watch receiver.
    pub async fn start_hls(
        &self,
        params: TranscodeParams,
        session_id: String,
        device_id: String,
        item_id: String,
        user_id: String,
        request_meta: HlsRequestMetadata,
    ) -> AppResult<HlsSessionHandle> {
        self.start_hls_inner(
            params,
            session_id,
            device_id,
            item_id,
            user_id,
            request_meta,
            false,
        )
        .await
    }

    /// Start a single-attempt software fallback HLS transcode after a hardware
    /// transcode exited unexpectedly before producing a playlist. Marks the
    /// session so subsequent `main.m3u8` refreshes reuse this software session
    /// instead of restarting the failing hardware encoder.
    pub async fn start_hls_software_fallback(
        &self,
        mut params: TranscodeParams,
        session_id: String,
        device_id: String,
        item_id: String,
        user_id: String,
        request_meta: HlsRequestMetadata,
    ) -> AppResult<HlsSessionHandle> {
        params.hw_accel = None;
        self.start_hls_inner(
            params,
            session_id,
            device_id,
            item_id,
            user_id,
            request_meta,
            true,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn start_hls_inner(
        &self,
        params: TranscodeParams,
        session_id: String,
        device_id: String,
        item_id: String,
        user_id: String,
        request_meta: HlsRequestMetadata,
        fell_back_to_software: bool,
    ) -> AppResult<HlsSessionHandle> {
        self.ensure_hls_reaper();
        let session_lock = self.session_locks.lock_for(session_id.clone());
        let _gate = session_lock.lock().await;
        self.start_hls_locked(
            params,
            session_id,
            device_id,
            item_id,
            user_id,
            request_meta,
            fell_back_to_software,
        )
        .await
    }

    /// Cheap lock-free probe used before checking whether a `main.m3u8` refresh
    /// can reuse an active/completed HLS session without querying the database.
    pub fn has_hls_session(&self, session_id: &str) -> bool {
        self.hls_sessions.contains_key(session_id)
    }

    /// Attempt to reuse an existing HLS session purely in memory when the
    /// request metadata (item, media source, permission/catalog epochs),
    /// device/user ownership, and request/encoder transcode parameters match.
    pub fn try_reuse_hls_session(
        &self,
        session_id: &str,
        device_id: &str,
        user_id: &str,
        request_meta: &HlsRequestMetadata,
        candidate_params: &TranscodeParams,
    ) -> Option<HlsSessionHandle> {
        let existing = self.hls_sessions.get(session_id)?;
        if existing.access.user_id != user_id || !existing.access.matches(request_meta) {
            return None;
        }
        let mut normalized = candidate_params.clone();
        normalized.input = existing.params.input.clone();
        normalized.source_video_codec = existing.params.source_video_codec.clone();
        if !existing.matches_params(normalized) {
            return None;
        }
        let output = self.hls_outputs.get(&existing.storage_id)?;
        if output.access.device_id != device_id {
            return None;
        }
        output
            .last_access_unix
            .store(chrono::Utc::now().timestamp(), Ordering::Relaxed);
        Some(existing.handle())
    }

    /// Read-only probe returning an existing reusable HLS playlist path when one
    /// already matches `(session_id, device_id, user_id, item_id, params)`, without
    /// acquiring a transcode slot or spawning FFmpeg (used by `HEAD main.m3u8` / `live.m3u8`).
    pub fn peek_existing_hls_playlist(
        &self,
        params: &TranscodeParams,
        session_id: &str,
        device_id: &str,
        item_id: &str,
        user_id: &str,
    ) -> Option<PathBuf> {
        let existing = self.hls_sessions.get(session_id)?;
        if existing.access.item_id != item_id || existing.access.user_id != user_id {
            return None;
        }
        let mut normalized = params.clone();
        normalized.play_session_id = existing.params.play_session_id.clone();
        if !existing.matches_params(normalized) {
            return None;
        }
        let output = self.hls_outputs.get(&existing.storage_id)?;
        if output.access.device_id != device_id {
            return None;
        }
        Some(existing.playlist_path.clone())
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn start_hls_locked(
        &self,
        params: TranscodeParams,
        session_id: String,
        device_id: String,
        item_id: String,
        user_id: String,
        request_meta: HlsRequestMetadata,
        fell_back_to_software: bool,
    ) -> AppResult<HlsSessionHandle> {
        let parsed_user_id = Uuid::parse_str(&user_id).ok();
        let caller_uid = parsed_user_id.unwrap_or_else(Uuid::nil);
        let non_uuid_user_mismatch = parsed_user_id.is_none()
            && !user_id.is_empty()
            && (self
                .hls_sessions
                .get(&session_id)
                .is_some_and(|s| !s.access.user_id.is_empty() && s.access.user_id != user_id)
                || self.hls_outputs.iter().any(|o| {
                    o.session_id == session_id
                        && !o.access.user_id.is_empty()
                        && o.access.user_id != user_id
                }));
        if self.session_owned_by_other_caller(&session_id, caller_uid, &device_id)
            || non_uuid_user_mismatch
        {
            return Err(AppError::Forbidden(
                "PlaySessionId belongs to another active session".into(),
            ));
        }

        if let Some(existing) = self.hls_sessions.get(&session_id)
            && existing.access.item_id == item_id
            && existing.access.user_id == user_id
            && existing.access.requested_item_id == request_meta.requested_item_id
            && existing.access.media_source_id == request_meta.media_source_id
            && existing.matches_params(params.clone())
            && let Some(output) = self.hls_outputs.get(&existing.storage_id)
            && output.access.device_id == device_id
        {
            // The slow path has just revalidated this exact source and owner.
            existing
                .access
                .access_epoch
                .store(request_meta.access_epoch, Ordering::Release);
            output
                .last_access_unix
                .store(chrono::Utc::now().timestamp(), Ordering::Relaxed);
            return Ok(existing.handle());
        }

        let permit = self.begin_generation(&session_id, &device_id).await?;
        // PlaySessionId is supplied by the client and is not a filesystem
        // identifier. Keep it for task tracking, but use an opaque local id
        // for every path passed to FFmpeg.
        let storage_id = Uuid::new_v4().simple().to_string();
        let output_dir = self.transcode_dir.join(&storage_id);
        tokio::fs::create_dir_all(&output_dir)
            .await
            .map_err(|e| AppError::TranscodeError(format!("Cannot create transcode dir: {e}")))?;

        let args = build_hls_output_args(&params, &output_dir, &storage_id);
        debug!("FFmpeg HLS args: {:?}", redacted_ffmpeg_args(&args));

        let mut command = media_command(&self.ffmpeg_path);
        command
            .args(&args)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped());
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                let _ = tokio::fs::remove_dir_all(&output_dir).await;
                return Err(AppError::TranscodeError(format!(
                    "Failed to spawn FFmpeg HLS: {error}"
                )));
            }
        };

        // Stderr monitor
        if let Some(stderr) = child.stderr.take() {
            spawn_stderr_monitor(stderr, session_id.clone(), "HLS");
        }

        let is_remux_only = is_remux_only_params(&params);
        let generation = Uuid::new_v4();
        let _registration = self.lock_registry();
        let access =
            HlsAccessContext::new(device_id.clone(), item_id.clone(), user_id, request_meta);
        self.hls_outputs.insert(
            storage_id.clone(),
            HlsOutputInfo {
                session_id: session_id.clone(),
                access: Arc::clone(&access),
                generation,
                is_remux_only,
                output_dir: output_dir.clone(),
                last_access_unix: Arc::new(AtomicI64::new(chrono::Utc::now().timestamp())),
                completed_at_unix: Arc::new(AtomicI64::new(0)),
                completed_successfully: Arc::new(AtomicBool::new(false)),
            },
        );
        self.hls_reaper_notify.notify_one();

        let playlist = output_dir.join(format!("{storage_id}.m3u8"));
        let (exit_tx, exit_rx) = watch::channel(false);
        let exit_failed = Arc::new(AtomicBool::new(false));
        self.hls_sessions.insert(
            session_id.clone(),
            HlsSessionInfo {
                storage_id: storage_id.clone(),
                access,
                params,
                fell_back_to_software,
                playlist_path: playlist.clone(),
                exit_tx: exit_tx.clone(),
                exit_failed: Arc::clone(&exit_failed),
            },
        );

        self.track_child(
            child,
            TranscodeTaskInfo {
                session_id: session_id.clone(),
                user_id: parsed_user_id,
                device_id,
                item_id,
                is_remux_only,
                generation,
            },
            Some(storage_id.clone()),
            Some(exit_tx),
            Some(Arc::clone(&exit_failed)),
            permit,
        );

        Ok(HlsSessionHandle {
            playlist_path: playlist,
            exit_rx,
            exit_failed,
        })
    }
}
