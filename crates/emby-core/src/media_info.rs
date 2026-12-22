//! Database-agnostic technical media fields produced by probing or sidecar loading.

use serde_json::Value;

/// Extracted technical metadata columns persisted on `media_versions`.
#[derive(Debug, Clone)]
pub struct ProbedMediaFields {
    pub media_sources: Value,
    pub media_streams: Value,
    pub video_codec: Option<String>,
    pub audio_codec: Option<String>,
    pub width: Option<i32>,
    pub height: Option<i32>,
    pub frame_rate: Option<f32>,
    pub container: Option<String>,
    pub size: Option<i64>,
    pub bitrate: Option<i32>,
    pub run_time_ticks: Option<i64>,
    pub has_av_stream: bool,
}
