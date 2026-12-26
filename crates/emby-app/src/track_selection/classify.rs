use super::*;

pub(super) fn classify_stream<'a>(
    stream: &'a MediaStream,
    media_path: Option<&str>,
) -> ClassifiedStream<'a> {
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
