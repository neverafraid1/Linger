use super::*;

pub(super) fn normalize_language_code(raw: &str) -> Option<String> {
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

pub(super) fn map_known_language_code(code: &str) -> Option<&'static str> {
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

pub(super) fn broad_language_family(lang: &str) -> &str {
    match lang {
        "zho" | "yue" | "chi" | "zh" | "cmn" => "zho",
        other => other,
    }
}

pub(super) fn preference_token_broad_family(token: &str) -> Option<String> {
    let lower = token.trim().to_ascii_lowercase().replace('_', "-");
    if lower.is_empty() || lower == "original" {
        return None;
    }
    if is_chinese_pref_token(&lower) {
        return Some("zho".to_string());
    }
    normalize_language_code(&lower).map(|lang| broad_language_family(&lang).to_string())
}

pub(super) fn infer_language_from_text(text: &str, is_subtitle: bool) -> Option<String> {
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

pub(super) fn split_primary_chunks(lower: &str) -> impl Iterator<Item = &str> {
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
