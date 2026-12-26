use super::*;

struct AvDictionary {
    ptr: *mut ffmpeg_sys_next::AVDictionary,
}

impl AvDictionary {
    fn new() -> Self {
        Self {
            ptr: std::ptr::null_mut(),
        }
    }

    fn set(&mut self, key: &str, value: &str) {
        let (Ok(c_key), Ok(c_val)) = (std::ffi::CString::new(key), std::ffi::CString::new(value))
        else {
            return;
        };
        // SAFETY: `self.ptr` is null or a valid `AVDictionary`; `av_dict_set` copies both C strings.
        unsafe {
            ffmpeg_sys_next::av_dict_set(&mut self.ptr, c_key.as_ptr(), c_val.as_ptr(), 0);
        }
    }

    fn as_mut_ptr(&mut self) -> *mut *mut ffmpeg_sys_next::AVDictionary {
        &mut self.ptr
    }
}

impl Drop for AvDictionary {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            // SAFETY: `self.ptr` is owned by `Self` and freed once on drop.
            unsafe {
                ffmpeg_sys_next::av_dict_free(&mut self.ptr);
            }
        }
    }
}

unsafe fn dict_get_str<'a>(
    dict: *const ffmpeg_sys_next::AVDictionary,
    key: &std::ffi::CStr,
) -> Option<&'a str> {
    if dict.is_null() {
        return None;
    }
    // SAFETY: `dict` is borrowed from a valid `AVStream` and `key` is NUL-terminated.
    unsafe {
        let entry = ffmpeg_sys_next::av_dict_get(dict, key.as_ptr(), std::ptr::null(), 0);
        if entry.is_null() || (*entry).value.is_null() {
            return None;
        }
        std::ffi::CStr::from_ptr((*entry).value).to_str().ok()
    }
}

struct ProbeInterruptState {
    deadline: std::time::Instant,
    timed_out: std::sync::atomic::AtomicBool,
}

unsafe extern "C" fn probe_interrupt_callback(opaque: *mut std::ffi::c_void) -> std::ffi::c_int {
    if opaque.is_null() {
        return 0;
    }
    // SAFETY: `opaque` points to a heap-pinned `ProbeInterruptState` that outlives
    // the `AVFormatContext` and is only dropped after `avformat_close_input`.
    let state = unsafe { &*opaque.cast::<ProbeInterruptState>() };
    if std::time::Instant::now() >= state.deadline {
        state
            .timed_out
            .store(true, std::sync::atomic::Ordering::Relaxed);
        1
    } else {
        0
    }
}

struct AvFormatInput {
    ctx: *mut ffmpeg_sys_next::AVFormatContext,
    _interrupt: Box<ProbeInterruptState>,
}

impl AvFormatInput {
    fn open(
        input: &str,
        error_path: &str,
        timeout: std::time::Duration,
        mut options: Option<AvDictionary>,
    ) -> AppResult<Self> {
        use std::sync::atomic::{AtomicBool, Ordering};

        let c_input = std::ffi::CString::new(input).map_err(|_| AppError::MediaProbeError {
            path: error_path.to_string(),
            reason: "Invalid media path: interior NUL byte".into(),
        })?;

        let interrupt = Box::new(ProbeInterruptState {
            deadline: std::time::Instant::now() + timeout,
            timed_out: AtomicBool::new(false),
        });

        // SAFETY: `avformat_alloc_context` allocates a fresh context; on `avformat_open_input`
        // failure FFmpeg frees `ctx` and sets it to NULL. `interrupt` remains at a stable heap
        // address inside `Self` until after `avformat_close_input` runs in `Drop`.
        unsafe {
            let mut ctx = ffmpeg_sys_next::avformat_alloc_context();
            if ctx.is_null() {
                return Err(AppError::MediaProbeError {
                    path: error_path.to_string(),
                    reason: "avformat_alloc_context returned null".into(),
                });
            }
            (*ctx).interrupt_callback.callback = Some(probe_interrupt_callback);
            (*ctx).interrupt_callback.opaque = std::ptr::from_ref(&*interrupt)
                .cast_mut()
                .cast::<std::ffi::c_void>();

            let dict_ptr = options
                .as_mut()
                .map_or(std::ptr::null_mut(), AvDictionary::as_mut_ptr);
            let open_rc = ffmpeg_sys_next::avformat_open_input(
                &mut ctx,
                c_input.as_ptr(),
                std::ptr::null(),
                dict_ptr,
            );
            if open_rc < 0 {
                if !ctx.is_null() {
                    ffmpeg_sys_next::avformat_free_context(ctx);
                }
                let err_msg = ffmpeg_error_string(open_rc);
                let reason = if interrupt.timed_out.load(Ordering::Relaxed) {
                    format!(
                        "Media probe timed out after {}s ({err_msg})",
                        timeout.as_secs().max(1)
                    )
                } else {
                    format!("Cannot open media: {err_msg}")
                };
                return Err(AppError::MediaProbeError {
                    path: error_path.to_string(),
                    reason,
                });
            }

            let guard = Self {
                ctx,
                _interrupt: interrupt,
            };
            let info_rc =
                ffmpeg_sys_next::avformat_find_stream_info(guard.ctx, std::ptr::null_mut());
            if info_rc < 0 {
                let err_msg = ffmpeg_error_string(info_rc);
                let reason = if guard._interrupt.timed_out.load(Ordering::Relaxed) {
                    format!(
                        "Media probe timed out after {}s ({err_msg})",
                        timeout.as_secs().max(1)
                    )
                } else {
                    format!("Cannot read stream info: {err_msg}")
                };
                return Err(AppError::MediaProbeError {
                    path: error_path.to_string(),
                    reason,
                });
            }
            Ok(guard)
        }
    }
}

impl Drop for AvFormatInput {
    fn drop(&mut self) {
        if !self.ctx.is_null() {
            // SAFETY: `self.ctx` was opened by `avformat_open_input` and is closed once here
            // before `self._interrupt` drops.
            unsafe {
                ffmpeg_sys_next::avformat_close_input(&mut self.ctx);
            }
        }
    }
}

fn ffmpeg_error_string(err: std::ffi::c_int) -> String {
    let mut buf = [0 as std::ffi::c_char; 128];
    // SAFETY: `buf` is a 128-byte stack buffer passed with its exact capacity.
    let rc = unsafe { ffmpeg_sys_next::av_strerror(err, buf.as_mut_ptr(), buf.len()) };
    if rc == 0 {
        // SAFETY: `av_strerror` guarantees NUL termination when returning 0.
        unsafe { std::ffi::CStr::from_ptr(buf.as_ptr()) }
            .to_string_lossy()
            .into_owned()
    } else {
        format!("AVERROR({err})")
    }
}

fn ensure_ffmpeg_network_initialized(error_path: &str) -> AppResult<()> {
    static NETWORK_INIT: OnceLock<Result<(), std::ffi::c_int>> = OnceLock::new();
    let res = *NETWORK_INIT.get_or_init(|| {
        // SAFETY: `avformat_network_init` is thread-safe and initialized once per process.
        let rc = unsafe { ffmpeg_sys_next::avformat_network_init() };
        if rc < 0 { Err(rc) } else { Ok(()) }
    });
    res.map_err(|rc| AppError::MediaProbeError {
        path: error_path.to_string(),
        reason: format!("ffmpeg network init failed: {}", ffmpeg_error_string(rc)),
    })
}

pub(super) fn codec_name_for_raw_id(codec_id: std::ffi::c_int) -> Option<String> {
    if codec_id == NONE_CODEC_ID_RAW || codec_id < 0 {
        return None;
    }
    unsafe extern "C" {
        #[link_name = "avcodec_get_name"]
        fn avcodec_get_name_raw(id: std::ffi::c_int) -> *const std::ffi::c_char;
    }
    // SAFETY: `avcodec_get_name` performs a static descriptor lookup and returns
    // `"unknown_codec"` for unrecognized integer IDs without opening a decoder.
    let raw = unsafe {
        let ptr = avcodec_get_name_raw(codec_id);
        if ptr.is_null() {
            return None;
        }
        std::ffi::CStr::from_ptr(ptr).to_str().ok()?
    };
    if raw.is_empty() || raw == "none" || raw == "unknown_codec" {
        return None;
    }
    Some(normalize_codec_name(raw).to_string())
}

fn rational_frame_rate(rate: ffmpeg_sys_next::AVRational) -> Option<f32> {
    (rate.den > 0 && rate.num > 0).then(|| rate.num as f32 / rate.den as f32)
}

/// Synchronous probe implementation — runs in a blocking thread.
pub(super) fn probe_sync(input: &str, force_direct_http: bool) -> AppResult<ProbeResult> {
    probe_sync_with_timeout(input, force_direct_http, MEDIA_PROBE_TIMEOUT)
}

pub(super) fn probe_sync_with_timeout(
    input: &str,
    force_direct_http: bool,
    timeout: std::time::Duration,
) -> AppResult<ProbeResult> {
    use ffmpeg_sys_next::AVMediaType;

    let error_path = if force_direct_http {
        redact_media_url(input)
    } else {
        input.to_string()
    };

    ensure_ffmpeg_network_initialized(&error_path)?;

    // Attach an `AVIOInterruptCB` deadline to every probe (local, FUSE, SMB,
    // and remote HTTP/RTSP) so a stalled mount or unresponsive remote endpoint
    // aborts cleanly and releases both the blocking thread and probe permit.
    let options = if force_direct_http {
        let mut dict = AvDictionary::new();
        dict.set("http_proxy", "");
        // libavformat otherwise permits an infinite network read timeout.
        // A dead STRM origin would permanently occupy both a blocking thread
        // and one of the process-wide probe permits.
        if supports_rw_timeout(input) {
            dict.set("rw_timeout", REMOTE_IO_TIMEOUT_MICROS);
            dict.set("timeout", REMOTE_IO_TIMEOUT_MICROS);
        } else if matches!(
            crate::strm::remote_media_protocol(input),
            Some(MediaProtocol::Rtsp)
        ) {
            dict.set("timeout", REMOTE_IO_TIMEOUT_MICROS);
        }
        Some(dict)
    } else {
        None
    };

    let format_input = AvFormatInput::open(input, &error_path, timeout, options)?;
    let ctx = format_input.ctx;

    let mut streams: Vec<MediaStream> = Vec::new();

    // SAFETY: `ctx` is an open, initialized `AVFormatContext` valid for the lifetime of `format_input`.
    let raw_streams: &[*mut ffmpeg_sys_next::AVStream] = unsafe {
        let nb = (*ctx).nb_streams as usize;
        if nb == 0 || (*ctx).streams.is_null() {
            &[]
        } else {
            std::slice::from_raw_parts((*ctx).streams, nb)
        }
    };

    let attached_pic_flag = ffmpeg_sys_next::AV_DISPOSITION_ATTACHED_PIC as std::ffi::c_int;
    let default_flag = ffmpeg_sys_next::AV_DISPOSITION_DEFAULT as std::ffi::c_int;
    let forced_flag = ffmpeg_sys_next::AV_DISPOSITION_FORCED as std::ffi::c_int;

    for (stream_idx, &stream_ptr) in raw_streams.iter().enumerate() {
        if stream_ptr.is_null() {
            continue;
        }
        // SAFETY: `stream_ptr` is a non-null element of `ctx->streams`.
        let (codecpar_ptr, disposition, metadata_ptr, avg_rate, r_rate) = unsafe {
            (
                (*stream_ptr).codecpar.cast_const(),
                (*stream_ptr).disposition,
                (*stream_ptr).metadata.cast_const(),
                (*stream_ptr).avg_frame_rate,
                (*stream_ptr).r_frame_rate,
            )
        };
        if codecpar_ptr.is_null() {
            continue;
        }
        // SAFETY: `codecpar_ptr` belongs to `stream_ptr`; reading enum fields as
        // raw `c_int` avoids Rust enum validity UB on corrupt container headers.
        let (codec_type_raw, codec_id_raw) = unsafe {
            (
                read_c_enum_as_int(std::ptr::addr_of!((*codecpar_ptr).codec_type)),
                read_c_enum_as_int(std::ptr::addr_of!((*codecpar_ptr).codec_id)),
            )
        };

        const VIDEO_TYPE: std::ffi::c_int = AVMediaType::AVMEDIA_TYPE_VIDEO as std::ffi::c_int;
        const AUDIO_TYPE: std::ffi::c_int = AVMediaType::AVMEDIA_TYPE_AUDIO as std::ffi::c_int;
        const SUBTITLE_TYPE: std::ffi::c_int =
            AVMediaType::AVMEDIA_TYPE_SUBTITLE as std::ffi::c_int;
        const ATTACHMENT_TYPE: std::ffi::c_int =
            AVMediaType::AVMEDIA_TYPE_ATTACHMENT as std::ffi::c_int;
        const DATA_TYPE: std::ffi::c_int = AVMediaType::AVMEDIA_TYPE_DATA as std::ffi::c_int;

        let stream_type = match codec_type_raw {
            VIDEO_TYPE => MediaStreamType::Video,
            AUDIO_TYPE => MediaStreamType::Audio,
            SUBTITLE_TYPE => MediaStreamType::Subtitle,
            ATTACHMENT_TYPE => MediaStreamType::Attachment,
            DATA_TYPE => MediaStreamType::Data,
            _ => MediaStreamType::Unknown,
        };

        if (disposition & attached_pic_flag) != 0
            || matches!(
                stream_type,
                MediaStreamType::Data | MediaStreamType::Unknown
            )
        {
            continue;
        }

        let mut ms = MediaStream {
            index: stream_idx as i32,
            stream_type: Some(stream_type.clone()),
            codec: codec_name_for_raw_id(codec_id_raw),
            is_default: (disposition & default_flag) != 0,
            is_forced: (disposition & forced_flag) != 0,
            ..Default::default()
        };

        match stream_type {
            MediaStreamType::Video => {
                // SAFETY: `codecpar_ptr` is non-null and owned by `stream_ptr`.
                unsafe { populate_video_stream_params(&mut ms, codecpar_ptr) };
                ms.average_frame_rate = rational_frame_rate(avg_rate);
                ms.real_frame_rate = rational_frame_rate(r_rate);

                // Check FFmpeg coded side data (`AV_PKT_DATA_DOVI_CONF`) first,
                // falling back to stream metadata tag `dv_profile`.
                let detected_dv = detect_dovi_profile_from_codecpar(codecpar_ptr).or_else(|| {
                    // SAFETY: `metadata_ptr` belongs to `stream_ptr` for this iteration.
                    unsafe { dict_get_str(metadata_ptr, c"dv_profile") }
                        .and_then(|dv| dv.parse::<u8>().ok())
                });
                apply_video_range_classification(&mut ms, detected_dv);
            }
            MediaStreamType::Audio => {
                // SAFETY: `codecpar_ptr` is non-null and owned by `stream_ptr`.
                unsafe { populate_audio_stream_params(&mut ms, codecpar_ptr) };
            }
            MediaStreamType::Subtitle => {
                set_embedded_subtitle_delivery(&mut ms);
            }
            MediaStreamType::Attachment => {
                // SAFETY: `metadata_ptr` belongs to `stream_ptr` for this iteration.
                ms.title = unsafe { dict_get_str(metadata_ptr, c"filename") }.map(String::from);
                ms.display_title = ms.title.clone();
            }
            _ => {}
        }

        // SAFETY: `metadata_ptr` belongs to `stream_ptr` for this iteration.
        unsafe {
            if let Some(lang) = dict_get_str(metadata_ptr, c"language") {
                ms.language = Some(lang.to_string());
            }
            if let Some(title) = dict_get_str(metadata_ptr, c"title") {
                ms.title = Some(title.to_string());
            }
        }

        streams.push(ms);
    }

    // Duration: ffmpeg AV_TIME_BASE = 1,000,000 (microseconds)
    // Emby ticks = 100 nanoseconds → multiply by 10
    let (duration_us, raw_bit_rate, container) = unsafe {
        let format_name = if !(*ctx).iformat.is_null() && !(*(*ctx).iformat).name.is_null() {
            std::ffi::CStr::from_ptr((*(*ctx).iformat).name)
                .to_str()
                .unwrap_or("")
        } else {
            ""
        };
        (
            (*ctx).duration,
            (*ctx).bit_rate,
            format_name.split(',').next().unwrap_or("").to_string(),
        )
    };
    let run_time_ticks = (duration_us > 0)
        .then(|| duration_us.checked_mul(10))
        .flatten();

    let size = if force_direct_http {
        // Read byte length directly from the already-opened libavformat
        // AVIOContext so remote STRM probes avoid an extra HTTP HEAD request.
        unsafe {
            let pb = (*ctx).pb;
            if !pb.is_null() {
                let s = ffmpeg_sys_next::avio_size(pb);
                (s > 0).then_some(s)
            } else {
                None
            }
        }
    } else {
        // runtime-guard: allow-blocking(spawn_blocking-media-probe)
        std::fs::metadata(input)
            .ok()
            .and_then(|metadata| i64::try_from(metadata.len()).ok())
    };

    let bitrate = if raw_bit_rate > 0 {
        i32::try_from(raw_bit_rate).ok()
    } else {
        size.zip(run_time_ticks)
            .and_then(|(s, ticks)| estimate_bitrate_from_size_and_ticks(s, ticks))
    };

    Ok(finalize_source(
        MediaSourceInfo {
            container: Some(container),
            size,
            run_time_ticks,
            bitrate,
            media_streams: streams,
            ..Default::default()
        },
        input,
        Some(force_direct_http),
    ))
}

/// Read `AVDOVIDecoderConfigurationRecord.dv_profile` (byte offset 2) from
/// FFmpeg's `AVCodecParameters::coded_side_data` (`AV_PKT_DATA_DOVI_CONF`).
pub(super) fn detect_dovi_profile_from_codecpar(
    codecpar: *const ffmpeg_sys_next::AVCodecParameters,
) -> Option<u8> {
    // SAFETY: Caller passes a valid `AVCodecParameters` pointer (or null). We
    // bounds-check `nb_coded_side_data`, pointer nullability, and side-data byte
    // length (`>= 3` for `dv_version_major`, `dv_version_minor`, `dv_profile`)
    // before reading byte 2.
    unsafe {
        if codecpar.is_null() {
            return None;
        }
        let count = (*codecpar).nb_coded_side_data;
        let side_data = (*codecpar).coded_side_data;
        if count <= 0 || side_data.is_null() {
            return None;
        }
        let entries = std::slice::from_raw_parts(side_data, count as usize);
        for entry in entries {
            if entry.type_ == ffmpeg_sys_next::AVPacketSideDataType::AV_PKT_DATA_DOVI_CONF
                && !entry.data.is_null()
                && entry.size >= 3
            {
                return Some(*entry.data.add(2));
            }
        }
        None
    }
}
