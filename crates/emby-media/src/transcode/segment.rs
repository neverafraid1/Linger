use super::*;

/// A segment URL must identify the output either by a matching numeric catalog/version
/// ID or by an explicit matching `MediaSourceId` (for non-numeric alias paths).
fn matches_segment_binding(
    original_id: &str,
    version_id: &str,
    bound_source: Option<&str>,
    requested_id: Option<&str>,
    explicit_source: Option<&str>,
) -> bool {
    let has_identity = requested_id.is_some() || explicit_source.is_some();
    has_identity
        && requested_id.is_none_or(|id| id == original_id || id == version_id)
        && explicit_source.is_none_or(|source| Some(source) == bound_source)
}

impl HlsSegmentOwnerMeta {
    pub fn matches_request(&self, requested_id: Option<&str>, source: Option<&str>) -> bool {
        matches_segment_binding(
            &self.request_meta.requested_item_id,
            &self.item_id,
            self.request_meta.media_source_id.as_deref(),
            requested_id,
            source,
        )
    }
}

impl TranscodeManager {
    /// Look up the owning HLS session/item metadata for a segment owned by `user_id`
    /// when `access_epoch` advanced and DB ACL/policy revalidation is required.
    pub fn hls_segment_owner_meta(
        &self,
        user_id: &str,
        segment_name: &str,
    ) -> Option<HlsSegmentOwnerMeta> {
        let storage_id = HlsSegmentName::parse(segment_name)?.storage_id;
        let output = self.hls_outputs.get(storage_id)?;
        if output.access.user_id != user_id {
            return None;
        }
        Some(HlsSegmentOwnerMeta {
            storage_id: storage_id.to_string(),
            session_id: output.session_id.clone(),
            item_id: output.access.item_id.clone(),
            request_meta: output.access.request_snapshot(),
        })
    }

    /// Advance the stored `access_epoch` of an HLS output after a fresh DB ACL &
    /// playback policy check succeeded, returning subsequent segments to the 0-DB fast path.
    pub fn refresh_hls_output_access_epoch(
        &self,
        storage_id: &str,
        user_id: &str,
        access_epoch: u64,
    ) {
        if let Some(output) = self.hls_outputs.get(storage_id)
            && output.access.user_id == user_id
        {
            output
                .access
                .access_epoch
                .store(access_epoch, Ordering::Release);
        }
    }

    /// Resolve a generated HLS segment while enforcing item ownership.
    pub async fn resolve_hls_segment(
        &self,
        item_id: &str,
        user_id: &str,
        segment_name: &str,
    ) -> AppResult<Option<PathBuf>> {
        self.segment_path(segment_name, user_id, |access| access.item_id == item_id)
            .await
    }

    /// Resolve a generated HLS segment in memory using the opaque 32-hex
    /// `storage_id` prefix, verifying user ownership, requested item/source
    /// binding, and access epoch so steady-state segment fetches avoid PG.
    pub async fn resolve_hls_segment_for_request(
        &self,
        requested_item_id: &str,
        media_source_id: Option<&str>,
        user_id: &str,
        access_epoch: u64,
        segment_name: &str,
    ) -> AppResult<Option<PathBuf>> {
        self.segment_path(segment_name, user_id, |access| {
            matches_segment_binding(
                &access.requested_item_id,
                &access.item_id,
                access.media_source_id.as_deref(),
                Some(requested_item_id),
                media_source_id,
            ) && access.access_epoch.load(Ordering::Acquire) == access_epoch
        })
        .await
    }

    async fn segment_path(
        &self,
        name: &str,
        user_id: &str,
        allowed: impl FnOnce(&HlsAccessContext) -> bool,
    ) -> AppResult<Option<PathBuf>> {
        let Some(segment) = HlsSegmentName::parse(name) else {
            return Ok(None);
        };
        let Some(output) = self.hls_outputs.get(segment.storage_id) else {
            return Ok(None);
        };
        if output.access.user_id != user_id || !allowed(&output.access) {
            return Ok(None);
        }
        output
            .last_access_unix
            .store(chrono::Utc::now().timestamp(), Ordering::Relaxed);
        let path = output.output_dir.join(segment.file_name);
        drop(output);

        match tokio::fs::try_exists(&path).await {
            Ok(true) => Ok(Some(path)),
            Ok(false) => Ok(None),
            Err(error) => Err(AppError::IoError(std::io::Error::new(
                error.kind(),
                format!("Cannot inspect HLS segment {}: {error}", path.display()),
            ))),
        }
    }
}
