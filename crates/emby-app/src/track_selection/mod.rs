//! Pure semantic audio and subtitle track selection engine.
//!
//! Resolves effective per-user track preferences from global defaults and user
//! configuration, builds episode-invariant [`TrackFingerprint`]s for remembered
//! selections, and chooses default audio and subtitle stream indices according
//! to explicit requests, remembered selections, ordered language/variant rules,
//! and subtitle modes.

mod classify;
mod fingerprint;
mod language;
mod persistence;
mod preferences;
mod selection;
mod variants;

use classify::*;
use fingerprint::*;
use language::*;
pub use persistence::*;
use preferences::*;
use selection::*;
use variants::*;

use emby_core::state::{
    PlaybackTrackPreferences, sanitize_subtitle_mode, sanitize_track_language_tokens,
};
use emby_db::repo::track_selections::UserTrackSelectionRow;
use emby_dto::{enums::MediaStreamType, media_source::MediaStream};
use serde::{Deserialize, Serialize};
use serde_json::Value;

const DEFAULT_CHINESE_SUBTITLE_ORDER: [&str; 5] = [
    "zh-hans-bilingual",
    "zh-hans",
    "zh-hant-bilingual",
    "zh-hant",
    "zho",
];

/// Semantic identity of a chosen audio or subtitle track that stays stable
/// across episodes even when stream indices shift and episode filenames change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct TrackFingerprint {
    pub disabled: bool,
    pub language: Option<String>,
    pub variant: Option<String>,
    pub signature_label: Option<String>,
    pub codec: Option<String>,
    pub is_external: bool,
    pub is_forced: bool,
    pub is_hearing_impaired: bool,
    pub stream_index: Option<i32>,
}

impl TrackFingerprint {
    pub fn disabled() -> Self {
        Self {
            disabled: true,
            ..Self::default()
        }
    }

    pub fn from_stream(stream: &MediaStream, media_path: Option<&str>) -> Self {
        let info = classify_stream(stream, media_path);
        Self {
            disabled: false,
            language: info.language,
            variant: info.variant,
            signature_label: info.signature_label,
            codec: info.codec,
            is_external: stream.is_external,
            is_forced: stream.is_forced,
            is_hearing_impaired: info.is_hearing_impaired,
            stream_index: Some(stream.index),
        }
    }
}

/// Remembered audio and subtitle selections loaded from PostgreSQL for an item
/// and optionally its parent series.
#[derive(Debug, Clone, Default)]
pub struct RememberedTracks {
    pub item_audio: Option<TrackFingerprint>,
    pub series_audio: Option<TrackFingerprint>,
    pub item_subtitle: Option<TrackFingerprint>,
    pub series_subtitle: Option<TrackFingerprint>,
}

impl RememberedTracks {
    pub fn from_rows(rows: &[UserTrackSelectionRow]) -> Self {
        let mut out = Self::default();
        for row in rows {
            let Ok(fingerprint) = serde_json::from_value::<TrackFingerprint>(row.selection.clone())
            else {
                continue;
            };
            match (row.scope_type.as_str(), row.track_type.as_str()) {
                ("item", "audio") => out.item_audio = Some(fingerprint),
                ("series", "audio") => out.series_audio = Some(fingerprint),
                ("item", "subtitle") => out.item_subtitle = Some(fingerprint),
                ("series", "subtitle") => out.series_subtitle = Some(fingerprint),
                _ => {}
            }
        }
        out
    }
}

/// Effective track selection preferences after merging global defaults with
/// per-user overrides and legacy Emby client fields.
#[derive(Debug, Clone)]
pub struct EffectiveTrackPreferences {
    pub audio_language_order: Vec<String>,
    pub subtitle_language_order: Vec<String>,
    pub subtitle_mode: String,
    pub prefer_external_subtitles: bool,
    pub prefer_ass_subtitles: bool,
    pub prefer_text_subtitles: bool,
    pub remember_audio_selections: bool,
    pub remember_subtitle_selections: bool,
}

impl EffectiveTrackPreferences {
    pub fn resolve(global: &PlaybackTrackPreferences, user_config: &Value) -> Self {
        let remember_audio_selections = user_bool(user_config, "RememberAudioSelections", true);
        let remember_subtitle_selections =
            user_bool(user_config, "RememberSubtitleSelections", true);

        let subtitle_mode = resolve_subtitle_mode(global, user_config);
        let audio_language_order = resolve_audio_language_order(global, user_config);
        let subtitle_language_order = resolve_subtitle_language_order(global, user_config);

        let prefer_external_subtitles = user_bool(
            user_config,
            "LinlangPreferExternalSubtitles",
            global.prefer_external_subtitles,
        );
        let prefer_ass_subtitles = user_bool(
            user_config,
            "LinlangPreferAssSubtitles",
            global.prefer_ass_subtitles,
        );
        let prefer_text_subtitles = user_bool(
            user_config,
            "LinlangPreferTextSubtitles",
            global.prefer_text_subtitles,
        );

        Self {
            audio_language_order,
            subtitle_language_order,
            subtitle_mode,
            prefer_external_subtitles,
            prefer_ass_subtitles,
            prefer_text_subtitles,
            remember_audio_selections,
            remember_subtitle_selections,
        }
    }
}

/// Resolved default stream indices for a playback session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SelectedTracks {
    pub audio_index: Option<i32>,
    pub subtitle_index: Option<i32>,
}

/// Selects default audio and subtitle stream indices according to:
/// 1. Explicit client requests (`requested_subtitle == Some(-1)` disables subtitles)
/// 2. Remembered track fingerprints (`item` scope first, then `series` scope)
/// 3. Ordered language/variant preferences and `SubtitleMode`
/// 4. Container default / non-commentary fallback for audio
pub fn select_default_tracks(
    streams: &[MediaStream],
    media_path: Option<&str>,
    prefs: &EffectiveTrackPreferences,
    remembered: &RememberedTracks,
    requested_audio: Option<i32>,
    requested_subtitle: Option<i32>,
) -> SelectedTracks {
    ClassifiedTracks::new(streams, media_path).select(
        prefs,
        remembered,
        requested_audio,
        requested_subtitle,
    )
}

pub struct ClassifiedTracks<'a> {
    audio: Vec<ClassifiedStream<'a>>,
    subtitles: Vec<ClassifiedStream<'a>>,
}

impl<'a> ClassifiedTracks<'a> {
    pub fn new(streams: &'a [MediaStream], media_path: Option<&str>) -> Self {
        let mut audio = Vec::new();
        let mut subtitles = Vec::new();
        for stream in streams {
            match stream.stream_type {
                Some(MediaStreamType::Audio) => audio.push(classify_stream(stream, media_path)),
                Some(MediaStreamType::Subtitle) => {
                    subtitles.push(classify_stream(stream, media_path))
                }
                _ => {}
            }
        }
        Self { audio, subtitles }
    }

    pub fn select(
        &self,
        prefs: &EffectiveTrackPreferences,
        remembered: &RememberedTracks,
        requested_audio: Option<i32>,
        requested_subtitle: Option<i32>,
    ) -> SelectedTracks {
        let audio_index = select_audio_track(&self.audio, prefs, remembered, requested_audio);
        let selected_audio = audio_index.and_then(|idx| {
            self.audio
                .iter()
                .find(|candidate| candidate.stream.index == idx)
        });
        let subtitle_index = select_subtitle_track(
            &self.subtitles,
            selected_audio,
            prefs,
            remembered,
            requested_subtitle,
        );

        SelectedTracks {
            audio_index,
            subtitle_index,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SubtitleFormatClass {
    Ass,
    Text,
    Image,
}

#[derive(Debug, Clone)]
struct ClassifiedStream<'a> {
    stream: &'a MediaStream,
    language: Option<String>,
    variant: Option<String>,
    signature_label: Option<String>,
    codec: Option<String>,
    is_hearing_impaired: bool,
    is_commentary: bool,
    subtitle_format: SubtitleFormatClass,
}

#[cfg(test)]
mod tests;
