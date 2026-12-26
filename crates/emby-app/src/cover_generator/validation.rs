use super::*;

pub(super) fn parse_target_key_checked(raw: &str) -> AppResult<(CoverTargetKind, i64)> {
    parse_cover_target_key(raw.trim()).ok_or_else(|| {
        AppError::ValidationError(format!(
            "Invalid TargetKey '{raw}': expected 'library:<id>' or 'collection:<id>'"
        ))
    })
}

pub(super) fn parse_and_dedupe_target_keys(raw_keys: &[String]) -> AppResult<Vec<String>> {
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(raw_keys.len());
    for raw in raw_keys {
        let (kind, id) = parse_target_key_checked(raw)?;
        let canonical = format_cover_target_key(kind, id);
        if seen.insert(canonical.clone()) {
            out.push(canonical);
        }
    }
    Ok(out)
}

pub fn parse_positive_item_ids(values: &[String], field_name: &str) -> AppResult<Vec<i64>> {
    let mut ids = Vec::with_capacity(values.len());
    let mut seen = HashSet::new();
    for raw in values {
        let trimmed = raw.trim();
        let id = trimmed
            .parse::<i64>()
            .ok()
            .filter(|&id| id > 0)
            .ok_or_else(|| {
                AppError::ValidationError(format!(
                    "Invalid {field_name} ID '{raw}': must be a positive integer"
                ))
            })?;
        if seen.insert(id) {
            ids.push(id);
        }
    }
    Ok(ids)
}

pub(super) fn validate_hex_color(raw: &str, field_name: &str) -> AppResult<String> {
    normalize_hex_color_flexible(raw).ok_or_else(|| {
        AppError::ValidationError(format!(
            "Invalid {field_name} '{raw}': expected a 6-digit #RRGGBB hex color"
        ))
    })
}

pub(super) fn normalize_hex_color_flexible(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if let Some(exact) = normalize_hex_color(trimmed) {
        return Some(exact);
    }
    let bytes = trimmed.as_bytes();
    if bytes.len() == 4 && bytes[0] == b'#' && bytes[1..].iter().all(u8::is_ascii_hexdigit) {
        let r = bytes[1] as char;
        let g = bytes[2] as char;
        let b = bytes[3] as char;
        return Some(format!("#{r}{r}{g}{g}{b}{b}").to_ascii_uppercase());
    }
    None
}

pub(super) fn validate_font_id(raw: &str, field_name: &str) -> AppResult<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(AppError::ValidationError(format!(
            "{field_name} must not be empty"
        )));
    }
    if let Some(custom_res) = parse_custom_font_id(trimmed) {
        let clean = custom_res.map_err(AppError::ValidationError)?;
        return Ok(format!("{CUSTOM_FONT_PREFIX}{clean}"));
    }
    if trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
    {
        Ok(trimmed.to_ascii_lowercase())
    } else {
        Err(AppError::ValidationError(format!(
            "Invalid {field_name} '{raw}'"
        )))
    }
}
