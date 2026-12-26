use super::*;

struct OwnedCodecParameters(*mut ffmpeg_sys_next::AVCodecParameters);

impl OwnedCodecParameters {
    fn new() -> Self {
        // SAFETY: `avcodec_parameters_alloc` returns a zero/default-initialized struct or NULL.
        let ptr = unsafe { ffmpeg_sys_next::avcodec_parameters_alloc() };
        assert!(!ptr.is_null(), "avcodec_parameters_alloc returned null");
        Self(ptr)
    }

    fn as_ptr(&self) -> *const ffmpeg_sys_next::AVCodecParameters {
        self.0
    }

    fn as_mut_ptr(&mut self) -> *mut ffmpeg_sys_next::AVCodecParameters {
        self.0
    }
}

impl Drop for OwnedCodecParameters {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` was allocated by `avcodec_parameters_alloc`.
            unsafe {
                ffmpeg_sys_next::avcodec_parameters_free(&mut self.0);
            }
        }
    }
}

#[test]
fn preserves_aac_lc_profile_and_positive_video_levels() {
    assert_eq!(
        audio_profile_name(
            ffmpeg_sys_next::AVCodecID::AV_CODEC_ID_AAC,
            AV_PROFILE_AAC_LOW
        ),
        Some("LC")
    );
    assert_eq!(
        audio_profile_name(
            ffmpeg_sys_next::AVCodecID::AV_CODEC_ID_DTS,
            AV_PROFILE_DTS_HD_MA_X
        ),
        Some("DTS:X")
    );
    assert_eq!(codec_level(41), Some(41.0));
    assert_eq!(codec_level(0), None);
}

#[test]
fn source_id_is_deterministic() {
    let id1 = generate_source_id("/media/movie.mkv");
    let id2 = generate_source_id("/media/movie.mkv");
    assert_eq!(id1, id2);
}

#[test]
fn source_id_differs_for_different_paths() {
    let id1 = generate_source_id("/media/a.mkv");
    let id2 = generate_source_id("/media/b.mkv");
    assert_ne!(id1, id2);
}

#[test]
fn sidecar_candidates_include_stem_and_full_filename_variants() {
    let strm = mediainfo_sidecar_candidates(Path::new("/media/三体.strm"));
    assert_eq!(
        strm,
        vec![
            PathBuf::from("/media/三体-mediainfo.json"),
            PathBuf::from("/media/三体.mediainfo.json"),
            PathBuf::from("/media/三体.strm-mediainfo.json"),
        ]
    );
}

#[test]
fn parses_emby_media_sources_sidecar_json() {
    let raw = br#"{
            "MediaSources": [{
                "Container": "mkv",
                "Size": 1234567890,
                "Bitrate": 15000000,
                "RunTimeTicks": 72000000000,
                "MediaStreams": [
                    { "Index": 0, "Type": "Video", "Codec": "hevc", "Width": 3840, "Height": 2160, "VideoRangeType": "DoviProfile8" },
                    { "Index": 1, "Type": "Audio", "Codec": "eac3", "Channels": 6, "Language": "chi" }
                ]
            }]
        }"#;
    let parsed = parse_mediainfo_sidecar(raw, "https://cdn.example.invalid/movie.mkv").unwrap();
    assert_eq!(parsed.source_info.run_time_ticks, Some(72_000_000_000));
    assert_eq!(
        parsed.source_info.media_streams[0]
            .video_range_type
            .as_deref(),
        Some("DoviProfile8")
    );
    assert_eq!(parsed.source_info.size, Some(1_234_567_890));
    assert_eq!(parsed.source_info.bitrate, Some(15_000_000));
    assert!(parsed.source_info.is_remote);
    assert_eq!(parsed.source_info.protocol, Some(MediaProtocol::Http));
    assert_eq!(parsed.source_info.media_streams.len(), 2);
}

#[test]
fn ffprobe_sidecar_preserves_field_types_and_fallbacks() -> Result<(), String> {
    let raw = br#"{"streams": [
            {"codec_type": "video", "disposition": {"attached_pic": 1}},
            {"codec_type": "video", "index": "9", "width": "1920", "height": 2147483648,
             "level": "41", "profile": "", "tags": {"language": " "},
             "disposition": {"attached_pic": "1", "default": -1, "forced": "1"}},
            {"codec_type": "audio", "channels": 2, "sample_rate": "48000", "channel_layout": ""}
        ]}"#;
    let parsed = parse_mediainfo_sidecar(raw, "/media/movie.mkv")?;
    let [video, audio] = parsed.source_info.media_streams.as_slice() else {
        panic!("expected video and audio without cover art");
    };
    assert_eq!(video.index, 1);
    assert_eq!((video.width, video.height, video.level), (None, None, None));
    assert!(video.profile.is_none());
    assert_eq!(video.language.as_deref(), Some(" "));
    assert!(video.is_default && !video.is_forced);
    assert_eq!(audio.sample_rate, Some(48_000));
    assert_eq!(audio.channel_layout.as_deref(), Some("stereo"));
    assert!(parsed.has_av_stream());
    assert!(!parsed.is_complete_for_playback());
    Ok(())
}

#[test]
fn parses_ffprobe_json_sidecar_and_computes_ticks_and_dovi() {
    let raw = r#"{
            "streams": [
                {
                    "index": 0,
                    "codec_type": "video",
                    "codec_name": "hevc",
                    "profile": "Main 10",
                    "width": 3840,
                    "height": 2160,
                    "pix_fmt": "yuv420p10le",
                    "avg_frame_rate": "24000/1001",
                    "disposition": { "default": 1, "forced": 0 },
                    "side_data_list": [{ "dv_profile": 5 }]
                },
                {
                    "index": 1,
                    "codec_type": "audio",
                    "codec_name": "dca",
                    "channels": 6,
                    "sample_rate": "48000",
                    "tags": { "language": "zh" }
                },
                {
                    "index": 2,
                    "codec_type": "subtitle",
                    "codec_name": "subrip",
                    "tags": { "language": "chi", "title": "简体中文" }
                }
            ],
            "format": {
                "format_name": "matroska,webm",
                "duration": "3600.5",
                "size": "4500000000",
                "bit_rate": "10000000"
            }
        }"#
    .as_bytes();
    let parsed = parse_mediainfo_sidecar(raw, "https://cdn.example.invalid/ep.mkv").unwrap();
    assert_eq!(parsed.source_info.run_time_ticks, Some(36_005_000_000));
    assert_eq!(
        parsed.source_info.media_streams[0]
            .video_range_type
            .as_deref(),
        Some("DoviProfile5")
    );
    assert_eq!(parsed.source_info.container.as_deref(), Some("matroska"));
    assert_eq!(parsed.source_info.size, Some(4_500_000_000));
    assert_eq!(parsed.source_info.bitrate, Some(10_000_000));
    assert_eq!(parsed.source_info.media_streams.len(), 3);
    assert_eq!(parsed.source_info.media_streams[0].bit_depth, Some(10));
    assert_eq!(
        parsed.source_info.media_streams[1].codec.as_deref(),
        Some("dts")
    );
    assert!(parsed.source_info.media_streams[2].is_text_subtitle_stream);
}

#[tokio::test]
async fn probe_strm_mediainfo_sidecar_reads_sibling_file_and_ignores_corrupt() {
    let dir = std::env::temp_dir().join(format!(
        "linlang-strm-sidecar-test-{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let strm_path = dir.join("Demo (2024).strm");
    std::fs::write(&strm_path, "https://cdn.example.invalid/demo.mkv").unwrap();
    let sidecar_path = dir.join("Demo (2024)-mediainfo.json");

    std::fs::write(&sidecar_path, "{broken json").unwrap();
    assert!(
        probe_mediainfo_sidecar(&strm_path, "https://cdn.example.invalid/demo.mkv", None)
            .await
            .is_none()
    );

    std::fs::write(
        &sidecar_path,
        r#"{"format":{"format_name":"mp4","duration":"120.0","size":"120000000","bit_rate":"8000000"},"streams":[{"index":0,"codec_type":"video","codec_name":"h264","width":1920,"height":1080}]}"#,
    )
    .unwrap();
    let loaded = probe_mediainfo_sidecar(&strm_path, "https://cdn.example.invalid/demo.mkv", None)
        .await
        .expect("valid sidecar should parse");
    assert_eq!(loaded.source_info.run_time_ticks, Some(1_200_000_000));
    assert_eq!(loaded.source_info.media_streams[0].width, Some(1920));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn parses_strm_assistant_array_sidecar_format_and_sanitizes_central_path() {
    let raw = br#"[{
            "MediaSourceInfo": {
                "Container": "mkv",
                "Size": 987654321,
                "Bitrate": 12000000,
                "RunTimeTicks": 54000000000,
                "MediaStreams": [
                    { "Index": 0, "Type": "Video", "Codec": "hevc", "Width": 3840, "Height": 2160 }
                ]
            }
        }]"#;
    let parsed = parse_mediainfo_sidecar(raw, "https://cdn.example.invalid/movie.mkv").unwrap();
    assert_eq!(parsed.source_info.run_time_ticks, Some(54_000_000_000));
    assert_eq!(parsed.source_info.size, Some(987_654_321));
    assert_eq!(parsed.source_info.media_streams[0].width, Some(3840));

    let central = central_mediainfo_sidecar_path(
        Path::new("/data"),
        Path::new("/../../CloudNAS/Movies/Inception (2010)/Inception.strm"),
    )
    .unwrap();
    assert_eq!(
        central,
        PathBuf::from("/data/mediainfo/CloudNAS/Movies/Inception (2010)/Inception-mediainfo.json")
    );
}

#[tokio::test]
async fn persist_mediainfo_sidecar_roundtrips_central_and_alongside_and_invalidates_stale_local() {
    use emby_core::state::MediaInfoPersistMode;

    let root = std::env::temp_dir().join(format!(
        "linlang-mediainfo-persist-{}",
        uuid::Uuid::new_v4().simple()
    ));
    let data_dir = root.join("data");
    let media_dir = root.join("media");
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&media_dir).unwrap();

    let mkv_path = media_dir.join("Movie (2025).mkv");
    std::fs::write(&mkv_path, vec![0u8; 4096]).unwrap();
    let strm_path = media_dir.join("Remote (2025).strm");
    std::fs::write(&strm_path, "https://cdn.example.invalid/remote.mkv").unwrap();

    let sample = parse_mediainfo_sidecar(
        br#"{"MediaSources":[{"Container":"mkv","Size":4096,"Bitrate":8000000,"RunTimeTicks":60000000000,"MediaStreams":[{"Index":0,"Type":"Video","Codec":"h264","Width":1920,"Height":1080}]}]}"#,
        mkv_path.to_str().unwrap(),
    )
    .unwrap();

    // Off writes nothing
    assert!(
        persist_mediainfo_sidecar(MediaInfoPersistMode::Off, &data_dir, &mkv_path, &sample)
            .await
            .unwrap()
            .is_none()
    );

    // Central mirror persists & loads for local file
    let central_written =
        persist_mediainfo_sidecar(MediaInfoPersistMode::Central, &data_dir, &mkv_path, &sample)
            .await
            .unwrap()
            .expect("central mode should write file");
    assert!(central_written.starts_with(data_dir.join("mediainfo")));

    let loaded_central =
        probe_mediainfo_sidecar(&mkv_path, mkv_path.to_str().unwrap(), Some(&data_dir))
            .await
            .expect("should load central mirror");
    assert_eq!(
        loaded_central.source_info.run_time_ticks,
        Some(60_000_000_000)
    );

    // Changing local video file size invalidates stale sidecar
    std::fs::write(&mkv_path, vec![1u8; 8192]).unwrap();
    assert!(
        probe_mediainfo_sidecar(&mkv_path, mkv_path.to_str().unwrap(), Some(&data_dir))
            .await
            .is_none(),
        "stale local mediainfo sidecar must be ignored when file size changes"
    );

    // Alongside mode writes sibling StrmAssistant JSON for .strm without invalidating on .strm file size
    // AND must never leak tokenized/credentialed remote STRM URLs onto disk.
    let remote_sample = parse_mediainfo_sidecar(
        br#"{"MediaSources":[{"Container":"mkv","Size":5000000000,"Bitrate":20000000,"RunTimeTicks":72000000000,"MediaStreams":[{"Index":0,"Type":"Video","Codec":"hevc","Width":3840,"Height":2160}]}]}"#,
        "https://user:supersecret@cdn.example.invalid/remote.mkv?token=signed-secret",
    )
    .unwrap();
    let sibling_written = persist_mediainfo_sidecar(
        MediaInfoPersistMode::Alongside,
        &data_dir,
        &strm_path,
        &remote_sample,
    )
    .await
    .unwrap()
    .expect("alongside mode should write sibling file");
    assert_eq!(
        sibling_written,
        media_dir.join("Remote (2025)-mediainfo.json")
    );
    let raw_on_disk = std::fs::read_to_string(&sibling_written).unwrap();
    assert!(
        !raw_on_disk.contains("supersecret") && !raw_on_disk.contains("signed-secret"),
        "persisted mediainfo sidecar must never write remote STRM credentials or tokens to disk"
    );

    let loaded_strm = probe_mediainfo_sidecar(
        &strm_path,
        "https://cdn.example.invalid/remote.mkv?token=rotated",
        Some(&data_dir),
    )
    .await
    .expect("strm sibling sidecar should load even with rotated token");
    assert_eq!(loaded_strm.source_info.size, Some(5_000_000_000));
    assert_eq!(loaded_strm.source_info.media_streams[0].width, Some(3840));

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn ffprobe_sidecar_derives_hdr_sdr_video_range_and_remote_probe_without_size_is_complete() {
    let hdr_json = br#"{
            "format": { "format_name": "matroska,webm", "duration": "120.0" },
            "streams": [
                {
                    "index": 0,
                    "codec_type": "video",
                    "codec_name": "hevc",
                    "width": 3840,
                    "height": 2160,
                    "color_range": "tv",
                    "color_transfer": "smpte2084",
                    "color_primaries": "bt2020",
                    "color_space": "bt2020nc"
                },
                {
                    "index": 1,
                    "codec_type": "audio",
                    "codec_name": "aac",
                    "channels": 2
                }
            ]
        }"#;
    let parsed = parse_mediainfo_sidecar(hdr_json, "https://cdn.example.invalid/movie.mkv")
        .expect("should parse HDR ffprobe JSON");
    let video = &parsed.source_info.media_streams[0];
    assert_eq!(
        video.video_range.as_deref(),
        Some("HDR"),
        "smpte2084 must produce VideoRange = HDR, not color_range tv/pc"
    );
    assert_eq!(
        video.extended_video_type,
        Some(emby_dto::enums::ExtendedVideoTypes::Hdr10)
    );
    assert!(
        parsed.is_complete_for_playback(),
        "Remote probe result with valid AV streams must not be rejected just because HEAD/size/bitrate is absent"
    );
}

mod native_probe;
