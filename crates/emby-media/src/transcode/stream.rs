use super::*;

impl TranscodeManager {
    /// Start a direct stream transcode and return a byte stream.
    /// The stream is backed by FFmpeg's stdout.
    pub async fn start_stream(
        &self,
        params: TranscodeParams,
        session_id: String,
        device_id: String,
        item_id: String,
        user_id: Option<Uuid>,
    ) -> AppResult<DirectTranscodeStream> {
        let session_lock = self.session_locks.lock_for(session_id.clone());
        let _gate = session_lock.lock().await;
        let caller_uid = user_id.unwrap_or_else(Uuid::nil);
        if self.session_owned_by_other_caller(&session_id, caller_uid, &device_id) {
            return Err(AppError::Forbidden(
                "PlaySessionId belongs to another active session".into(),
            ));
        }
        let permit = self.begin_generation(&session_id, &device_id).await?;
        let args = build_stream_args(&params);
        debug!("FFmpeg stream args: {:?}", redacted_ffmpeg_args(&args));

        let mut command = media_command(&self.ffmpeg_path);
        command
            .args(&args)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let mut child = command
            .spawn()
            .map_err(|e| AppError::TranscodeError(format!("Failed to spawn FFmpeg: {e}")))?;

        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| AppError::TranscodeError("FFmpeg stdout unavailable".into()))?;

        // Spawn stderr monitor
        if let Some(stderr) = child.stderr.take() {
            spawn_stderr_monitor(stderr, session_id.clone(), "stream");
        }

        let is_remux_only = is_remux_only_params(&params);
        let exit_failed = Arc::new(AtomicBool::new(false));
        let _registration = self.lock_registry();
        let (cancel_tx, exit_rx) = self.track_child(
            child,
            TranscodeTaskInfo {
                session_id,
                user_id,
                device_id,
                item_id,
                is_remux_only,
                generation: Uuid::new_v4(),
            },
            None,
            None,
            Some(Arc::clone(&exit_failed)),
            permit,
        );

        Ok(DirectTranscodeStream {
            inner: CancelOnDropStream {
                inner: ReaderStream::with_capacity(stdout, 256 * 1024),
                cancel_tx,
            },
            exit_rx,
            exit_failed,
        })
    }
}
