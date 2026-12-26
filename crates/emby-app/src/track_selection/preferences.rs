use super::*;

pub(super) fn user_bool(config: &Value, key: &str, default: bool) -> bool {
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

pub(super) fn resolve_subtitle_mode(
    global: &PlaybackTrackPreferences,
    user_config: &Value,
) -> String {
    crate::user_helpers::resolve_effective_subtitle_mode(user_config, &global.subtitle_mode)
}

pub(super) fn resolve_audio_language_order(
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

pub(super) fn resolve_subtitle_language_order(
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

pub(super) fn is_chinese_pref_token(token: &str) -> bool {
    token.starts_with("zh-") || matches!(token, "zho" | "yue" | "chi" | "zh" | "cmn")
}

pub(super) fn normalize_pref_token(raw: &str, is_audio: bool) -> Option<String> {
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
