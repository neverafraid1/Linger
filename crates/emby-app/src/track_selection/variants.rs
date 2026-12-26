use super::*;

pub(super) fn detect_audio_variant(stream: &MediaStream) -> Option<String> {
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

pub(super) fn detect_commentary(stream: &MediaStream) -> bool {
    let combined = join_non_empty(&[
        stream.title.as_deref(),
        stream.display_title.as_deref(),
        stream.comment.as_deref(),
    ]);
    is_commentary_text(&combined)
}

pub(super) fn is_commentary_text(text: &str) -> bool {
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

pub(super) fn detect_hearing_impaired(stream: &MediaStream, external_suffix: Option<&str>) -> bool {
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

pub(super) fn detect_subtitle_variant(
    stream: &MediaStream,
    external_suffix: Option<&str>,
) -> Option<String> {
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
