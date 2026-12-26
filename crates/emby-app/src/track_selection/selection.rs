use super::*;

pub(super) fn select_audio_track(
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

pub(super) fn select_subtitle_track(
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
                select_ranked_subtitle(subtitle_streams.iter(), prefs, false, false)
            }
        }
        "Always" => select_ranked_subtitle(subtitle_streams.iter(), prefs, false, false)
            .or_else(|| fallback_always_subtitle(subtitle_streams)),
        "Default" => select_ranked_subtitle(
            subtitle_streams
                .iter()
                .filter(|c| c.stream.is_default || c.stream.is_forced),
            prefs,
            false,
            true,
        ),
        "HearingImpaired" => select_ranked_subtitle(subtitle_streams.iter(), prefs, true, false),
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
    let forced = subtitle_streams.iter().filter(|c| c.stream.is_forced);
    let allow_unmatched = prefs.subtitle_language_order.is_empty();
    select_ranked_subtitle(forced, prefs, false, allow_unmatched)
}

fn select_ranked_subtitle<'a, 'b: 'a>(
    candidates: impl Iterator<Item = &'a ClassifiedStream<'b>>,
    prefs: &EffectiveTrackPreferences,
    prefer_hi: bool,
    allow_unmatched: bool,
) -> Option<i32> {
    let normalized_order: Vec<String> = prefs
        .subtitle_language_order
        .iter()
        .filter_map(|t| normalize_pref_token(t, false))
        .collect();

    candidates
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
