use super::*;

/// Queue missing media-info probes without holding the caller open. Emby
/// returns the current item immediately and fills technical facts in the
/// background; this is important for remote STRM files where ffprobe may wait
/// on a cloud drive.
pub(crate) fn queue_missing_playback_media_info(
    state: &ApiState,
    rows: &[emby_db::models::MediaItemRow],
) {
    queue_probes(state, rows, Default::default());
}

type CheckedSidecars = std::collections::HashMap<i64, String>;

pub(super) fn queue_probes(
    state: &ApiState,
    rows: &[emby_db::models::MediaItemRow],
    mut checked: CheckedSidecars,
) {
    use std::sync::Arc;
    let affected_ids = std::cell::OnceCell::<Arc<[i64]>>::new();
    for row in rows {
        let item_id = row.id;
        if !media_info_is_missing(row) {
            continue;
        }
        let Some(probe_claim) = state.try_claim_media_info_probe(item_id) else {
            continue;
        };
        let state = state.clone();
        let checked = checked
            .remove(&item_id)
            .and_then(|target| Some((row.path.as_deref()?.trim().to_owned(), target)));
        let affected_ids =
            Arc::clone(affected_ids.get_or_init(|| rows.iter().map(|row| row.id).collect()));
        tokio::spawn(async move {
            let _probe_claim = probe_claim;
            match probe_media_info_on_demand(&state, item_id, checked).await {
                Ok(true) => {
                    // Only invalidate detail entries for this item/version
                    // group so a single background probe does not flush global
                    // home/browse caches for all concurrent users.
                    state.invalidate_item_detail_caches(&affected_ids).await;
                }
                Ok(false) => {}
                Err(error) => {
                    tracing::warn!(item_id = %item_id, error = %error, "Background media probe failed")
                }
            }
        });
    }
}

fn media_info_is_missing(row: &emby_db::models::MediaItemRow) -> bool {
    if !matches!(
        row.r#type.as_str(),
        "Movie" | "Episode" | "Video" | "Trailer"
    ) {
        return false;
    }
    let sources = match row.media_sources.as_array() {
        Some(arr) => arr.as_slice(),
        None => {
            if !row.media_sources.is_null() {
                tracing::warn!(
                    item_id = %row.id,
                    "media_sources JSONB is not an array; skipping automatic re-probe"
                );
                return false;
            }
            &[]
        }
    };
    let streams = match row.media_streams.as_array() {
        Some(arr) => arr.as_slice(),
        None => {
            if !row.media_streams.is_null() {
                tracing::warn!(
                    item_id = %row.id,
                    "media_streams JSONB is not an array; skipping automatic re-probe"
                );
                return false;
            }
            &[]
        }
    };
    let size = sources
        .iter()
        .filter_map(|source| source.get("Size").and_then(Value::as_i64))
        .chain(row.size)
        .max()
        .unwrap_or(0);
    let is_audio_or_video = |stream: &Value| {
        stream
            .get("Type")
            .and_then(Value::as_str)
            .is_some_and(|kind| {
                kind.eq_ignore_ascii_case("Video") || kind.eq_ignore_ascii_case("Audio")
            })
    };
    let has_audio_or_video = streams.iter().any(is_audio_or_video)
        || sources.iter().any(|source| {
            source
                .get("MediaStreams")
                .and_then(Value::as_array)
                .is_some_and(|s| s.iter().any(is_audio_or_video))
        });
    let is_remote = row
        .play_path()
        .is_some_and(emby_media::strm::is_remote_target);
    !media_info_facts_are_complete(is_remote, size, has_audio_or_video)
}

/// Synchronously load local or central mirrored `-mediainfo.json` sidecars
/// for items with missing technical metadata. Because the sidecar is a tiny
/// local JSON file, this returns complete MediaStreams/RunTimeTicks on the very
/// first `PlaybackInfo` call without opening the media file or remote stream.
pub(super) async fn hydrate_strm_mediainfo_sidecars_inline(
    state: &ApiState,
    rows: &mut [emby_db::models::MediaItemRow],
) -> CheckedSidecars {
    use emby_media::probe::SidecarLookup;
    let mut checked = CheckedSidecars::new();
    let prefer_sidecar = state
        .runtime_config
        .read()
        .await
        .enhancements
        .prefer_strm_mediainfo_sidecar;
    if !prefer_sidecar {
        return checked;
    }
    let data_dir = state.config.data_dir.clone();
    let mut hydrated_any = false;
    for row in rows.iter_mut() {
        if !media_info_is_missing(row) {
            continue;
        }
        let Some(media_path) = row
            .path
            .as_deref()
            .map(str::trim)
            .filter(|path| !path.is_empty())
        else {
            continue;
        };
        let target = match media_source_for_probe(row).await {
            Ok(Some(source)) => source.as_ffmpeg_input(),
            _ => continue,
        };
        let probe_result = match emby_media::probe::lookup_sidecar(
            std::path::Path::new(media_path),
            &target,
            Some(&data_dir),
            None,
            None,
        )
        .await
        {
            SidecarLookup::Found(result) if result.is_complete_for_playback() => *result,
            SidecarLookup::Missing | SidecarLookup::Found(_) => {
                checked.insert(row.id, target);
                continue;
            }
            SidecarLookup::Retry => continue,
        };
        let item_lock = state.media_info_probe_lock(row.id);
        let _item_guard = item_lock.lock().await;
        match persist_probe_result(state, row, &probe_result).await {
            Ok(()) => {
                hydrated_any = true;
                match emby_db::repo::items::get_by_id(&state.db, row.id).await {
                    Ok(Some(updated)) => *row = updated,
                    Ok(None) => {}
                    Err(error) => {
                        tracing::warn!(item_id = row.id, %error, "Cannot reload hydrated item")
                    }
                }
            }
            Err(error) => {
                tracing::warn!(
                    item_id = %row.id,
                    %error,
                    "Failed to persist mediainfo sidecar during PlaybackInfo"
                );
            }
        }
    }
    if hydrated_any {
        let affected_ids: Vec<i64> = rows.iter().map(|row| row.id).collect();
        state.invalidate_item_detail_caches(&affected_ids).await;
    }
    checked
}

async fn persist_probe_result(
    state: &ApiState,
    current: &emby_db::models::MediaItemRow,
    probe_result: &emby_media::probe::ProbeResult,
) -> AppResult<()> {
    emby_db::repo::items::persist_probed_media(&state.db, current.id, &probe_result.to_db_fields())
        .await?;
    tracing::info!(item_id = %current.id, name = %current.name, "Probed missing media info on demand");

    Ok(())
}

async fn probe_media_info_on_demand(
    state: &ApiState,
    item_id: i64,
    checked: Option<(String, String)>,
) -> AppResult<bool> {
    // PlaybackInfo is commonly requested more than once while a client opens
    // an item.  Serialize probes for this item, then re-read after waiting so
    // followers reuse the first request's persisted result instead of opening
    // the same local file or remote STRM target again.
    let item_lock = state.media_info_probe_lock(item_id);
    let _item_guard = item_lock.lock().await;

    let Some(current) = emby_db::repo::items::get_by_id(&state.db, item_id).await? else {
        return Ok(false);
    };
    if !media_info_is_missing(&current) {
        return Ok(false);
    }

    let Some(source) = crate::media_io::media_source_for_probe(&current).await? else {
        return Ok(false);
    };
    let (prefer_sidecar, persist_mode) = {
        let rt = state.runtime_config.read().await;
        (
            rt.enhancements.prefer_strm_mediainfo_sidecar,
            rt.enhancements.persist_media_info_mode,
        )
    };
    let Some(resolved) =
        emby_media::probe::resolve_media_probe(emby_media::probe::MediaProbeRequest {
            intent: emby_media::probe::ProbeIntent::Playback,
            source: &source,
            media_path: current.path.as_deref().map(std::path::Path::new),
            data_dir: &state.config.data_dir,
            prefer_sidecar: prefer_sidecar
                && !checked.is_some_and(|(path, target)| {
                    current.path.as_deref().map(str::trim) == Some(path.as_str())
                        && target == source.as_ffmpeg_input()
                }),
            persist_mode,
            allow_live_probe: true,
            allow_remote_strm_probe: true,
            remote_strm_interval_ms: 0,
            probe_semaphore: &state.probe_semaphore,
            background_cpu_budget: None,
            background_probe_gate: None,
            remote_strm_throttle: None,
            known_sibling_sidecar: None,
            check_central_sidecar: true,
            known_local_file_size: None,
        })
        .await?
    else {
        return Ok(false);
    };
    if !resolved.is_complete_for_playback() {
        return Ok(false);
    }
    persist_probe_result(state, &current, &resolved).await?;
    Ok(true)
}
