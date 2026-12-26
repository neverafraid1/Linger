use super::*;

pub(super) fn match_remembered_track(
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
