//! Pure semantic audio and subtitle track selection engine.
//!
//! Resolves effective per-user track preferences from global defaults and user
//! configuration, builds episode-invariant [`TrackFingerprint`]s for remembered
//! selections, and chooses default audio and subtitle stream indices according
//! to explicit requests, remembered selections, ordered language/variant rules,
//! and subtitle modes.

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
    let audio_streams: Vec<ClassifiedStream<'_>> = streams
        .iter()
        .filter(|s| s.stream_type == Some(MediaStreamType::Audio))
        .map(|s| classify_stream(s, media_path))
        .collect();
    let subtitle_streams: Vec<ClassifiedStream<'_>> = streams
        .iter()
        .filter(|s| s.stream_type == Some(MediaStreamType::Subtitle))
        .map(|s| classify_stream(s, media_path))
        .collect();

    let audio_index = select_audio_track(&audio_streams, prefs, remembered, requested_audio);
    let selected_audio = audio_index.and_then(|idx| {
        audio_streams
            .iter()
            .find(|candidate| candidate.stream.index == idx)
    });
    let subtitle_index = select_subtitle_track(
        &subtitle_streams,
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

// ---------------------------------------------------------------------------
// Preference resolution helpers
// ---------------------------------------------------------------------------

fn user_bool(config: &Value, key: &str, default: bool) -> bool {
    config.get(key).and_then(Value::as_bool).unwrap_or(default)
}

fn user_non_empty_str<'a>(config: &'a Value, key: &str) -> Option<&'a str> {
    config
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn user_string_array(config: &Value, key: &str) -> Option<Vec<String>> {
    let arr = config.get(key)?.as_array()?;
    let raw: Vec<&str> = arr.iter().filter_map(Value::as_str).collect();
    let sanitized = sanitize_track_language_tokens(raw);
    (!sanitized.is_empty()).then_some(sanitized)
}

fn resolve_subtitle_mode(global: &PlaybackTrackPreferences, user_config: &Value) -> String {
    crate::user_helpers::resolve_effective_subtitle_mode(user_config, &global.subtitle_mode)
}

fn resolve_audio_language_order(
    global: &PlaybackTrackPreferences,
    user_config: &Value,
) -> Vec<String> {
    if let Some(custom) = user_string_array(user_config, "LinlangAudioLanguageOrder") {
        return custom;
    }
    let play_default = user_bool(user_config, "PlayDefaultAudioTrack", true);
    if !play_default
        && let Some(raw_pref) = user_non_empty_str(user_config, "AudioLanguagePreference")
        && let Some(token) = normalize_pref_token(raw_pref, true)
    {
        return if token == "original" {
            vec![token]
        } else {
            vec![token, "original".to_string()]
        };
    }
    sanitize_track_language_tokens(&global.audio_language_order)
}

fn resolve_subtitle_language_order(
    global: &PlaybackTrackPreferences,
    user_config: &Value,
) -> Vec<String> {
    if let Some(custom) = user_string_array(user_config, "LinlangSubtitleLanguageOrder") {
        return custom;
    }
    if let Some(raw_pref) = user_non_empty_str(user_config, "SubtitleLanguagePreference")
        && let Some(token) = normalize_pref_token(raw_pref, false)
    {
        if token == "zho" {
            return expand_chinese_subtitle_order(global);
        }
        return vec![token];
    }
    sanitize_track_language_tokens(&global.subtitle_language_order)
}

fn expand_chinese_subtitle_order(global: &PlaybackTrackPreferences) -> Vec<String> {
    let global_chinese: Vec<String> =
        sanitize_track_language_tokens(&global.subtitle_language_order)
            .into_iter()
            .filter(|token| is_chinese_pref_token(token))
            .collect();
    if !global_chinese.is_empty() {
        return global_chinese;
    }
    DEFAULT_CHINESE_SUBTITLE_ORDER
        .into_iter()
        .map(str::to_string)
        .collect()
}

fn is_chinese_pref_token(token: &str) -> bool {
    token.starts_with("zh-") || matches!(token, "zho" | "yue" | "chi" | "zh" | "cmn")
}

fn normalize_pref_token(raw: &str, is_audio: bool) -> Option<String> {
    let lower = raw.trim().to_ascii_lowercase().replace('_', "-");
    if lower.is_empty() {
        return None;
    }
    match lower.as_str() {
        "original" => return Some("original".to_string()),
        "zh-mandarin" | "zh-cmn" | "cmn" if is_audio => return Some("zh-mandarin".to_string()),
        "zh-cantonese" | "zh-yue" | "yue" if is_audio => return Some("zh-cantonese".to_string()),
        "zh-hans-bilingual" | "zh-hans" | "zh-hant-bilingual" | "zh-hant" => {
            return Some(lower);
        }
        "zh-cn" | "zh-sg" | "zh-chs" | "chs" if !is_audio => {
            return Some("zh-hans".to_string());
        }
        "zh-tw" | "zh-hk" | "zh-mo" | "zh-cht" | "cht" if !is_audio => {
            return Some("zh-hant".to_string());
        }
        _ => {}
    }
    normalize_language_code(&lower)
}

// ---------------------------------------------------------------------------
// Stream classification
// ---------------------------------------------------------------------------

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

fn classify_stream<'a>(stream: &'a MediaStream, media_path: Option<&str>) -> ClassifiedStream<'a> {
    let external_suffix = if stream.is_external {
        extract_stream_external_suffix(stream, media_path)
    } else {
        None
    };
    let is_subtitle = stream.stream_type == Some(MediaStreamType::Subtitle);
    let is_audio = stream.stream_type == Some(MediaStreamType::Audio);

    let signature_label = build_signature_label(stream, external_suffix.as_deref());
    let base_lang = stream.language.as_deref().and_then(normalize_language_code);

    let variant = if is_audio {
        detect_audio_variant(stream)
    } else if is_subtitle {
        detect_subtitle_variant(stream, external_suffix.as_deref())
    } else {
        None
    };

    let language = resolve_classified_language(
        stream,
        base_lang,
        variant.as_deref(),
        external_suffix.as_deref(),
        is_subtitle,
    );
    let is_hearing_impaired = stream
        .is_hearing_impaired
        .unwrap_or_else(|| detect_hearing_impaired(stream, external_suffix.as_deref()));
    let is_commentary = is_audio && detect_commentary(stream);
    let subtitle_format = if is_subtitle {
        classify_subtitle_format(stream)
    } else {
        SubtitleFormatClass::Text
    };

    ClassifiedStream {
        stream,
        language,
        variant,
        signature_label,
        codec: canonical_codec(stream),
        is_hearing_impaired,
        is_commentary,
        subtitle_format,
    }
}

fn resolve_classified_language(
    stream: &MediaStream,
    base_lang: Option<String>,
    variant: Option<&str>,
    external_suffix: Option<&str>,
    is_subtitle: bool,
) -> Option<String> {
    match variant {
        Some("zh-cantonese") => return Some("yue".to_string()),
        Some("zh-mandarin" | "zh-hans-bilingual" | "zh-hans" | "zh-hant-bilingual" | "zh-hant") => {
            return Some("zho".to_string());
        }
        _ => {}
    }

    if let Some(lang) = base_lang {
        return Some(lang);
    }

    if let Some(suffix) = external_suffix
        && let Some(lang) = infer_language_from_text(suffix, is_subtitle)
    {
        return Some(lang);
    }

    if let Some(title) = stream.title.as_deref()
        && let Some(lang) = infer_language_from_text(title, is_subtitle)
    {
        return Some(lang);
    }

    if !stream.is_external
        && let Some(display) = stream.display_title.as_deref()
        && let Some(lang) = infer_language_from_text(display, is_subtitle)
    {
        return Some(lang);
    }

    None
}

fn build_signature_label(stream: &MediaStream, external_suffix: Option<&str>) -> Option<String> {
    if stream.is_external {
        if let Some(suffix) = external_suffix {
            return Some(suffix.to_string());
        }
        return normalize_label(stream.title.as_deref());
    }
    normalize_label(stream.title.as_deref())
        .or_else(|| normalize_label(stream.display_title.as_deref()))
}

fn normalize_label(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lowered = collapse_whitespace(&trimmed.to_lowercase());
    (!lowered.is_empty()).then_some(lowered)
}

fn collapse_whitespace(input: &str) -> String {
    input.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn canonical_codec(stream: &MediaStream) -> Option<String> {
    let raw = stream
        .codec
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase)
        .or_else(|| stream.path.as_deref().and_then(file_extension_lower))?;
    let normalized = match raw.as_str() {
        "srt" => "subrip",
        "vtt" => "webvtt",
        "hdmv_pgs_subtitle" | "pgssub" => "pgs",
        other => other,
    };
    Some(normalized.to_string())
}

fn classify_subtitle_format(stream: &MediaStream) -> SubtitleFormatClass {
    let codec = stream
        .codec
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase)
        .or_else(|| stream.path.as_deref().and_then(file_extension_lower))
        .unwrap_or_default();

    match codec.as_str() {
        "ass" | "ssa" => SubtitleFormatClass::Ass,
        "hdmv_pgs_subtitle" | "pgssub" | "pgs" | "dvd_subtitle" | "dvdsub" | "vobsub"
        | "dvb_subtitle" | "dvbsub" | "xsub" | "sup" | "idx" | "sub" => SubtitleFormatClass::Image,
        "subrip" | "srt" | "webvtt" | "vtt" | "mov_text" | "text" | "ttml" | "sami" | "smi" => {
            SubtitleFormatClass::Text
        }
        _ if stream.is_text_subtitle_stream => SubtitleFormatClass::Text,
        _ => SubtitleFormatClass::Image,
    }
}

// ---------------------------------------------------------------------------
// External subtitle suffix extraction
// ---------------------------------------------------------------------------

fn extract_stream_external_suffix(
    stream: &MediaStream,
    media_path: Option<&str>,
) -> Option<String> {
    if let Some(path) = stream.path.as_deref()
        && let Some(suffix) = extract_external_suffix(path, media_path)
    {
        return Some(suffix);
    }
    if let Some(display) = stream.display_title.as_deref()
        && let Some(suffix) = extract_external_suffix(display, media_path)
    {
        return Some(suffix);
    }
    None
}

fn strip_query_and_fragment(path: &str) -> &str {
    path.split(['?', '#']).next().unwrap_or(path)
}

fn file_name_of(path: &str) -> &str {
    let clean = strip_query_and_fragment(path.trim());
    clean.rsplit(['/', '\\']).next().unwrap_or(clean)
}

fn file_stem_of(path: &str) -> Option<&str> {
    let name = file_name_of(path);
    if name.is_empty() {
        return None;
    }
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && !ext.is_empty() => Some(stem),
        _ => Some(name),
    }
}

fn file_extension_lower(path: &str) -> Option<String> {
    let name = file_name_of(path);
    let (stem, ext) = name.rsplit_once('.')?;
    if stem.is_empty() || ext.is_empty() {
        return None;
    }
    Some(ext.to_ascii_lowercase())
}

fn extract_external_suffix(sub_source: &str, media_path: Option<&str>) -> Option<String> {
    let sub_stem = file_stem_of(sub_source)?;
    let sub_stem_lower = sub_stem.to_lowercase();

    if let Some(media_stem) = media_path.and_then(file_stem_of) {
        let media_stem_lower = media_stem.to_lowercase();
        if !media_stem_lower.is_empty()
            && let Some(rest) = sub_stem_lower.strip_prefix(&media_stem_lower)
        {
            if rest.is_empty() {
                return None;
            }
            if rest.starts_with(['.', '_', '-', ' ', '[', '(']) {
                let cleaned = rest.trim_start_matches(['.', '_', '-', ' ']).trim();
                return (!cleaned.is_empty()).then(|| collapse_whitespace(cleaned));
            }
        }
    }

    extract_trailing_descriptor_suffix(&sub_stem_lower)
}

fn extract_trailing_descriptor_suffix(sub_stem_lower: &str) -> Option<String> {
    let segments: Vec<&str> = sub_stem_lower
        .split('.')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if segments.is_empty() {
        return None;
    }
    let mut kept = Vec::new();
    for segment in segments.iter().rev() {
        if is_subtitle_descriptor_segment(segment) {
            kept.push(*segment);
        } else {
            break;
        }
    }
    if kept.is_empty() {
        return None;
    }
    kept.reverse();
    Some(collapse_whitespace(&kept.join(".")))
}

fn is_subtitle_descriptor_segment(segment: &str) -> bool {
    if is_known_descriptor_atom(segment) {
        return true;
    }
    let parts: Vec<&str> = segment
        .split(['&', '+', '/', '_', '-', ' '])
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .collect();
    !parts.is_empty() && parts.iter().all(|part| is_known_descriptor_atom(part))
}

fn is_known_descriptor_atom(atom: &str) -> bool {
    if matches!(
        atom,
        "default"
            | "forced"
            | "force"
            | "sdh"
            | "hi"
            | "cc"
            | "bilingual"
            | "dual"
            | "simplified"
            | "traditional"
            | "simp"
            | "trad"
            | "chs"
            | "cht"
            | "sc"
            | "tc"
            | "gb"
            | "big5"
            | "hans"
            | "hant"
            | "scjp"
            | "jpsc"
            | "scen"
            | "ensc"
            | "sceng"
            | "tcjp"
            | "jptc"
            | "tcen"
            | "entc"
            | "tceng"
            | "chsjp"
            | "chsjpn"
            | "chseng"
            | "chsen"
            | "chtjp"
            | "chtjpn"
            | "chteng"
            | "chten"
            | "zh-cn"
            | "zh-sg"
            | "zh-tw"
            | "zh-hk"
            | "zh-mo"
            | "zh-hans"
            | "zh-hant"
            | "zh-chs"
            | "zh-cht"
            | "zh-hans-bilingual"
            | "zh-hant-bilingual"
    ) {
        return true;
    }
    if map_known_language_code(atom).is_some() {
        return true;
    }
    const CJK_HINTS: &[&str] = &[
        "简", "簡", "繁", "中", "英", "日", "韩", "韓", "双语", "雙語", "字幕", "特效",
    ];
    CJK_HINTS.iter().any(|hint| atom.contains(hint))
}

// ---------------------------------------------------------------------------
// Language normalization & variant detection
// ---------------------------------------------------------------------------

fn normalize_language_code(raw: &str) -> Option<String> {
    let lower = raw.trim().to_ascii_lowercase().replace('_', "-");
    if lower.is_empty() {
        return None;
    }
    if lower == "zh-yue" || lower.starts_with("zh-yue-") || lower.starts_with("yue-") {
        return Some("yue".to_string());
    }
    if lower.starts_with("zh-") {
        return Some("zho".to_string());
    }
    let primary = lower.split('-').next().unwrap_or(lower.as_str());
    if let Some(mapped) = map_known_language_code(primary) {
        return Some(mapped.to_string());
    }
    if matches!(primary, "und" | "unk" | "mul" | "zxx") {
        return None;
    }
    let is_iso_code =
        (2..=3).contains(&primary.len()) && primary.bytes().all(|b| b.is_ascii_lowercase());
    is_iso_code.then(|| primary.to_string())
}

fn map_known_language_code(code: &str) -> Option<&'static str> {
    match code {
        "chi" | "zho" | "zh" | "cmn" | "zhs" | "zht" | "chs" | "cht" => Some("zho"),
        "yue" => Some("yue"),
        "en" | "eng" => Some("eng"),
        "ja" | "jpn" | "jp" => Some("jpn"),
        "ko" | "kor" | "kr" => Some("kor"),
        "fr" | "fra" | "fre" => Some("fra"),
        "de" | "deu" | "ger" => Some("deu"),
        "es" | "spa" => Some("spa"),
        "ru" | "rus" => Some("rus"),
        "it" | "ita" => Some("ita"),
        "pt" | "por" => Some("por"),
        "ar" | "ara" => Some("ara"),
        "hi" | "hin" => Some("hin"),
        "th" | "tha" => Some("tha"),
        "vi" | "vie" => Some("vie"),
        "id" | "ind" => Some("ind"),
        "ms" | "msa" | "may" => Some("msa"),
        "nl" | "nld" | "dut" => Some("nld"),
        "pl" | "pol" => Some("pol"),
        "sv" | "swe" => Some("swe"),
        "tr" | "tur" => Some("tur"),
        "uk" | "ukr" => Some("ukr"),
        "cs" | "ces" | "cze" => Some("ces"),
        "el" | "ell" | "gre" => Some("ell"),
        "he" | "heb" => Some("heb"),
        "hu" | "hun" => Some("hun"),
        "da" | "dan" => Some("dan"),
        "fi" | "fin" => Some("fin"),
        "no" | "nor" | "nb" | "nob" | "nn" | "nno" => Some("nor"),
        "ro" | "ron" | "rum" => Some("ron"),
        "fa" | "fas" | "per" => Some("fas"),
        "bg" | "bul" => Some("bul"),
        "hr" | "hrv" => Some("hrv"),
        "sk" | "slk" | "slo" => Some("slk"),
        "sl" | "slv" => Some("slv"),
        "sr" | "srp" => Some("srp"),
        "ca" | "cat" => Some("cat"),
        "tl" | "tgl" | "fil" => Some("tgl"),
        _ => None,
    }
}

fn broad_language_family(lang: &str) -> &str {
    match lang {
        "zho" | "yue" | "chi" | "zh" | "cmn" => "zho",
        other => other,
    }
}

fn preference_token_broad_family(token: &str) -> Option<String> {
    let lower = token.trim().to_ascii_lowercase().replace('_', "-");
    if lower.is_empty() || lower == "original" {
        return None;
    }
    if is_chinese_pref_token(&lower) {
        return Some("zho".to_string());
    }
    normalize_language_code(&lower).map(|lang| broad_language_family(&lang).to_string())
}

fn infer_language_from_text(text: &str, is_subtitle: bool) -> Option<String> {
    let lower = text.to_lowercase();
    if let Some(lang) = infer_language_from_cjk(&lower) {
        return Some(lang.to_string());
    }
    for chunk in split_primary_chunks(&lower) {
        if let Some(lang) = map_known_language_code(chunk) {
            return Some(lang.to_string());
        }
        if is_subtitle && matches!(chunk, "sc" | "tc" | "gb" | "big5") {
            return Some("zho".to_string());
        }
        if let Some(lang) = map_english_language_word(chunk) {
            return Some(lang.to_string());
        }
    }
    None
}

fn infer_language_from_cjk(lower: &str) -> Option<&'static str> {
    const RULES: &[(&[&str], &str)] = &[
        (&["粤语", "粵語", "广东话", "廣東話", "粤配", "粵配"], "yue"),
        (
            &[
                "中文",
                "汉语",
                "漢語",
                "华语",
                "華語",
                "国语",
                "國語",
                "普通话",
                "普通話",
                "中字",
            ],
            "zho",
        ),
        (&["日语", "日語", "日文", "日本語"], "jpn"),
        (&["英语", "英語", "英文"], "eng"),
        (&["韩语", "韓語", "韩文", "韓文", "한국어"], "kor"),
        (&["法语", "法語", "法文"], "fra"),
        (&["德语", "德語", "德文"], "deu"),
        (&["西班牙语", "西班牙語"], "spa"),
        (&["俄语", "俄語", "俄文"], "rus"),
    ];
    for &(keywords, lang) in RULES {
        if keywords.iter().any(|kw| lower.contains(kw)) {
            return Some(lang);
        }
    }
    None
}

fn map_english_language_word(word: &str) -> Option<&'static str> {
    match word {
        "chinese" | "mandarin" | "zhongwen" => Some("zho"),
        "cantonese" => Some("yue"),
        "english" => Some("eng"),
        "japanese" => Some("jpn"),
        "korean" => Some("kor"),
        "french" | "français" => Some("fra"),
        "german" | "deutsch" => Some("deu"),
        "spanish" | "español" => Some("spa"),
        "russian" => Some("rus"),
        "italian" => Some("ita"),
        "portuguese" => Some("por"),
        "arabic" => Some("ara"),
        "hindi" => Some("hin"),
        "thai" => Some("tha"),
        "vietnamese" => Some("vie"),
        "indonesian" => Some("ind"),
        "malay" => Some("msa"),
        _ => None,
    }
}

fn split_primary_chunks(lower: &str) -> impl Iterator<Item = &str> {
    lower
        .split(|c: char| {
            c.is_whitespace()
                || matches!(
                    c,
                    '.' | '_' | '&' | '+' | '/' | '[' | ']' | '(' | ')' | ',' | '|' | ':' | ';'
                )
        })
        .filter(|s| !s.is_empty())
}

// ---------------------------------------------------------------------------
// Audio variant & commentary detection
// ---------------------------------------------------------------------------

fn detect_audio_variant(stream: &MediaStream) -> Option<String> {
    if let Some(lang) = stream.language.as_deref() {
        let lower = lang.trim().to_ascii_lowercase().replace('_', "-");
        if lower == "yue" || lower == "zh-yue" || lower.starts_with("zh-yue-") {
            return Some("zh-cantonese".to_string());
        }
        if lower == "cmn" || lower == "zh-cmn" || lower.starts_with("zh-cmn-") {
            return Some("zh-mandarin".to_string());
        }
    }

    let combined = join_non_empty(&[
        stream.language.as_deref(),
        stream.title.as_deref(),
        stream.display_title.as_deref(),
    ]);
    if combined.is_empty() {
        return None;
    }
    let lower = combined.to_lowercase();
    let is_canto = contains_cantonese_hint(&lower);
    let is_mando = contains_mandarin_hint(&lower);

    if is_canto && !is_mando {
        Some("zh-cantonese".to_string())
    } else if is_mando {
        Some("zh-mandarin".to_string())
    } else {
        None
    }
}

fn contains_cantonese_hint(lower: &str) -> bool {
    const CJK: &[&str] = &[
        "粤语",
        "粵語",
        "广东话",
        "廣東話",
        "港粤",
        "港粵",
        "粤配",
        "粵配",
    ];
    if CJK.iter().any(|kw| lower.contains(kw)) {
        return true;
    }
    split_primary_chunks(lower).any(|chunk| {
        matches!(chunk, "yue" | "zh-yue" | "cantonese" | "canto")
            || chunk.starts_with("zh-yue-")
            || chunk.split('-').any(|p| matches!(p, "yue" | "cantonese"))
    })
}

fn contains_mandarin_hint(lower: &str) -> bool {
    const CJK: &[&str] = &[
        "国语",
        "國語",
        "普通话",
        "普通話",
        "国配",
        "國配",
        "陆配",
        "陸配",
        "台配",
        "臺配",
    ];
    if CJK.iter().any(|kw| lower.contains(kw)) {
        return true;
    }
    split_primary_chunks(lower).any(|chunk| {
        matches!(
            chunk,
            "cmn" | "zh-cmn" | "mandarin" | "zh-cn" | "zh-sg" | "zh-tw" | "zh-hans"
        ) || chunk.split('-').any(|p| matches!(p, "cmn" | "mandarin"))
    })
}

fn detect_commentary(stream: &MediaStream) -> bool {
    let combined = join_non_empty(&[
        stream.title.as_deref(),
        stream.display_title.as_deref(),
        stream.comment.as_deref(),
    ]);
    is_commentary_text(&combined)
}

fn is_commentary_text(text: &str) -> bool {
    if text.is_empty() {
        return false;
    }
    let lower = text.to_lowercase();
    const KEYWORDS: &[&str] = &[
        "commentary",
        "director",
        "评论",
        "評論",
        "解说",
        "解說",
        "幕后",
        "幕後",
        "audio description",
        "visually impaired",
        "descriptive",
    ];
    KEYWORDS.iter().any(|kw| lower.contains(kw))
}

fn detect_hearing_impaired(stream: &MediaStream, external_suffix: Option<&str>) -> bool {
    let combined = if stream.is_external {
        join_non_empty(&[external_suffix, stream.title.as_deref()])
    } else {
        join_non_empty(&[stream.title.as_deref(), stream.display_title.as_deref()])
    };
    if combined.is_empty() {
        return false;
    }
    let lower = combined.to_lowercase();
    if lower.contains("hearing impaired")
        || lower.contains("closed captions")
        || lower.contains("听障")
        || lower.contains("聽障")
    {
        return true;
    }
    split_primary_chunks(&lower)
        .flat_map(|chunk| chunk.split('-'))
        .any(|token| matches!(token, "sdh" | "cc"))
}

// ---------------------------------------------------------------------------
// Subtitle variant detection
// ---------------------------------------------------------------------------

#[derive(Default)]
struct SubtitleVariantSignals {
    simplified: bool,
    traditional: bool,
    bilingual: bool,
    chinese: bool,
    other_language: bool,
}

fn detect_subtitle_variant(stream: &MediaStream, external_suffix: Option<&str>) -> Option<String> {
    let inspect_text = if stream.is_external {
        join_non_empty(&[
            stream.language.as_deref(),
            external_suffix,
            stream.title.as_deref(),
        ])
    } else {
        join_non_empty(&[
            stream.language.as_deref(),
            stream.title.as_deref(),
            stream.display_title.as_deref(),
        ])
    };
    if inspect_text.is_empty() {
        return None;
    }

    let explicit_non_chinese_lang = stream
        .language
        .as_deref()
        .and_then(normalize_language_code)
        .is_some_and(|lang| broad_language_family(&lang) != "zho");

    let lower = inspect_text.to_lowercase();
    let mut signals = SubtitleVariantSignals::default();
    scan_subtitle_cjk_signals(&lower, &mut signals);
    scan_subtitle_token_signals(&lower, explicit_non_chinese_lang, &mut signals);

    let is_chinese = signals.chinese || signals.simplified || signals.traditional;
    if !is_chinese {
        return None;
    }
    let is_bilingual = signals.bilingual || signals.other_language;
    resolve_subtitle_variant_signals(&signals, is_bilingual)
}

fn resolve_subtitle_variant_signals(
    signals: &SubtitleVariantSignals,
    is_bilingual: bool,
) -> Option<String> {
    match (signals.simplified, signals.traditional, is_bilingual) {
        (true, _, true) => Some("zh-hans-bilingual".to_string()),
        (true, _, false) => Some("zh-hans".to_string()),
        (false, true, true) => Some("zh-hant-bilingual".to_string()),
        (false, true, false) => Some("zh-hant".to_string()),
        (false, false, true) => Some("zh-hans-bilingual".to_string()),
        (false, false, false) => None,
    }
}

fn scan_subtitle_cjk_signals(lower: &str, signals: &mut SubtitleVariantSignals) {
    const SIMP_BILINGUAL: &[&str] = &[
        "简英",
        "简日",
        "简韩",
        "简法",
        "简德",
        "简西",
        "简俄",
        "简外",
        "英简",
        "日简",
        "韩简",
        "简体双语",
        "简中双语",
        "中英简",
        "简中英",
        "中日简",
        "简中日",
        "简双语",
        "简/英",
        "简/日",
        "简&英",
        "简&日",
    ];
    const TRAD_BILINGUAL: &[&str] = &[
        "繁英",
        "繁日",
        "繁韩",
        "繁韓",
        "繁法",
        "繁德",
        "繁西",
        "繁俄",
        "繁外",
        "英繁",
        "日繁",
        "韩繁",
        "韓繁",
        "繁体双语",
        "繁體雙語",
        "繁中双语",
        "繁中雙語",
        "中英繁",
        "繁中英",
        "中日繁",
        "繁中日",
        "繁双语",
        "繁雙語",
        "繁/英",
        "繁/日",
        "繁&英",
        "繁&日",
        "雙語",
    ];
    const GENERIC_ZH_BILINGUAL: &[&str] = &[
        "中英", "中日", "中韩", "中韓", "中法", "中德", "中西", "中俄", "英中", "日中", "双语",
    ];
    const SIMP_ONLY: &[&str] = &["简体", "簡體", "简中", "簡中", "简字"];
    const TRAD_ONLY: &[&str] = &["繁体", "繁體", "繁中", "正体", "正體", "繁字"];
    const OTHER_LANG_CJK: &[&str] = &[
        "英文",
        "英语",
        "英語",
        "日文",
        "日语",
        "日語",
        "日本語",
        "韩文",
        "韩语",
        "韓文",
        "韓語",
        "法文",
        "法语",
        "法語",
        "德文",
        "德语",
        "德語",
        "俄文",
        "俄语",
        "俄語",
    ];

    if SIMP_BILINGUAL.iter().any(|kw| lower.contains(kw)) {
        signals.simplified = true;
        signals.bilingual = true;
    }
    if TRAD_BILINGUAL.iter().any(|kw| lower.contains(kw)) {
        signals.traditional = true;
        signals.bilingual = true;
    }
    if GENERIC_ZH_BILINGUAL.iter().any(|kw| lower.contains(kw)) {
        signals.chinese = true;
        signals.bilingual = true;
    }
    if SIMP_ONLY.iter().any(|kw| lower.contains(kw)) {
        signals.simplified = true;
    }
    if TRAD_ONLY.iter().any(|kw| lower.contains(kw)) {
        signals.traditional = true;
    }
    if OTHER_LANG_CJK.iter().any(|kw| lower.contains(kw)) {
        signals.other_language = true;
    }
    if lower.contains("中文") || lower.contains("中字") || lower.contains("汉语") {
        signals.chinese = true;
    }
}

fn scan_subtitle_token_signals(
    lower: &str,
    explicit_non_chinese_lang: bool,
    signals: &mut SubtitleVariantSignals,
) {
    for chunk in split_primary_chunks(lower) {
        if handle_bcp47_or_compound_chunk(chunk, signals) {
            continue;
        }
        for token in chunk.split('-').filter(|t| !t.is_empty()) {
            apply_subtitle_atom(token, explicit_non_chinese_lang, signals);
        }
    }
}

fn handle_bcp47_or_compound_chunk(chunk: &str, signals: &mut SubtitleVariantSignals) -> bool {
    match chunk {
        "zh-hans-bilingual" => {
            signals.simplified = true;
            signals.bilingual = true;
            true
        }
        "zh-hant-bilingual" => {
            signals.traditional = true;
            signals.bilingual = true;
            true
        }
        "zh-hans" | "zh-cn" | "zh-sg" | "zh-chs" | "chi-hans" | "zho-hans" => {
            signals.simplified = true;
            true
        }
        "zh-hant" | "zh-tw" | "zh-hk" | "zh-mo" | "zh-cht" | "chi-hant" | "zho-hant" => {
            signals.traditional = true;
            true
        }
        "zh-yue" => {
            signals.chinese = true;
            true
        }
        _ => handle_prefixed_bcp47_chunk(chunk, signals),
    }
}

fn handle_prefixed_bcp47_chunk(chunk: &str, signals: &mut SubtitleVariantSignals) -> bool {
    if let Some(rest) = chunk
        .strip_prefix("zh-hans-")
        .or_else(|| chunk.strip_prefix("zh-cn-"))
    {
        signals.simplified = true;
        for token in rest.split('-').filter(|t| !t.is_empty()) {
            apply_subtitle_atom(token, false, signals);
        }
        return true;
    }
    if let Some(rest) = chunk
        .strip_prefix("zh-hant-")
        .or_else(|| chunk.strip_prefix("zh-tw-"))
        .or_else(|| chunk.strip_prefix("zh-hk-"))
    {
        signals.traditional = true;
        for token in rest.split('-').filter(|t| !t.is_empty()) {
            apply_subtitle_atom(token, false, signals);
        }
        return true;
    }
    // Keep UK BCP-47 tags intact so region `gb` is not misread as Simplified Chinese `gb` (GB2312).
    if matches!(chunk, "en-gb" | "eng-gb" | "cy-gb" | "gd-gb") {
        signals.other_language = true;
        return true;
    }
    false
}

fn apply_subtitle_atom(
    token: &str,
    explicit_non_chinese_lang: bool,
    signals: &mut SubtitleVariantSignals,
) {
    match token {
        "scjp" | "jpsc" | "scen" | "ensc" | "sceng" | "chsjp" | "chsjpn" | "chseng" | "chsen"
        | "zhscjp" | "chse" | "gbjp" | "gben" => {
            signals.simplified = true;
            signals.bilingual = true;
        }
        "tcjp" | "jptc" | "tcen" | "entc" | "tceng" | "chtjp" | "chtjpn" | "chteng" | "chten"
        | "zhtcjp" | "chte" | "big5jp" | "big5en" => {
            signals.traditional = true;
            signals.bilingual = true;
        }
        "chs" | "sc" | "zhs" | "hans" | "simplified" | "simp" => {
            signals.simplified = true;
        }
        "gb" if !explicit_non_chinese_lang => {
            signals.simplified = true;
        }
        "cht" | "tc" | "big5" | "zht" | "hant" | "traditional" | "trad" => {
            signals.traditional = true;
        }
        "chi" | "zho" | "zh" | "chinese" | "cmn" | "yue" => {
            signals.chinese = true;
        }
        "bilingual" | "dual" => {
            signals.bilingual = true;
        }
        other if is_non_chinese_language_token(other) => {
            signals.other_language = true;
        }
        _ => {}
    }
}

fn is_non_chinese_language_token(token: &str) -> bool {
    matches!(
        token,
        "en" | "eng"
            | "english"
            | "jp"
            | "ja"
            | "jpn"
            | "japanese"
            | "ko"
            | "kor"
            | "kr"
            | "korean"
            | "fr"
            | "fra"
            | "fre"
            | "french"
            | "de"
            | "deu"
            | "ger"
            | "german"
            | "es"
            | "spa"
            | "spanish"
            | "ru"
            | "rus"
            | "russian"
            | "it"
            | "ita"
            | "italian"
            | "pt"
            | "por"
            | "portuguese"
            | "ar"
            | "ara"
            | "th"
            | "tha"
            | "vi"
            | "vie"
    )
}

fn join_non_empty(parts: &[Option<&str>]) -> String {
    parts
        .iter()
        .flatten()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

// ---------------------------------------------------------------------------
// Remembered track semantic matching
// ---------------------------------------------------------------------------

fn match_remembered_track(
    candidates: &[ClassifiedStream<'_>],
    remembered: &TrackFingerprint,
    is_item_scope: bool,
    is_audio: bool,
) -> Option<i32> {
    if remembered.disabled {
        return None;
    }
    let remembered_is_commentary = is_audio
        && remembered
            .signature_label
            .as_deref()
            .is_some_and(is_commentary_text);

    let mut best: Option<(i32, bool, std::cmp::Reverse<i32>)> = None;
    for candidate in candidates {
        let Some(score) = score_remembered_candidate(
            candidate,
            remembered,
            is_item_scope,
            is_audio,
            remembered_is_commentary,
        ) else {
            continue;
        };
        let key = (
            score,
            candidate.stream.is_default,
            std::cmp::Reverse(candidate.stream.index),
        );
        if best.is_none_or(|current| key > current) {
            best = Some(key);
        }
    }
    best.map(|(_, _, std::cmp::Reverse(index))| index)
}

fn remembered_candidate_is_compatible(
    candidate: &ClassifiedStream<'_>,
    remembered: &TrackFingerprint,
    is_audio: bool,
    remembered_is_commentary: bool,
    signature_matches: bool,
    language_matches: bool,
) -> bool {
    if !signature_matches && !language_matches {
        return false;
    }
    if remembered.language.is_some() && candidate.language.is_some() && !language_matches {
        return false;
    }
    if is_audio && candidate.is_commentary != remembered_is_commentary {
        return false;
    }
    if remembered.variant.is_some()
        && candidate.variant != remembered.variant
        && (!signature_matches || candidate.variant.is_some())
    {
        return false;
    }
    true
}

fn score_remembered_candidate(
    candidate: &ClassifiedStream<'_>,
    remembered: &TrackFingerprint,
    is_item_scope: bool,
    is_audio: bool,
    remembered_is_commentary: bool,
) -> Option<i32> {
    let signature_matches = remembered
        .signature_label
        .as_deref()
        .filter(|s| !s.is_empty())
        .is_some_and(|sig| candidate.signature_label.as_deref() == Some(sig));
    let language_matches = remembered
        .language
        .as_deref()
        .is_some_and(|lang| candidate.language.as_deref() == Some(lang));

    if !remembered_candidate_is_compatible(
        candidate,
        remembered,
        is_audio,
        remembered_is_commentary,
        signature_matches,
        language_matches,
    ) {
        return None;
    }

    let mut score = 0_i32;
    if signature_matches {
        score += 1000;
    }
    if language_matches {
        score += 400;
    }
    if remembered.variant.is_some() && candidate.variant == remembered.variant {
        score += 300;
    } else if remembered.variant.is_none() && candidate.variant.is_none() {
        score += 50;
    }
    if candidate.stream.is_external == remembered.is_external {
        score += 100;
    }
    if remembered.codec.is_some() && candidate.codec == remembered.codec {
        score += 80;
    }
    if candidate.stream.is_forced == remembered.is_forced {
        score += 60;
    }
    if candidate.is_hearing_impaired == remembered.is_hearing_impaired {
        score += 60;
    }
    if is_item_scope
        && remembered.stream_index.is_some()
        && remembered.stream_index == Some(candidate.stream.index)
    {
        score += 40;
    }
    Some(score)
}

// ---------------------------------------------------------------------------
// Audio selection
// ---------------------------------------------------------------------------

fn select_audio_track(
    audio_streams: &[ClassifiedStream<'_>],
    prefs: &EffectiveTrackPreferences,
    remembered: &RememberedTracks,
    requested_audio: Option<i32>,
) -> Option<i32> {
    if audio_streams.is_empty() {
        return None;
    }
    if let Some(req) = requested_audio
        && audio_streams.iter().any(|c| c.stream.index == req)
    {
        return Some(req);
    }

    if prefs.remember_audio_selections {
        if let Some(fp) = remembered.item_audio.as_ref()
            && let Some(idx) = match_remembered_track(audio_streams, fp, true, true)
        {
            return Some(idx);
        }
        if let Some(fp) = remembered.series_audio.as_ref()
            && let Some(idx) = match_remembered_track(audio_streams, fp, false, true)
        {
            return Some(idx);
        }
    }

    let non_commentary: Vec<&ClassifiedStream<'_>> =
        audio_streams.iter().filter(|c| !c.is_commentary).collect();
    let pool: Vec<&ClassifiedStream<'_>> = if non_commentary.is_empty() {
        audio_streams.iter().collect()
    } else {
        non_commentary
    };

    for raw_token in &prefs.audio_language_order {
        let Some(token) = normalize_pref_token(raw_token, true) else {
            continue;
        };
        if token == "original" {
            return pick_default_audio(&pool);
        }
        if let Some(idx) = pick_audio_for_token(&pool, &token) {
            return Some(idx);
        }
    }

    pick_default_audio(&pool)
}

fn pick_default_audio(pool: &[&ClassifiedStream<'_>]) -> Option<i32> {
    pool.iter()
        .min_by_key(|c| (!c.stream.is_default, c.stream.index))
        .map(|c| c.stream.index)
}

fn pick_audio_for_token(pool: &[&ClassifiedStream<'_>], token: &str) -> Option<i32> {
    pool.iter()
        .filter_map(|c| {
            let specificity = audio_token_match_specificity(c, token)?;
            Some((specificity, !c.stream.is_default, c.stream.index))
        })
        .min()
        .map(|(_, _, index)| index)
}

fn audio_token_match_specificity(candidate: &ClassifiedStream<'_>, token: &str) -> Option<u8> {
    match token {
        "zh-mandarin" => {
            if candidate.variant.as_deref() == Some("zh-mandarin") {
                Some(0)
            } else if candidate.language.as_deref() == Some("zho") && candidate.variant.is_none() {
                Some(1)
            } else {
                None
            }
        }
        "zh-cantonese" | "yue" => {
            if candidate.variant.as_deref() == Some("zh-cantonese")
                || candidate.language.as_deref() == Some("yue")
            {
                Some(0)
            } else {
                None
            }
        }
        "zho" => matches!(candidate.language.as_deref(), Some("zho" | "yue")).then_some(0),
        other => (candidate.language.as_deref() == Some(other)).then_some(0),
    }
}

// ---------------------------------------------------------------------------
// Subtitle selection
// ---------------------------------------------------------------------------

fn select_subtitle_track(
    subtitle_streams: &[ClassifiedStream<'_>],
    selected_audio: Option<&ClassifiedStream<'_>>,
    prefs: &EffectiveTrackPreferences,
    remembered: &RememberedTracks,
    requested_subtitle: Option<i32>,
) -> Option<i32> {
    if let Some(req) = requested_subtitle {
        if req < 0 {
            return None;
        }
        if subtitle_streams.iter().any(|c| c.stream.index == req) {
            return Some(req);
        }
    }

    if subtitle_streams.is_empty() {
        return None;
    }

    if prefs.remember_subtitle_selections
        && let Some(resolved) = resolve_remembered_subtitle(subtitle_streams, remembered)
    {
        return resolved;
    }

    select_subtitle_by_mode(subtitle_streams, selected_audio, prefs)
}

/// Returns `Some(None)` when a remembered selection explicitly disabled
/// subtitles, `Some(Some(index))` on a semantic match, or `None` to fall back
/// to preference rules.
fn resolve_remembered_subtitle(
    subtitle_streams: &[ClassifiedStream<'_>],
    remembered: &RememberedTracks,
) -> Option<Option<i32>> {
    if let Some(fp) = remembered.item_subtitle.as_ref() {
        if fp.disabled {
            return Some(None);
        }
        if let Some(idx) = match_remembered_track(subtitle_streams, fp, true, false) {
            return Some(Some(idx));
        }
    }
    if let Some(fp) = remembered.series_subtitle.as_ref() {
        if fp.disabled {
            return Some(None);
        }
        if let Some(idx) = match_remembered_track(subtitle_streams, fp, false, false) {
            return Some(Some(idx));
        }
    }
    None
}

fn select_subtitle_by_mode(
    subtitle_streams: &[ClassifiedStream<'_>],
    selected_audio: Option<&ClassifiedStream<'_>>,
    prefs: &EffectiveTrackPreferences,
) -> Option<i32> {
    let mode = sanitize_subtitle_mode(&prefs.subtitle_mode);
    match mode.as_str() {
        "None" => None,
        "OnlyForced" => select_forced_subtitle(subtitle_streams, prefs),
        "Smart" => {
            if audio_matches_top_subtitle_language(selected_audio, prefs) {
                select_forced_subtitle(subtitle_streams, prefs)
            } else {
                select_ranked_subtitle(subtitle_streams, prefs, false, false)
            }
        }
        "Always" => select_ranked_subtitle(subtitle_streams, prefs, false, false)
            .or_else(|| fallback_always_subtitle(subtitle_streams)),
        "Default" => {
            let defaults: Vec<ClassifiedStream<'_>> = subtitle_streams
                .iter()
                .filter(|c| c.stream.is_default || c.stream.is_forced)
                .cloned()
                .collect();
            select_ranked_subtitle(&defaults, prefs, false, true)
        }
        "HearingImpaired" => select_ranked_subtitle(subtitle_streams, prefs, true, false),
        _ => None,
    }
}

fn audio_matches_top_subtitle_language(
    selected_audio: Option<&ClassifiedStream<'_>>,
    prefs: &EffectiveTrackPreferences,
) -> bool {
    let Some(audio_lang) = selected_audio.and_then(|a| a.language.as_deref()) else {
        return false;
    };
    let Some(top_pref) = prefs.subtitle_language_order.first() else {
        return false;
    };
    let Some(pref_family) = preference_token_broad_family(top_pref) else {
        return false;
    };
    broad_language_family(audio_lang) == pref_family
}

fn select_forced_subtitle(
    subtitle_streams: &[ClassifiedStream<'_>],
    prefs: &EffectiveTrackPreferences,
) -> Option<i32> {
    let forced: Vec<ClassifiedStream<'_>> = subtitle_streams
        .iter()
        .filter(|c| c.stream.is_forced)
        .cloned()
        .collect();
    if forced.is_empty() {
        return None;
    }
    let allow_unmatched = prefs.subtitle_language_order.is_empty();
    select_ranked_subtitle(&forced, prefs, false, allow_unmatched)
}

fn select_ranked_subtitle(
    candidates: &[ClassifiedStream<'_>],
    prefs: &EffectiveTrackPreferences,
    prefer_hi: bool,
    allow_unmatched: bool,
) -> Option<i32> {
    if candidates.is_empty() {
        return None;
    }
    let normalized_order: Vec<String> = prefs
        .subtitle_language_order
        .iter()
        .filter_map(|t| normalize_pref_token(t, false))
        .collect();

    candidates
        .iter()
        .filter_map(|candidate| {
            let rank = if normalized_order.is_empty() {
                (allow_unmatched || prefer_hi).then_some(0)
            } else {
                subtitle_language_rank(candidate, &normalized_order)
                    .or(allow_unmatched.then_some(usize::MAX))
            }?;
            Some(subtitle_sort_key(candidate, rank, prefs, prefer_hi))
        })
        .min()
        .map(|key| key.7)
}

fn fallback_always_subtitle(candidates: &[ClassifiedStream<'_>]) -> Option<i32> {
    candidates
        .iter()
        .min_by_key(|c| (!c.stream.is_default, c.stream.index))
        .map(|c| c.stream.index)
}

fn subtitle_language_rank(
    candidate: &ClassifiedStream<'_>,
    normalized_order: &[String],
) -> Option<usize> {
    normalized_order
        .iter()
        .position(|token| subtitle_matches_token(candidate, token))
}

fn subtitle_matches_token(candidate: &ClassifiedStream<'_>, token: &str) -> bool {
    match token {
        "zh-hans-bilingual" | "zh-hans" | "zh-hant-bilingual" | "zh-hant" => {
            candidate.variant.as_deref() == Some(token)
        }
        "zho" => {
            matches!(candidate.language.as_deref(), Some("zho" | "yue"))
                || candidate
                    .variant
                    .as_deref()
                    .is_some_and(|v| v.starts_with("zh-"))
        }
        "yue" => candidate.language.as_deref() == Some("yue"),
        other => candidate.language.as_deref() == Some(other),
    }
}

fn subtitle_sort_key(
    candidate: &ClassifiedStream<'_>,
    language_rank: usize,
    prefs: &EffectiveTrackPreferences,
    prefer_hi: bool,
) -> (usize, bool, bool, bool, bool, bool, bool, i32) {
    let is_text = matches!(
        candidate.subtitle_format,
        SubtitleFormatClass::Ass | SubtitleFormatClass::Text
    );
    let is_ass = matches!(candidate.subtitle_format, SubtitleFormatClass::Ass);

    let forced_key = candidate.stream.is_forced;
    let hi_key = if prefer_hi {
        !candidate.is_hearing_impaired
    } else {
        candidate.is_hearing_impaired
    };
    let external_key = prefs.prefer_external_subtitles && !candidate.stream.is_external;
    let text_key = prefs.prefer_text_subtitles && !is_text;
    let ass_key = prefs.prefer_ass_subtitles && !is_ass;
    let default_key = !candidate.stream.is_default;

    (
        language_rank,
        forced_key,
        hi_key,
        external_key,
        text_key,
        ass_key,
        default_key,
        candidate.stream.index,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use serde_json::json;

    fn audio_stream(
        index: i32,
        lang: Option<&str>,
        title: Option<&str>,
        default: bool,
    ) -> MediaStream {
        MediaStream {
            index,
            stream_type: Some(MediaStreamType::Audio),
            language: lang.map(str::to_string),
            title: title.map(str::to_string),
            codec: Some("aac".to_string()),
            is_default: default,
            ..Default::default()
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn subtitle_stream(
        index: i32,
        lang: Option<&str>,
        title: Option<&str>,
        codec: &str,
        is_external: bool,
        path: Option<&str>,
        is_default: bool,
        is_forced: bool,
        is_hi: Option<bool>,
    ) -> MediaStream {
        MediaStream {
            index,
            stream_type: Some(MediaStreamType::Subtitle),
            language: lang.map(str::to_string),
            title: title.map(str::to_string),
            codec: Some(codec.to_string()),
            is_external,
            path: path.map(str::to_string),
            is_default,
            is_forced,
            is_hearing_impaired: is_hi,
            is_text_subtitle_stream: matches!(codec, "ass" | "ssa" | "subrip" | "srt" | "webvtt"),
            ..Default::default()
        }
    }

    fn default_effective_prefs() -> EffectiveTrackPreferences {
        EffectiveTrackPreferences::resolve(&PlaybackTrackPreferences::default(), &json!({}))
    }

    #[test]
    fn subtitle_tie_breaking_strictly_respects_language_rank_then_external_text_ass() {
        let prefs = default_effective_prefs();
        let remembered = RememberedTracks::default();
        let media = Some("/media/Movie.mkv");

        // Language rank strictly beats external/ASS: zh-hans-bilingual PGS beats zh-hant external ASS
        let streams = vec![
            audio_stream(1, Some("jpn"), Some("Japanese"), true),
            subtitle_stream(
                2,
                Some("chi"),
                Some("繁体中文"),
                "ass",
                true,
                Some("/media/Movie.cht.ass"),
                true,
                false,
                None,
            ),
            subtitle_stream(
                3,
                Some("chi"),
                Some("简日双语"),
                "hdmv_pgs_subtitle",
                false,
                None,
                false,
                false,
                None,
            ),
        ];
        let selected = select_default_tracks(&streams, media, &prefs, &remembered, None, None);
        assert_eq!(selected.subtitle_index, Some(3));

        // Same language rank (zh-hans): external SRT beats embedded ASS
        let streams_ext = vec![
            audio_stream(1, Some("jpn"), Some("Japanese"), true),
            subtitle_stream(
                2,
                Some("chi"),
                Some("简体"),
                "ass",
                false,
                None,
                true,
                false,
                None,
            ),
            subtitle_stream(
                3,
                Some("chs"),
                None,
                "subrip",
                true,
                Some("/media/Movie.chs.srt"),
                false,
                false,
                None,
            ),
        ];
        let selected_ext =
            select_default_tracks(&streams_ext, media, &prefs, &remembered, None, None);
        assert_eq!(selected_ext.subtitle_index, Some(3));

        // Same language rank & embedded: ASS > SRT > PGS
        let streams_fmt = vec![
            audio_stream(1, Some("jpn"), Some("Japanese"), true),
            subtitle_stream(
                2,
                Some("chi"),
                Some("简英双语"),
                "hdmv_pgs_subtitle",
                false,
                None,
                true,
                false,
                None,
            ),
            subtitle_stream(
                3,
                Some("chi"),
                Some("简英双语"),
                "subrip",
                false,
                None,
                false,
                false,
                None,
            ),
            subtitle_stream(
                4,
                Some("chi"),
                Some("简英双语"),
                "ass",
                false,
                None,
                false,
                false,
                None,
            ),
        ];
        let selected_fmt =
            select_default_tracks(&streams_fmt, media, &prefs, &remembered, None, None);
        assert_eq!(selected_fmt.subtitle_index, Some(4));

        // When prefer_ass_subtitles = false, text (SRT) still beats PGS
        let mut prefs_no_ass = default_effective_prefs();
        prefs_no_ass.prefer_ass_subtitles = false;
        let streams_text_vs_pgs = vec![
            audio_stream(1, Some("jpn"), Some("Japanese"), true),
            subtitle_stream(
                2,
                Some("chi"),
                Some("简体"),
                "PGSSUB",
                false,
                None,
                true,
                false,
                None,
            ),
            subtitle_stream(
                3,
                Some("chi"),
                Some("简体"),
                "subrip",
                false,
                None,
                false,
                false,
                None,
            ),
        ];
        let selected_text = select_default_tracks(
            &streams_text_vs_pgs,
            media,
            &prefs_no_ass,
            &remembered,
            None,
            None,
        );
        assert_eq!(selected_text.subtitle_index, Some(3));
    }

    #[test]
    fn smart_mode_skips_regular_chinese_sub_for_mandarin_audio_and_picks_bilingual_for_japanese() {
        let prefs = default_effective_prefs();
        let remembered = RememberedTracks::default();

        // Mandarin audio + only regular Chinese sub -> Smart disables sub
        let mandarin_no_forced = vec![
            audio_stream(1, Some("chi"), Some("国语 5.1"), true),
            subtitle_stream(
                2,
                Some("chi"),
                Some("简中双语"),
                "ass",
                false,
                None,
                true,
                false,
                None,
            ),
        ];
        assert_eq!(
            select_default_tracks(&mandarin_no_forced, None, &prefs, &remembered, None, None),
            SelectedTracks {
                audio_index: Some(1),
                subtitle_index: None,
            }
        );

        // Mandarin audio + forced Chinese sub -> Smart picks forced sub
        let mandarin_with_forced = vec![
            audio_stream(1, Some("chi"), Some("国语 5.1"), true),
            subtitle_stream(
                2,
                Some("chi"),
                Some("简体中文"),
                "ass",
                false,
                None,
                true,
                false,
                None,
            ),
            subtitle_stream(
                3,
                Some("chi"),
                Some("简体强制"),
                "ass",
                false,
                None,
                false,
                true,
                None,
            ),
        ];
        assert_eq!(
            select_default_tracks(&mandarin_with_forced, None, &prefs, &remembered, None, None),
            SelectedTracks {
                audio_index: Some(1),
                subtitle_index: Some(3),
            }
        );

        // Cantonese audio counts as Chinese family -> Smart also skips regular Chinese sub
        let cantonese = vec![
            audio_stream(1, Some("yue"), Some("粤语"), true),
            subtitle_stream(
                2,
                Some("chi"),
                Some("简体中文"),
                "ass",
                false,
                None,
                false,
                false,
                None,
            ),
        ];
        assert_eq!(
            select_default_tracks(&cantonese, None, &prefs, &remembered, None, None).subtitle_index,
            None
        );

        // Japanese audio -> Smart picks 简中双语 ASS over 繁体 & SRT
        let japanese = vec![
            audio_stream(1, Some("jpn"), Some("Japanese"), true),
            subtitle_stream(
                2,
                Some("chi"),
                Some("繁体双语"),
                "ass",
                false,
                None,
                true,
                false,
                None,
            ),
            subtitle_stream(
                3,
                Some("chi"),
                Some("简日双语"),
                "subrip",
                false,
                None,
                false,
                false,
                None,
            ),
            subtitle_stream(
                4,
                Some("chi"),
                Some("简日双语"),
                "ass",
                false,
                None,
                false,
                false,
                None,
            ),
        ];
        assert_eq!(
            select_default_tracks(&japanese, None, &prefs, &remembered, None, None),
            SelectedTracks {
                audio_index: Some(1),
                subtitle_index: Some(4),
            }
        );
    }

    #[test]
    fn subtitle_modes_always_default_only_forced_hearing_impaired_and_none() {
        let remembered = RememberedTracks::default();
        let streams = vec![
            audio_stream(1, Some("chi"), Some("国语"), true),
            subtitle_stream(
                2,
                Some("chi"),
                Some("简体中文"),
                "ass",
                false,
                None,
                false,
                false,
                Some(false),
            ),
            subtitle_stream(
                3,
                Some("chi"),
                Some("简体强制"),
                "subrip",
                false,
                None,
                false,
                true,
                Some(false),
            ),
            subtitle_stream(
                4,
                Some("chi"),
                Some("简体中文 (SDH)"),
                "subrip",
                false,
                None,
                false,
                false,
                Some(true),
            ),
            subtitle_stream(
                5,
                Some("eng"),
                Some("English"),
                "subrip",
                false,
                None,
                true,
                false,
                Some(false),
            ),
        ];

        // Always picks matching zh-hans even though audio is Mandarin
        let mut prefs = default_effective_prefs();
        prefs.subtitle_mode = "Always".into();
        assert_eq!(
            select_default_tracks(&streams, None, &prefs, &remembered, None, None).subtitle_index,
            Some(2)
        );

        // Always fallback when no language matches: picks is_default, else first subtitle
        let foreign_only = vec![
            audio_stream(1, Some("fra"), Some("French"), true),
            subtitle_stream(
                2,
                Some("fra"),
                Some("French"),
                "subrip",
                false,
                None,
                false,
                false,
                None,
            ),
            subtitle_stream(
                3,
                Some("deu"),
                Some("German"),
                "subrip",
                false,
                None,
                true,
                false,
                None,
            ),
        ];
        assert_eq!(
            select_default_tracks(&foreign_only, None, &prefs, &remembered, None, None)
                .subtitle_index,
            Some(3)
        );
        let foreign_no_default = vec![
            audio_stream(1, Some("fra"), Some("French"), true),
            subtitle_stream(
                2,
                Some("fra"),
                Some("French"),
                "subrip",
                false,
                None,
                false,
                false,
                None,
            ),
            subtitle_stream(
                3,
                Some("deu"),
                Some("German"),
                "subrip",
                false,
                None,
                false,
                false,
                None,
            ),
        ];
        assert_eq!(
            select_default_tracks(&foreign_no_default, None, &prefs, &remembered, None, None)
                .subtitle_index,
            Some(2)
        );

        // Default mode considers only is_default || is_forced, ranked by preference order
        prefs.subtitle_mode = "Default".into();
        assert_eq!(
            select_default_tracks(&streams, None, &prefs, &remembered, None, None).subtitle_index,
            Some(3)
        );

        // OnlyForced considers only is_forced
        prefs.subtitle_mode = "OnlyForced".into();
        assert_eq!(
            select_default_tracks(&streams, None, &prefs, &remembered, None, None).subtitle_index,
            Some(3)
        );

        // HearingImpaired prefers HI within language rank even when audio is Mandarin
        prefs.subtitle_mode = "HearingImpaired".into();
        assert_eq!(
            select_default_tracks(&streams, None, &prefs, &remembered, None, None).subtitle_index,
            Some(4)
        );

        // None always returns None
        prefs.subtitle_mode = "None".into();
        assert_eq!(
            select_default_tracks(&streams, None, &prefs, &remembered, None, None).subtitle_index,
            None
        );
    }

    #[test]
    fn audio_avoids_commentary_and_distinguishes_mandarin_cantonese_and_original() {
        let remembered = RememberedTracks::default();
        let streams = vec![
            audio_stream(
                1,
                Some("chi"),
                Some("导演评论音轨 (Director's Commentary)"),
                true,
            ),
            audio_stream(2, Some("chi"), Some("粤语 5.1"), false),
            audio_stream(3, Some("chi"), Some("国语 5.1"), false),
            audio_stream(4, Some("eng"), Some("English 5.1"), false),
        ];

        // Original skips commentary even if commentary was marked default
        let mut prefs = default_effective_prefs();
        prefs.audio_language_order = vec!["original".into()];
        assert_eq!(
            select_default_tracks(&streams, None, &prefs, &remembered, None, None).audio_index,
            Some(2)
        );

        // Mandarin preference selects 国语
        prefs.audio_language_order = vec!["zh-mandarin".into(), "original".into()];
        assert_eq!(
            select_default_tracks(&streams, None, &prefs, &remembered, None, None).audio_index,
            Some(3)
        );

        // Cantonese preference selects 粤语
        prefs.audio_language_order = vec!["zh-cantonese".into(), "original".into()];
        assert_eq!(
            select_default_tracks(&streams, None, &prefs, &remembered, None, None).audio_index,
            Some(2)
        );

        // English commentary must not beat original Japanese audio when English is preferred
        let commentary_only_eng = vec![
            audio_stream(1, Some("jpn"), Some("Japanese 5.1"), true),
            audio_stream(2, Some("eng"), Some("Audio Description"), false),
        ];
        prefs.audio_language_order = vec!["eng".into(), "original".into()];
        assert_eq!(
            select_default_tracks(&commentary_only_eng, None, &prefs, &remembered, None, None)
                .audio_index,
            Some(1)
        );
    }

    #[test]
    fn cross_episode_fingerprint_matches_across_index_shift_and_episode_rename() {
        let ep1_path = Some("/tv/Show/Season 1/Show.S01E01.1080p.mkv");
        let ep1_sub = subtitle_stream(
            5,
            Some("cht&jpn"),
            None,
            "ass",
            true,
            Some("/tv/Show/Season 1/Show.S01E01.1080p.cht&jpn.ass"),
            false,
            false,
            None,
        );
        let fp = TrackFingerprint::from_stream(&ep1_sub, ep1_path);
        assert_eq!(fp.language.as_deref(), Some("zho"));
        assert_eq!(fp.variant.as_deref(), Some("zh-hant-bilingual"));
        assert_eq!(fp.signature_label.as_deref(), Some("cht&jpn"));
        assert_eq!(fp.codec.as_deref(), Some("ass"));
        assert!(fp.is_external);

        // Episode 2 has different index (9 vs 5), different filename, and also a higher-priority chs&jpn sub
        let ep2_path = Some("/tv/Show/Season 1/Show.S01E02.1080p.mkv");
        let ep2_streams = vec![
            audio_stream(1, Some("jpn"), Some("Japanese"), true),
            subtitle_stream(
                7,
                Some("chs&jpn"),
                None,
                "ass",
                true,
                Some("/tv/Show/Season 1/Show.S01E02.1080p.chs&jpn.ass"),
                true,
                false,
                None,
            ),
            subtitle_stream(
                9,
                Some("cht&jpn"),
                None,
                "ass",
                true,
                Some("/tv/Show/Season 1/Show.S01E02.1080p.cht&jpn.ass"),
                false,
                false,
                None,
            ),
        ];

        let rows = vec![UserTrackSelectionRow {
            scope_type: "series".into(),
            scope_id: 100,
            track_type: "subtitle".into(),
            selection: serde_json::to_value(&fp).unwrap(),
            updated_at: Utc::now(),
        }];
        let remembered = RememberedTracks::from_rows(&rows);
        let prefs = default_effective_prefs();

        let selected =
            select_default_tracks(&ep2_streams, ep2_path, &prefs, &remembered, None, None);
        assert_eq!(selected.subtitle_index, Some(9));
    }

    #[test]
    fn explicit_disabled_remembered_subtitle_keeps_next_episode_off() {
        let ep2_streams = vec![
            audio_stream(1, Some("jpn"), Some("Japanese"), true),
            subtitle_stream(
                2,
                Some("chi"),
                Some("简日双语"),
                "ass",
                false,
                None,
                true,
                false,
                None,
            ),
        ];
        let prefs = default_effective_prefs();

        // Explicit -1 request returns None directly
        assert_eq!(
            select_default_tracks(
                &ep2_streams,
                None,
                &prefs,
                &RememberedTracks::default(),
                None,
                Some(-1)
            )
            .subtitle_index,
            None
        );

        // Remembered disabled subtitle on series keeps next episode off
        let remembered = RememberedTracks {
            series_subtitle: Some(TrackFingerprint::disabled()),
            ..Default::default()
        };
        assert_eq!(
            select_default_tracks(&ep2_streams, None, &prefs, &remembered, None, None)
                .subtitle_index,
            None
        );

        // Unless remember_subtitle_selections is disabled
        let mut prefs_no_mem = default_effective_prefs();
        prefs_no_mem.remember_subtitle_selections = false;
        assert_eq!(
            select_default_tracks(&ep2_streams, None, &prefs_no_mem, &remembered, None, None)
                .subtitle_index,
            Some(2)
        );
    }

    #[test]
    fn missing_remembered_track_in_next_episode_falls_back_gracefully() {
        let ep1_path = Some("/tv/Show/Show.S01E01.mkv");
        let ep1_sub = subtitle_stream(
            3,
            Some("cht&jpn"),
            None,
            "ass",
            true,
            Some("/tv/Show/Show.S01E01.cht&jpn.ass"),
            false,
            false,
            None,
        );
        let remembered = RememberedTracks {
            series_subtitle: Some(TrackFingerprint::from_stream(&ep1_sub, ep1_path)),
            ..Default::default()
        };

        // Episode 2 lacks cht&jpn entirely, only has eng and chs&jpn
        let ep2_path = Some("/tv/Show/Show.S01E02.mkv");
        let ep2_streams = vec![
            audio_stream(1, Some("jpn"), Some("Japanese"), true),
            subtitle_stream(
                2,
                Some("eng"),
                Some("English"),
                "subrip",
                true,
                Some("/tv/Show/Show.S01E02.eng.srt"),
                false,
                false,
                None,
            ),
            subtitle_stream(
                4,
                Some("chs&jpn"),
                None,
                "ass",
                true,
                Some("/tv/Show/Show.S01E02.chs&jpn.ass"),
                false,
                false,
                None,
            ),
        ];

        let prefs = default_effective_prefs();
        let selected =
            select_default_tracks(&ep2_streams, ep2_path, &prefs, &remembered, None, None);
        assert_eq!(selected.subtitle_index, Some(4));

        // Episode 2 lacks Chinese completely -> Smart falls back to None (does not pick English)
        let ep2_eng_only = vec![
            audio_stream(1, Some("jpn"), Some("Japanese"), true),
            subtitle_stream(
                2,
                Some("eng"),
                Some("English"),
                "subrip",
                true,
                Some("/tv/Show/Show.S01E02.eng.srt"),
                false,
                false,
                None,
            ),
        ];
        let selected_none =
            select_default_tracks(&ep2_eng_only, ep2_path, &prefs, &remembered, None, None);
        assert_eq!(selected_none.subtitle_index, None);
    }

    #[test]
    fn british_english_and_video_stem_do_not_trigger_chinese_variant_false_positives() {
        let ep_path = Some("/tv/Great.Britain.S01E01.mkv");
        let en_gb = subtitle_stream(
            2,
            Some("en-GB"),
            Some("English (GB)"),
            "subrip",
            true,
            Some("/tv/Great.Britain.S01E01.en-GB.srt"),
            false,
            false,
            None,
        );
        let fp = TrackFingerprint::from_stream(&en_gb, ep_path);
        assert_eq!(fp.language.as_deref(), Some("eng"));
        assert_eq!(fp.variant, None);
        assert_eq!(fp.signature_label.as_deref(), Some("en-gb"));
    }

    #[test]
    fn effective_preferences_resolve_user_overrides_and_legacy_emby_fields() {
        let global = PlaybackTrackPreferences {
            audio_language_order: vec!["zh-mandarin".into(), "original".into()],
            subtitle_language_order: vec![
                "zh-hant-bilingual".into(),
                "zh-hant".into(),
                "zho".into(),
            ],
            subtitle_mode: "Always".into(),
            prefer_external_subtitles: true,
            prefer_ass_subtitles: true,
            prefer_text_subtitles: false,
        };

        // Empty user config inherits global defaults
        let inherited = EffectiveTrackPreferences::resolve(&global, &json!({}));
        assert_eq!(inherited.subtitle_mode, "Always");
        assert_eq!(
            inherited.audio_language_order,
            vec!["zh-mandarin", "original"]
        );
        assert_eq!(
            inherited.subtitle_language_order,
            vec!["zh-hant-bilingual", "zh-hant", "zho"]
        );
        assert!(!inherited.prefer_text_subtitles);

        // Legacy Emby client fields expand Chinese subtitle pref using global Chinese order
        let legacy = EffectiveTrackPreferences::resolve(
            &global,
            &json!({
                "PlayDefaultAudioTrack": false,
                "AudioLanguagePreference": "ja",
                "SubtitleLanguagePreference": "chi",
                "SubtitleMode": "Smart"
            }),
        );
        assert_eq!(legacy.audio_language_order, vec!["jpn", "original"]);
        assert_eq!(
            legacy.subtitle_language_order,
            vec!["zh-hant-bilingual", "zh-hant", "zho"]
        );
        // Default "Smart" without LinlangCustomSubtitleMode still inherits global "Always"
        assert_eq!(legacy.subtitle_mode, "Always");

        // Explicit LinlangCustomSubtitleMode = true lets user force "Smart" over global "Always"
        let custom_smart = EffectiveTrackPreferences::resolve(
            &global,
            &json!({
                "LinlangCustomSubtitleMode": true,
                "SubtitleMode": "Smart",
                "LinlangAudioLanguageOrder": ["zh-cantonese", "original"],
                "LinlangSubtitleLanguageOrder": ["eng"],
                "LinlangPreferExternalSubtitles": false,
                "LinlangPreferTextSubtitles": true
            }),
        );
        assert_eq!(custom_smart.subtitle_mode, "Smart");
        assert_eq!(
            custom_smart.audio_language_order,
            vec!["zh-cantonese", "original"]
        );
        assert_eq!(custom_smart.subtitle_language_order, vec!["eng"]);
        assert!(!custom_smart.prefer_external_subtitles);
        assert!(custom_smart.prefer_text_subtitles);
    }

    #[test]
    fn remembered_track_rejects_language_and_variant_conflicts_with_generic_titles() {
        // Episode 1 remembered English audio titled "5.1" must NOT match Episode 2 Japanese audio titled "5.1".
        let ep1_eng_audio = audio_stream(1, Some("eng"), Some("5.1"), false);
        let remembered_audio = RememberedTracks {
            series_audio: Some(TrackFingerprint::from_stream(&ep1_eng_audio, None)),
            ..Default::default()
        };
        let ep2_audio_streams = vec![
            audio_stream(1, Some("jpn"), Some("5.1"), false),
            audio_stream(2, Some("chi"), Some("国语"), true),
        ];
        let mut prefs = default_effective_prefs();
        prefs.audio_language_order = vec!["zh-mandarin".into(), "original".into()];
        let selected_audio = select_default_tracks(
            &ep2_audio_streams,
            None,
            &prefs,
            &remembered_audio,
            None,
            None,
        );
        assert_eq!(selected_audio.audio_index, Some(2));

        // Episode 1 remembered English subtitle titled "Forced" must NOT match Episode 2 Chinese subtitle titled "Forced".
        let ep1_eng_forced = subtitle_stream(
            2,
            Some("eng"),
            Some("Forced"),
            "subrip",
            false,
            None,
            false,
            true,
            None,
        );
        let remembered_sub = RememberedTracks {
            series_subtitle: Some(TrackFingerprint::from_stream(&ep1_eng_forced, None)),
            ..Default::default()
        };
        let ep2_sub_streams = vec![
            audio_stream(1, Some("jpn"), Some("Japanese"), true),
            subtitle_stream(
                2,
                Some("chi"),
                Some("Forced"),
                "subrip",
                false,
                None,
                false,
                true,
                None,
            ),
            subtitle_stream(
                3,
                Some("chi"),
                Some("简日双语"),
                "ass",
                false,
                None,
                false,
                false,
                None,
            ),
        ];
        let selected_sub = select_default_tracks(
            &ep2_sub_streams,
            None,
            &default_effective_prefs(),
            &remembered_sub,
            None,
            None,
        );
        assert_eq!(selected_sub.subtitle_index, Some(3));

        // Even with SubtitleMode=None, English "Forced" must not cross-match Chinese "Forced".
        let mut prefs_none = default_effective_prefs();
        prefs_none.subtitle_mode = "None".into();
        assert_eq!(
            select_default_tracks(
                &ep2_sub_streams,
                None,
                &prefs_none,
                &remembered_sub,
                None,
                None
            )
            .subtitle_index,
            None
        );

        // Explicit script variant conflict with identical generic title ("Forced") must also be rejected.
        let ep1_hans_forced = subtitle_stream(
            2,
            Some("zh-hans"),
            Some("Forced"),
            "subrip",
            false,
            None,
            false,
            true,
            None,
        );
        let remembered_hans = RememberedTracks {
            series_subtitle: Some(TrackFingerprint::from_stream(&ep1_hans_forced, None)),
            ..Default::default()
        };
        let ep2_hant_forced = vec![
            audio_stream(1, Some("jpn"), Some("Japanese"), true),
            subtitle_stream(
                2,
                Some("zh-hant"),
                Some("Forced"),
                "subrip",
                false,
                None,
                false,
                true,
                None,
            ),
        ];
        assert_eq!(
            select_default_tracks(
                &ep2_hant_forced,
                None,
                &prefs_none,
                &remembered_hans,
                None,
                None,
            )
            .subtitle_index,
            None
        );
    }
}
