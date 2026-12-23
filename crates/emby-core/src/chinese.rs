//! Chinese text normalization, Traditional-to-Simplified conversion,
//! polyphonic pinyin token generation, and A–Z pinyin sort keys.

use std::collections::HashSet;

use pinyin::{ToPinyin, ToPinyinMulti};

const MAX_POLYPHONIC_VARIANTS: usize = 8;

/// Convert full-width ASCII characters to half-width, convert Traditional
/// Chinese to Simplified Chinese, and fold to lowercase.
pub fn normalize_simplified(input: &str) -> String {
    let half_width = to_half_width_ascii(input.trim());
    let simplified = fast2s::convert(&half_width);
    simplified.to_lowercase()
}

/// Normalize a user search term for Chinese-enhanced matching (Traditional →
/// Simplified, full-width → half-width, lowercase, collapsed whitespace).
pub fn normalize_search_query(input: &str) -> String {
    normalize_simplified(input)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Strip punctuation and whitespace from a normalized search query so SQL
/// queries like `"三体 黑暗森林"` can match indexed compact forms (`"三体黑暗森林"`).
pub fn compact_search_query(input: &str) -> String {
    strip_non_alphanumeric_and_hanzi(&normalize_search_query(input))
}

/// Return true if the string contains at least one Han character recognized by
/// the pinyin dictionary.
pub fn contains_hanzi(input: &str) -> bool {
    input.chars().any(|c| c.to_pinyin().is_some())
}

/// Build a newline-separated search index text covering:
/// 1. Raw lowercased forms (plus verbatim text when non-ASCII uppercase letters
///    are present so PostgreSQL libc `LOWER()` matches Rust Unicode casing, e.g.
///    Greek final sigma `ΝΙΚΟΣ` -> `νικοσ`/`νικος`).
/// 2. Simplified normalized forms of each non-empty field (enables bi-directional
///    Traditional/Simplified matching when queries are also simplified).
/// 3. Punctuation/space-stripped simplified forms (so `龙珠改` matches `龙珠：改`).
/// 4. Compact full pinyin (`longzhugai`), spaced full pinyin (`long zhu gai`),
///    and initials (`lzg`) with polyphonic variants (capped at 8) for Chinese text.
pub fn build_search_tokens(fields: &[Option<&str>]) -> String {
    let mut lines: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut push_unique = |candidate: String| {
        let trimmed = candidate.trim();
        if !trimmed.is_empty() && seen.insert(trimmed.to_string()) {
            lines.push(trimmed.to_string());
        }
    };

    for field in fields.iter().flatten() {
        let trimmed = field.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.chars().any(|c| !c.is_ascii() && c.is_uppercase()) {
            push_unique(trimmed.to_string());
        }
        push_unique(trimmed.to_lowercase());

        let simplified = normalize_simplified(trimmed);
        push_unique(simplified.clone());

        let compact_text = strip_non_alphanumeric_and_hanzi(&simplified);
        if compact_text != simplified {
            push_unique(compact_text);
        }

        if contains_hanzi(&simplified) {
            for (compact, spaced, initials) in pinyin_variants(&simplified) {
                push_unique(compact);
                push_unique(spaced);
                push_unique(initials);
            }
        }
    }

    lines.join("\n")
}

/// Compute an A–Z sortable key for `SortBy=SortName`, `NameStartsWith`,
/// `NameStartsWithOrGreater`, `NameLessThan`, and `/Items/Prefixes`.
///
/// Chinese titles are transliterated to space-delimited lowercase plain pinyin
/// (e.g. `龙珠改` → `long zhu gai`, `《三体》` → `san ti`), while pure ASCII
/// titles preserve their existing lowercase sort order (`Matrix` → `matrix`,
/// `2001太空漫游` → `2001 tai kong man you`).
pub fn pinyin_sort_key(name: &str, sort_name: Option<&str>) -> String {
    let raw = sort_name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| name.trim());
    if raw.is_empty() {
        return String::new();
    }

    let stripped = trim_decorations(raw);
    let effective = if stripped.is_empty() { raw } else { stripped };
    let simplified = normalize_simplified(effective);

    let mut out = String::with_capacity(simplified.len() * 2);
    let mut last_was_space = true;
    let mut last_was_hanzi = false;

    for ch in simplified.chars() {
        if let Some(py) = ch.to_pinyin() {
            if !out.is_empty() && !last_was_space {
                out.push(' ');
            }
            out.push_str(py.plain());
            last_was_space = false;
            last_was_hanzi = true;
        } else if ch.is_whitespace() {
            if !last_was_space {
                out.push(' ');
                last_was_space = true;
            }
            last_was_hanzi = false;
        } else {
            if last_was_hanzi && ch.is_ascii_alphanumeric() && !last_was_space {
                out.push(' ');
            }
            out.push(ch);
            last_was_space = false;
            last_was_hanzi = false;
        }
    }

    out.trim().to_string()
}

/// In-memory Chinese-enhanced substring matcher for Rust-side filtered lists
/// (people, collections, genres, studios).
pub fn matches_chinese_search(fields: &[Option<&str>], query: &str) -> bool {
    let raw_query = query.trim();
    if raw_query.is_empty() {
        return true;
    }
    let raw_lower = raw_query.to_lowercase();
    if fields
        .iter()
        .flatten()
        .any(|field| field.to_lowercase().contains(&raw_lower))
    {
        return true;
    }
    let normalized_query = normalize_search_query(raw_query);
    if normalized_query.is_empty() {
        return true;
    }
    let compact_query = strip_non_alphanumeric_and_hanzi(&normalized_query);
    let index = build_search_tokens(fields);
    index.contains(&normalized_query)
        || (!compact_query.is_empty() && index.contains(&compact_query))
}

fn to_half_width_ascii(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '\u{3000}' => out.push(' '),
            '\u{FF01}'..='\u{FF5E}' => {
                if let Some(ascii) = char::from_u32((ch as u32) - 0xFEE0) {
                    out.push(ascii);
                } else {
                    out.push(ch);
                }
            }
            _ => out.push(ch),
        }
    }
    out
}

fn trim_decorations(input: &str) -> &str {
    input.trim_matches(|ch: char| {
        ch.is_whitespace()
            || matches!(
                ch,
                '《' | '》'
                    | '【'
                    | '】'
                    | '「'
                    | '」'
                    | '『'
                    | '』'
                    | '〈'
                    | '〉'
                    | '“'
                    | '”'
                    | '‘'
                    | '’'
                    | '['
                    | ']'
                    | '('
                    | ')'
                    | '"'
                    | '\''
                    | '·'
                    | '—'
                    | '-'
                    | '•'
                    | '…'
            )
    })
}

fn strip_non_alphanumeric_and_hanzi(input: &str) -> String {
    input
        .chars()
        .filter(|ch| ch.is_alphanumeric() || ch.to_pinyin().is_some())
        .collect()
}

/// Produce up to `MAX_POLYPHONIC_VARIANTS` deduplicated `(compact_full, spaced_full, initials)`
/// triples from a simplified lowercase string containing Hanzi.
fn pinyin_variants(simplified: &str) -> Vec<(String, String, String)> {
    // Tokenize into units: each Hanzi becomes a list of unique plain readings,
    // and each contiguous ASCII alphanumeric word stays together as one token.
    enum Unit {
        Hanzi(Vec<&'static str>),
        AsciiWord(String),
    }

    let mut units: Vec<Unit> = Vec::new();
    let mut ascii_buf = String::new();
    let flush_ascii = |buf: &mut String, out: &mut Vec<Unit>| {
        if !buf.is_empty() {
            out.push(Unit::AsciiWord(std::mem::take(buf)));
        }
    };

    for ch in simplified.chars() {
        if let Some(multi) = ch.to_pinyin_multi() {
            flush_ascii(&mut ascii_buf, &mut units);
            let mut readings: Vec<&'static str> = Vec::new();
            for py in multi {
                let plain = py.plain();
                if !readings.contains(&plain) {
                    readings.push(plain);
                }
            }
            if !readings.is_empty() {
                units.push(Unit::Hanzi(readings));
            }
        } else if ch.is_ascii_alphanumeric() {
            ascii_buf.push(ch.to_ascii_lowercase());
        } else {
            flush_ascii(&mut ascii_buf, &mut units);
        }
    }
    flush_ascii(&mut ascii_buf, &mut units);

    if units.is_empty() {
        return Vec::new();
    }

    let mut variants: Vec<(String, String, String)> =
        vec![(String::new(), String::new(), String::new())];

    for unit in &units {
        match unit {
            Unit::AsciiWord(word) => {
                let first_char = word.chars().next();
                for (compact, spaced, initials) in &mut variants {
                    compact.push_str(word);
                    if !spaced.is_empty() {
                        spaced.push(' ');
                    }
                    spaced.push_str(word);
                    if let Some(first) = first_char {
                        initials.push(first);
                    }
                }
            }
            Unit::Hanzi(readings) => {
                if readings.len() == 1 || variants.len() >= MAX_POLYPHONIC_VARIANTS {
                    let reading = readings[0];
                    let initial = reading.chars().next();
                    for (compact, spaced, initials) in &mut variants {
                        compact.push_str(reading);
                        if !spaced.is_empty() {
                            spaced.push(' ');
                        }
                        spaced.push_str(reading);
                        if let Some(first) = initial {
                            initials.push(first);
                        }
                    }
                } else {
                    let mut next_variants = Vec::with_capacity(
                        (variants.len() * readings.len()).min(MAX_POLYPHONIC_VARIANTS),
                    );
                    'outer: for (compact, spaced, initials) in &variants {
                        for &reading in readings {
                            if next_variants.len() >= MAX_POLYPHONIC_VARIANTS {
                                break 'outer;
                            }
                            let mut c = compact.clone();
                            c.push_str(reading);
                            let mut s = spaced.clone();
                            if !s.is_empty() {
                                s.push(' ');
                            }
                            s.push_str(reading);
                            let mut i = initials.clone();
                            if let Some(first) = reading.chars().next() {
                                i.push(first);
                            }
                            next_variants.push((c, s, i));
                        }
                    }
                    variants = next_variants;
                }
            }
        }
    }

    variants
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_pinyin_full_spaced_initials_and_traditional_simplified_tokens() {
        let tokens = build_search_tokens(&[Some("龙珠改"), Some("Dragon Ball Z Kai")]);
        assert!(tokens.contains("龙珠改"));
        assert!(tokens.contains("longzhugai"));
        assert!(tokens.contains("long zhu gai"));
        assert!(tokens.contains("lzg"));
        assert!(tokens.contains("dragon ball z kai"));

        // Traditional query matches Simplified title
        assert!(matches_chinese_search(&[Some("龙珠改")], "龍珠改"));
        // Simplified query matches Traditional title
        assert!(matches_chinese_search(&[Some("龍珠改")], "龙珠改"));
        // Initials & full pinyin match
        assert!(matches_chinese_search(&[Some("龙珠改")], "LZG"));
        assert!(matches_chinese_search(&[Some("龙珠改")], "longzhu"));
        assert!(matches_chinese_search(&[Some("龙珠改")], "long zhu"));
    }

    #[test]
    fn supports_polyphonic_characters_in_chinese_titles() {
        // 重庆森林: 重 = zhong / chong
        assert!(matches_chinese_search(&[Some("重庆森林")], "cqsl"));
        assert!(matches_chinese_search(&[Some("重庆森林")], "zqsl"));
        assert!(matches_chinese_search(&[Some("重庆森林")], "chongqing"));

        // 甄嬛传: 传 = chuan / zhuan
        assert!(matches_chinese_search(&[Some("甄嬛传")], "zhz"));
        assert!(matches_chinese_search(&[Some("甄嬛传")], "zhc"));
    }

    #[test]
    fn builds_clean_az_pinyin_sort_keys() {
        assert_eq!(pinyin_sort_key("龙珠改", None), "long zhu gai");
        assert_eq!(pinyin_sort_key("黑袍纠察队", None), "hei pao jiu cha dui");
        assert_eq!(pinyin_sort_key("《三体》", None), "san ti");
        assert_eq!(pinyin_sort_key("The Matrix", Some("Matrix")), "matrix");
        assert_eq!(
            pinyin_sort_key("2001太空漫游", None),
            "2001 tai kong man you"
        );
        assert_eq!(pinyin_sort_key("龍珠改", None), "long zhu gai");
    }

    #[test]
    fn handles_punctuation_and_full_width_ascii() {
        assert!(matches_chinese_search(&[Some("龙珠：改")], "龙珠改"));
        assert!(matches_chinese_search(&[Some("黑袍纠察队")], "ＨＰＪＣＤ"));
        assert_eq!(normalize_search_query("  龍珠ＧＡＩ　"), "龙珠gai");
    }

    #[test]
    fn normalize_search_query_collapses_whitespace() {
        assert_eq!(
            normalize_search_query("三体   \u{3000}\t黑暗森林"),
            "三体 黑暗森林"
        );
    }

    #[test]
    fn build_search_tokens_preserves_raw_traditional_and_full_width_superset() {
        let trad = build_search_tokens(&[Some("龍珠改")]);
        assert!(trad.lines().any(|line| line == "龍珠改"), "got: {trad}");
        assert!(trad.lines().any(|line| line == "龙珠改"), "got: {trad}");
        assert!(trad.lines().any(|line| line == "lzg"), "got: {trad}");

        let fw = build_search_tokens(&[Some("Ｄｒａｇｏｎ  Ball")]);
        assert!(
            fw.lines().any(|line| line == "ｄｒａｇｏｎ  ball"),
            "got: {fw}"
        );
        assert!(fw.lines().any(|line| line == "dragon  ball"), "got: {fw}");
        assert!(fw.lines().any(|line| line == "dragonball"), "got: {fw}");

        // Pure ASCII / already-simplified title incurs zero duplicate lines
        assert_eq!(build_search_tokens(&[Some("Inception")]), "inception");

        // 1-character titles are preserved verbatim
        let single = build_search_tokens(&[Some("X"), Some("M"), Some("龙")]);
        assert!(single.lines().any(|line| line == "x"), "got: {single}");
        assert!(single.lines().any(|line| line == "m"), "got: {single}");
        assert!(single.lines().any(|line| line == "龙"), "got: {single}");

        // Non-ASCII uppercase preserves verbatim text so PG libc LOWER() matches
        // contextual casing (e.g. Greek final sigma ΝΙΚΟΣ -> νικοσ vs Rust νικος)
        let greek = build_search_tokens(&[Some("ΝΙΚΟΣ")]);
        assert!(greek.lines().any(|line| line == "ΝΙΚΟΣ"), "got: {greek}");
        assert!(greek.lines().any(|line| line == "νικος"), "got: {greek}");
    }
}
