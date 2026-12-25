//! Library & collection cover generator configuration, enums, and validation helpers.

use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Serialize};

/// Settings key persisted in `server_settings` for cover generator configuration.
pub const COVER_GENERATOR_SETTING_KEY: &str = "linlang_cover_generator_v1";

pub const DEFAULT_COVER_FONT: &str = "smiley-sans";
pub const DEFAULT_COVER_ENGLISH_FONT: &str = "montserrat";
pub const DEFAULT_COVER_BG_COLOR: &str = "#182235";
pub const CUSTOM_FONT_PREFIX: &str = "custom:";
pub const MAX_CUSTOM_FONT_FILENAME_LEN: usize = 128;

const MAX_ITEM_OVERRIDE_IDS: usize = 64;
const MAX_TITLE_LEN: usize = 80;
const MAX_SUBTITLE_LEN: usize = 80;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoverTemplate {
    #[default]
    DiagonalCollage,
    LayeredFan,
    HeroBackdrop,
    GridCollage,
}

impl CoverTemplate {
    pub const ALL: [Self; 4] = [
        Self::DiagonalCollage,
        Self::LayeredFan,
        Self::HeroBackdrop,
        Self::GridCollage,
    ];
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum CoverAspectRatio {
    #[default]
    #[serde(rename = "landscape_16x9", alias = "landscape16x9", alias = "16:9")]
    Landscape16x9,
    #[serde(rename = "portrait_2x3", alias = "portrait2x3", alias = "2:3")]
    Portrait2x3,
}

impl CoverAspectRatio {
    pub const ALL: [Self; 2] = [Self::Landscape16x9, Self::Portrait2x3];

    pub const fn dimensions(self) -> (u32, u32) {
        match self {
            Self::Landscape16x9 => (1920, 1080),
            Self::Portrait2x3 => (1000, 1500),
        }
    }

    pub const fn is_portrait(self) -> bool {
        matches!(self, Self::Portrait2x3)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoverSelectionMode {
    #[default]
    TopRated,
    RecentlyAdded,
    Random,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoverColorMode {
    #[default]
    AutoPalette,
    Custom,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoverFontScale {
    Compact,
    #[default]
    Standard,
    Large,
}

impl CoverFontScale {
    pub const ALL: [Self; 3] = [Self::Compact, Self::Standard, Self::Large];

    pub const fn multiplier(self) -> f32 {
        match self {
            Self::Compact => 0.84,
            Self::Standard => 1.0,
            Self::Large => 1.18,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoverImageFormat {
    #[default]
    Jpeg,
    Webp,
}

impl CoverImageFormat {
    pub const ALL: [Self; 2] = [Self::Jpeg, Self::Webp];

    pub const fn content_type(self) -> &'static str {
        match self {
            Self::Jpeg => "image/jpeg",
            Self::Webp => "image/webp",
        }
    }

    pub const fn extension(self) -> &'static str {
        match self {
            Self::Jpeg => "jpg",
            Self::Webp => "webp",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoverTargetKind {
    Library,
    Collection,
}

impl CoverTargetKind {
    pub const fn as_prefix(self) -> &'static str {
        match self {
            Self::Library => "library",
            Self::Collection => "collection",
        }
    }

    pub const fn default_aspect_ratio(self) -> CoverAspectRatio {
        match self {
            Self::Library => CoverAspectRatio::Landscape16x9,
            Self::Collection => CoverAspectRatio::Portrait2x3,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct CoverTargetConfig {
    pub template: Option<CoverTemplate>,
    pub aspect_ratio: Option<CoverAspectRatio>,
    pub title: Option<String>,
    pub subtitle: Option<String>,
    pub font: Option<String>,
    pub english_font: Option<String>,
    pub font_scale: Option<CoverFontScale>,
    pub selection_mode: Option<CoverSelectionMode>,
    pub color_mode: Option<CoverColorMode>,
    pub bg_color: Option<String>,
    pub pinned_item_ids: Vec<i64>,
    pub excluded_item_ids: Vec<i64>,
    pub last_generated_tag: Option<String>,
    pub last_generated_at: Option<String>,
    pub excluded: bool,
}

impl CoverTargetConfig {
    pub fn normalized(mut self) -> Self {
        self.title = normalize_optional_text(self.title, MAX_TITLE_LEN, false);
        self.subtitle = normalize_optional_text(self.subtitle, MAX_SUBTITLE_LEN, false);
        self.font = normalize_optional_font_id(self.font);
        self.english_font = normalize_optional_font_id(self.english_font);
        self.bg_color = self.bg_color.as_deref().and_then(normalize_hex_color);
        self.pinned_item_ids = normalize_item_ids(self.pinned_item_ids);
        let pinned_set: HashSet<i64> = self.pinned_item_ids.iter().copied().collect();
        self.excluded_item_ids = normalize_item_ids(self.excluded_item_ids)
            .into_iter()
            .filter(|id| !pinned_set.contains(id))
            .collect();
        self.last_generated_tag = normalize_optional_text(self.last_generated_tag, 128, false);
        self.last_generated_at = normalize_optional_text(self.last_generated_at, 64, false);
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct CoverGeneratorConfig {
    pub default_template: CoverTemplate,
    pub default_font: String,
    pub default_english_font: String,
    pub default_font_scale: CoverFontScale,
    pub default_selection_mode: CoverSelectionMode,
    pub default_color_mode: CoverColorMode,
    pub default_bg_color: String,
    pub default_output_format: CoverImageFormat,
    pub respect_manual_covers: bool,
    pub excluded_target_keys: Vec<String>,
    pub targets: BTreeMap<String, CoverTargetConfig>,
}

impl Default for CoverGeneratorConfig {
    fn default() -> Self {
        Self {
            default_template: CoverTemplate::default(),
            default_font: DEFAULT_COVER_FONT.to_string(),
            default_english_font: DEFAULT_COVER_ENGLISH_FONT.to_string(),
            default_font_scale: CoverFontScale::default(),
            default_selection_mode: CoverSelectionMode::default(),
            default_color_mode: CoverColorMode::default(),
            default_bg_color: DEFAULT_COVER_BG_COLOR.to_string(),
            default_output_format: CoverImageFormat::Jpeg,
            respect_manual_covers: true,
            excluded_target_keys: Vec::new(),
            targets: BTreeMap::new(),
        }
    }
}

/// Fully resolved cover settings for a concrete library or collection target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedCoverTargetConfig {
    pub target_key: String,
    pub kind: CoverTargetKind,
    pub target_id: i64,
    pub template: CoverTemplate,
    pub aspect_ratio: CoverAspectRatio,
    pub title: String,
    pub subtitle: String,
    pub font: String,
    pub english_font: String,
    pub font_scale: CoverFontScale,
    pub selection_mode: CoverSelectionMode,
    pub color_mode: CoverColorMode,
    pub bg_color: String,
    pub output_format: CoverImageFormat,
    pub pinned_item_ids: Vec<i64>,
    pub excluded_item_ids: Vec<i64>,
    pub excluded: bool,
}

impl CoverGeneratorConfig {
    pub fn normalized(mut self) -> Self {
        self.default_font = normalize_font_id(&self.default_font, DEFAULT_COVER_FONT);
        self.default_english_font =
            normalize_font_id(&self.default_english_font, DEFAULT_COVER_ENGLISH_FONT);
        self.default_bg_color = normalize_hex_color(&self.default_bg_color)
            .unwrap_or_else(|| DEFAULT_COVER_BG_COLOR.to_string());

        let mut seen_excluded = HashSet::new();
        self.excluded_target_keys = self
            .excluded_target_keys
            .into_iter()
            .filter_map(|key| {
                let (kind, id) = parse_cover_target_key(key.trim())?;
                let canonical = format_cover_target_key(kind, id);
                seen_excluded.insert(canonical.clone()).then_some(canonical)
            })
            .collect();

        let mut clean_targets = BTreeMap::new();
        for (raw_key, target) in self.targets {
            if let Some((kind, id)) = parse_cover_target_key(raw_key.trim()) {
                let canonical = format_cover_target_key(kind, id);
                clean_targets.insert(canonical, target.normalized());
            }
        }
        self.targets = clean_targets;
        self
    }

    pub fn resolve_target(
        &self,
        kind: CoverTargetKind,
        target_id: i64,
        default_name: &str,
    ) -> ResolvedCoverTargetConfig {
        let target_key = format_cover_target_key(kind, target_id);
        let override_cfg = self.targets.get(&target_key);
        let default_title = default_name.trim();
        let title = override_cfg
            .and_then(|cfg| cfg.title.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(default_title)
            .to_string();
        let subtitle = match override_cfg.and_then(|cfg| cfg.subtitle.as_deref()) {
            Some(explicit) => explicit.trim().to_string(),
            None => default_english_subtitle_for_kind(&title, kind),
        };
        let font = override_cfg
            .and_then(|cfg| cfg.font.as_deref())
            .and_then(valid_non_empty_font_id)
            .unwrap_or_else(|| normalize_font_id(&self.default_font, DEFAULT_COVER_FONT));
        let english_font = override_cfg
            .and_then(|cfg| cfg.english_font.as_deref())
            .and_then(valid_non_empty_font_id)
            .unwrap_or_else(|| {
                normalize_font_id(&self.default_english_font, DEFAULT_COVER_ENGLISH_FONT)
            });
        let bg_color = override_cfg
            .and_then(|cfg| cfg.bg_color.as_deref())
            .and_then(normalize_hex_color)
            .or_else(|| normalize_hex_color(&self.default_bg_color))
            .unwrap_or_else(|| DEFAULT_COVER_BG_COLOR.to_string());
        let excluded = override_cfg.is_some_and(|cfg| cfg.excluded)
            || self
                .excluded_target_keys
                .iter()
                .any(|key| key == &target_key);

        ResolvedCoverTargetConfig {
            target_key,
            kind,
            target_id,
            template: override_cfg
                .and_then(|cfg| cfg.template)
                .unwrap_or(self.default_template),
            aspect_ratio: override_cfg
                .and_then(|cfg| cfg.aspect_ratio)
                .unwrap_or_else(|| kind.default_aspect_ratio()),
            title,
            subtitle,
            font,
            english_font,
            font_scale: override_cfg
                .and_then(|cfg| cfg.font_scale)
                .unwrap_or(self.default_font_scale),
            selection_mode: override_cfg
                .and_then(|cfg| cfg.selection_mode)
                .unwrap_or(self.default_selection_mode),
            color_mode: override_cfg
                .and_then(|cfg| cfg.color_mode)
                .unwrap_or(self.default_color_mode),
            bg_color,
            output_format: self.default_output_format,
            pinned_item_ids: override_cfg
                .map(|cfg| cfg.pinned_item_ids.clone())
                .unwrap_or_default(),
            excluded_item_ids: override_cfg
                .map(|cfg| cfg.excluded_item_ids.clone())
                .unwrap_or_default(),
            excluded,
        }
    }
}

/// Format a canonical target key (`library:{id}` or `collection:{id}`).
pub fn format_cover_target_key(kind: CoverTargetKind, id: i64) -> String {
    format!("{}:{id}", kind.as_prefix())
}

/// Parse a canonical target key (`library:{id}` or `collection:{id}`).
pub fn parse_cover_target_key(key: &str) -> Option<(CoverTargetKind, i64)> {
    let (prefix, raw_id) = key.split_once(':')?;
    if raw_id.is_empty() || !raw_id.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let id = raw_id.parse::<i64>().ok()?;
    if id <= 0 {
        return None;
    }
    let kind = match prefix {
        "library" => CoverTargetKind::Library,
        "collection" => CoverTargetKind::Collection,
        _ => return None,
    };
    Some((kind, id))
}

/// Validate a 6-digit `#RRGGBB` hex color string.
pub fn is_valid_hex_color(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 7 && bytes[0] == b'#' && bytes[1..].iter().all(u8::is_ascii_hexdigit)
}

/// Trim and normalize a `#RRGGBB` hex color string to uppercase `#RRGGBB`.
pub fn normalize_hex_color(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if is_valid_hex_color(trimmed) {
        Some(trimmed.to_ascii_uppercase())
    } else {
        None
    }
}

/// Validate and sanitize a custom uploaded font filename.
///
/// Rejects path separators (`/`, `\`), parent traversal (`..`), hidden dotfiles
/// (leading `.`), control characters, missing stems, lengths over 128 chars,
/// and extensions other than `.ttf`, `.otf`, or `.ttc`.
pub fn sanitize_custom_font_filename(raw: &str) -> Result<String, String> {
    if raw.is_empty() || raw.trim().is_empty() {
        return Err("Font filename must not be empty".to_string());
    }
    if raw.len() > MAX_CUSTOM_FONT_FILENAME_LEN
        || raw.chars().count() > MAX_CUSTOM_FONT_FILENAME_LEN
    {
        return Err(format!(
            "Font filename must not exceed {MAX_CUSTOM_FONT_FILENAME_LEN} characters"
        ));
    }
    if raw.chars().any(char::is_control) {
        return Err("Font filename must not contain control characters".to_string());
    }
    if raw.contains('/') || raw.contains('\\') || raw.contains("..") {
        return Err("Font filename must not contain path separators or traversal".to_string());
    }
    if raw != raw.trim() {
        return Err("Font filename must not have leading or trailing whitespace".to_string());
    }
    if raw.starts_with('.') {
        return Err("Font filename must not start with '.'".to_string());
    }
    let Some((stem, ext)) = raw.rsplit_once('.') else {
        return Err("Font filename must end with .ttf, .otf, or .ttc".to_string());
    };
    if stem.is_empty() {
        return Err("Font filename stem must not be empty".to_string());
    }
    let ext_lower = ext.to_ascii_lowercase();
    if !matches!(ext_lower.as_str(), "ttf" | "otf" | "ttc") {
        return Err("Font filename must end with .ttf, .otf, or .ttc".to_string());
    }
    Ok(raw.to_string())
}

/// If `font_id` starts with `custom:`, validate its filename portion.
pub fn parse_custom_font_id(font_id: &str) -> Option<Result<String, String>> {
    font_id
        .strip_prefix(CUSTOM_FONT_PREFIX)
        .map(sanitize_custom_font_filename)
}

/// Map a library or collection name to a tasteful English subtitle.
pub fn default_english_subtitle(name: &str) -> String {
    let kind = if name.contains("合集") || name.contains("系列") {
        CoverTargetKind::Collection
    } else {
        CoverTargetKind::Library
    };
    default_english_subtitle_for_kind(name, kind)
}

/// Map a library or collection name to a tasteful English subtitle, using the
/// target kind for the final fallback (`COLLECTION` vs `MEDIA LIBRARY`).
pub fn default_english_subtitle_for_kind(name: &str, kind: CoverTargetKind) -> String {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return fallback_subtitle_for_kind(kind).to_string();
    }

    if let Some(exact) = match_exact_subtitle(trimmed) {
        return exact.to_string();
    }

    if let Some(keyword) = match_keyword_subtitle(trimmed) {
        return keyword.to_string();
    }

    if trimmed.is_ascii() {
        let upper = trimmed.to_ascii_uppercase();
        if upper.chars().any(|c| c.is_ascii_alphanumeric()) {
            return truncate_chars(&upper, 40);
        }
    }

    fallback_subtitle_for_kind(kind).to_string()
}

fn fallback_subtitle_for_kind(kind: CoverTargetKind) -> &'static str {
    match kind {
        CoverTargetKind::Collection => "COLLECTION",
        CoverTargetKind::Library => "MEDIA LIBRARY",
    }
}

fn match_exact_subtitle(name: &str) -> Option<&'static str> {
    let lower = name.to_ascii_lowercase();
    match lower.as_str() {
        "imdb top 250" => return Some("IMDB TOP 250"),
        "4k" | "uhd" | "4k uhd" => return Some("4K ULTRA HD"),
        "hdr" | "dolby vision" => return Some("DOLBY VISION"),
        "movies" | "movie" => return Some("MOVIES"),
        "tv shows" | "tv series" | "series" => return Some("TV SERIES"),
        "anime" => return Some("ANIME"),
        "documentaries" | "documentary" => return Some("DOCUMENTARIES"),
        "kids" | "family" => return Some("KIDS & FAMILY"),
        "concerts" | "concert" => return Some("CONCERTS"),
        _ => {}
    }

    match name {
        "华语电影" | "国产电影" | "中国电影" | "港台电影" => Some("CHINESE MOVIES"),
        "外语电影" | "海外电影" | "欧美电影" => Some("WORLD CINEMA"),
        "动画电影" => Some("ANIMATED FILMS"),
        "纪录电影" | "纪录片" => Some("DOCUMENTARIES"),
        "纪录剧集" => Some("DOCUSERIES"),
        "国产剧" | "华语剧" | "港剧" | "台剧" => Some("CHINESE DRAMAS"),
        "欧美剧" | "美剧" | "英剧" => Some("WESTERN SERIES"),
        "亚洲剧" | "日韩剧" => Some("ASIAN DRAMAS"),
        "日剧" => Some("JAPANESE DRAMAS"),
        "韩剧" => Some("KOREAN DRAMAS"),
        "动漫" | "动画" | "番剧" | "日漫" | "国漫" => Some("ANIME"),
        "儿童" | "少儿" | "亲子" => Some("KIDS & FAMILY"),
        "综艺" | "真人秀" => Some("VARIETY SHOWS"),
        "演唱会" | "音乐会" => Some("CONCERTS"),
        "电影" | "影片" => Some("MOVIES"),
        "剧集" | "电视剧" | "连续剧" => Some("TV SERIES"),
        "短剧" | "迷你剧" => Some("MINI SERIES"),
        "猜你喜欢" | "为你推荐" => Some("RECOMMENDED FOR YOU"),
        "高分佳作" | "高分精选" | "口碑佳作" => Some("TOP RATED"),
        "高分电影" => Some("TOP RATED MOVIES"),
        "高分剧集" => Some("TOP RATED SERIES"),
        "最近新增" | "最新上线" | "近期新增" => Some("RECENTLY ADDED"),
        "近期未看" | "未看清单" => Some("UNWATCHED"),
        "杜比视界" | "4K 杜比视界" => Some("DOLBY VISION"),
        "科幻" | "科幻电影" => Some("SCI-FI"),
        "动作" | "动作电影" => Some("ACTION"),
        "喜剧" | "喜剧电影" => Some("COMEDY"),
        "悬疑" | "悬疑惊悚" => Some("MYSTERY & THRILLER"),
        "恐怖" | "惊悚" => Some("HORROR"),
        "爱情" | "爱情电影" => Some("ROMANCE"),
        "音乐" | "音乐视频" => Some("MUSIC"),
        "体育" | "运动" => Some("SPORTS"),
        "合集" | "精选合集" => Some("COLLECTION"),
        _ => None,
    }
}

fn match_keyword_subtitle(name: &str) -> Option<&'static str> {
    // Ordered from most specific to most general so compound titles match accurately.
    const KEYWORDS: &[(&str, &str)] = &[
        ("华语电影", "CHINESE MOVIES"),
        ("国产电影", "CHINESE MOVIES"),
        ("外语电影", "WORLD CINEMA"),
        ("海外电影", "WORLD CINEMA"),
        ("动画电影", "ANIMATED FILMS"),
        ("纪录电影", "DOCUMENTARIES"),
        ("纪录剧集", "DOCUSERIES"),
        ("纪录片", "DOCUMENTARIES"),
        ("国产剧", "CHINESE DRAMAS"),
        ("欧美剧", "WESTERN SERIES"),
        ("亚洲剧", "ASIAN DRAMAS"),
        ("日韩剧", "ASIAN DRAMAS"),
        ("猜你喜欢", "RECOMMENDED FOR YOU"),
        ("高分佳作", "TOP RATED"),
        ("高分电影", "TOP RATED MOVIES"),
        ("高分剧集", "TOP RATED SERIES"),
        ("最近新增", "RECENTLY ADDED"),
        ("杜比视界", "DOLBY VISION"),
        ("演唱会", "CONCERTS"),
        ("电视剧", "TV SERIES"),
        ("动画片", "ANIME"),
        ("动漫", "ANIME"),
        ("番剧", "ANIME"),
        ("儿童", "KIDS & FAMILY"),
        ("少儿", "KIDS & FAMILY"),
        ("综艺", "VARIETY SHOWS"),
        ("日剧", "JAPANESE DRAMAS"),
        ("韩剧", "KOREAN DRAMAS"),
        ("美剧", "WESTERN SERIES"),
        ("英剧", "WESTERN SERIES"),
        ("电影", "MOVIES"),
        ("剧集", "TV SERIES"),
    ];
    for &(needle, subtitle) in KEYWORDS {
        if name.contains(needle) {
            return Some(subtitle);
        }
    }
    None
}

fn normalize_optional_text(
    value: Option<String>,
    max_len: usize,
    allow_empty: bool,
) -> Option<String> {
    let raw = value?;
    let trimmed = raw.trim();
    if trimmed.is_empty() && !allow_empty {
        return None;
    }
    Some(truncate_chars(trimmed, max_len))
}

fn valid_non_empty_font_id(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().count() > MAX_CUSTOM_FONT_FILENAME_LEN + 8 {
        return None;
    }
    if let Some(custom_result) = parse_custom_font_id(trimmed) {
        let clean_name = custom_result.ok()?;
        return Some(format!("{CUSTOM_FONT_PREFIX}{clean_name}"));
    }
    if trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
    {
        Some(trimmed.to_ascii_lowercase())
    } else {
        None
    }
}

fn normalize_optional_font_id(value: Option<String>) -> Option<String> {
    value.as_deref().and_then(valid_non_empty_font_id)
}

fn normalize_font_id(raw: &str, fallback: &str) -> String {
    valid_non_empty_font_id(raw).unwrap_or_else(|| fallback.to_string())
}

fn normalize_item_ids(ids: Vec<i64>) -> Vec<i64> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for id in ids {
        if id > 0 && seen.insert(id) {
            out.push(id);
            if out.len() >= MAX_ITEM_OVERRIDE_IDS {
                break;
            }
        }
    }
    out
}

fn truncate_chars(value: &str, max_chars: usize) -> String {
    value.chars().take(max_chars).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_serde_round_trip() {
        let cfg = CoverGeneratorConfig::default();
        assert_eq!(cfg.default_template, CoverTemplate::DiagonalCollage);
        assert_eq!(cfg.default_font, "smiley-sans");
        assert_eq!(cfg.default_english_font, "montserrat");
        assert_eq!(cfg.default_selection_mode, CoverSelectionMode::TopRated);
        assert_eq!(cfg.default_color_mode, CoverColorMode::AutoPalette);
        assert_eq!(cfg.default_bg_color, "#182235");
        assert_eq!(cfg.default_output_format, CoverImageFormat::Jpeg);
        assert!(cfg.respect_manual_covers);
        assert!(cfg.excluded_target_keys.is_empty());
        assert!(cfg.targets.is_empty());

        let mut custom = cfg.clone();
        custom.default_template = CoverTemplate::LayeredFan;
        custom.default_output_format = CoverImageFormat::Webp;
        custom.excluded_target_keys.push("library:9".to_string());
        custom.targets.insert(
            "collection:42".to_string(),
            CoverTargetConfig {
                template: Some(CoverTemplate::HeroBackdrop),
                aspect_ratio: Some(CoverAspectRatio::Portrait2x3),
                title: Some("星际穿越合集".to_string()),
                subtitle: Some("INTERSTELLAR".to_string()),
                font: Some("noto-serif".to_string()),
                english_font: Some("montserrat".to_string()),
                font_scale: Some(CoverFontScale::Large),
                selection_mode: Some(CoverSelectionMode::RecentlyAdded),
                color_mode: Some(CoverColorMode::Custom),
                bg_color: Some("#2A1B3D".to_string()),
                pinned_item_ids: vec![101, 102],
                excluded_item_ids: vec![201],
                last_generated_tag: Some("abc123".to_string()),
                last_generated_at: Some("2026-12-25T08:00:00Z".to_string()),
                excluded: false,
            },
        );

        let json = serde_json::to_value(&custom).unwrap();
        assert_eq!(json["DefaultTemplate"], "layered_fan");
        assert_eq!(json["DefaultOutputFormat"], "webp");
        assert_eq!(json["RespectManualCovers"], true);
        assert_eq!(
            json["Targets"]["collection:42"]["Template"],
            "hero_backdrop"
        );
        assert_eq!(
            json["Targets"]["collection:42"]["AspectRatio"],
            "portrait_2x3"
        );
        assert_eq!(
            json["Targets"]["collection:42"]["SelectionMode"],
            "recently_added"
        );
        assert_eq!(json["Targets"]["collection:42"]["ColorMode"], "custom");

        let parsed: CoverGeneratorConfig = serde_json::from_value(json).unwrap();
        assert_eq!(parsed, custom);

        // Partial JSON falls back cleanly to defaults.
        let sparse: CoverGeneratorConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(sparse, CoverGeneratorConfig::default());
    }

    #[test]
    fn hex_color_validation_and_normalization() {
        assert!(is_valid_hex_color("#182235"));
        assert!(is_valid_hex_color("#abcdef"));
        assert!(is_valid_hex_color("#ABCDEF"));
        assert!(!is_valid_hex_color("182235"));
        assert!(!is_valid_hex_color("#123"));
        assert!(!is_valid_hex_color("#1234567"));
        assert!(!is_valid_hex_color("#12345G"));
        assert!(!is_valid_hex_color(""));

        assert_eq!(
            normalize_hex_color("  #a1b2c3 "),
            Some("#A1B2C3".to_string())
        );
        assert_eq!(normalize_hex_color("not-a-color"), None);
    }

    #[test]
    fn custom_font_filename_rejects_traversal_and_invalid_extensions() {
        assert_eq!(
            sanitize_custom_font_filename("MyFont-Bold.ttf").unwrap(),
            "MyFont-Bold.ttf"
        );
        assert_eq!(
            sanitize_custom_font_filename("思源黑体.OTF").unwrap(),
            "思源黑体.OTF"
        );
        assert_eq!(
            sanitize_custom_font_filename("NotoCJK.ttc").unwrap(),
            "NotoCJK.ttc"
        );

        for invalid in [
            "",
            "   ",
            "../evil.ttf",
            "sub/font.ttf",
            "sub\\font.ttf",
            "a..b.ttf",
            ".hidden.ttf",
            ".ttf",
            "font\0.ttf",
            "font\n.ttf",
            " leading.ttf",
            "trailing.ttf ",
            "font.woff2",
            "font.exe",
            "noextension",
        ] {
            assert!(
                sanitize_custom_font_filename(invalid).is_err(),
                "expected invalid font filename to be rejected: {invalid:?}"
            );
        }

        let too_long = format!("{}.ttf", "a".repeat(MAX_CUSTOM_FONT_FILENAME_LEN));
        assert!(sanitize_custom_font_filename(&too_long).is_err());

        let exact_limit = format!("{}.ttf", "a".repeat(MAX_CUSTOM_FONT_FILENAME_LEN - 4));
        assert!(sanitize_custom_font_filename(&exact_limit).is_ok());
    }

    #[test]
    fn target_key_format_and_parse() {
        assert_eq!(
            format_cover_target_key(CoverTargetKind::Library, 12),
            "library:12"
        );
        assert_eq!(
            format_cover_target_key(CoverTargetKind::Collection, 99),
            "collection:99"
        );
        assert_eq!(
            parse_cover_target_key("library:12"),
            Some((CoverTargetKind::Library, 12))
        );
        assert_eq!(
            parse_cover_target_key("collection:99"),
            Some((CoverTargetKind::Collection, 99))
        );
        for invalid in [
            "",
            "library:0",
            "library:-1",
            "library:abc",
            "library:12:extra",
            "playlist:5",
            "library: 5",
        ] {
            assert_eq!(parse_cover_target_key(invalid), None, "key={invalid:?}");
        }
    }

    #[test]
    fn english_subtitle_mapping_covers_chinese_and_fallbacks() {
        let cases = [
            ("华语电影", "CHINESE MOVIES"),
            ("外语电影", "WORLD CINEMA"),
            ("动画电影", "ANIMATED FILMS"),
            ("纪录电影", "DOCUMENTARIES"),
            ("纪录剧集", "DOCUSERIES"),
            ("国产剧", "CHINESE DRAMAS"),
            ("欧美剧", "WESTERN SERIES"),
            ("亚洲剧", "ASIAN DRAMAS"),
            ("动漫", "ANIME"),
            ("儿童", "KIDS & FAMILY"),
            ("综艺", "VARIETY SHOWS"),
            ("演唱会", "CONCERTS"),
            ("电影", "MOVIES"),
            ("剧集", "TV SERIES"),
            ("电视剧", "TV SERIES"),
            ("猜你喜欢", "RECOMMENDED FOR YOU"),
            ("高分佳作", "TOP RATED"),
            ("最近新增", "RECENTLY ADDED"),
            ("IMDb Top 250", "IMDB TOP 250"),
            ("4K 华语电影", "CHINESE MOVIES"),
            ("Sci-Fi Classics", "SCI-FI CLASSICS"),
            ("神秘片单", "MEDIA LIBRARY"),
            ("诺兰合集", "COLLECTION"),
        ];
        for (input, expected) in cases {
            assert_eq!(default_english_subtitle(input), expected, "input={input:?}");
        }
        assert_eq!(
            default_english_subtitle_for_kind("神秘片单", CoverTargetKind::Collection),
            "COLLECTION"
        );
    }

    #[test]
    fn resolve_target_applies_overrides_and_normalizes() {
        let mut cfg = CoverGeneratorConfig {
            default_template: CoverTemplate::GridCollage,
            default_bg_color: "bad-hex".to_string(),
            excluded_target_keys: vec![
                "library:7".to_string(),
                "library:7".to_string(),
                "invalid:1".to_string(),
            ],
            ..CoverGeneratorConfig::default()
        };
        cfg.targets.insert(
            "library:3".to_string(),
            CoverTargetConfig {
                bg_color: Some("#0f1e2d".to_string()),
                pinned_item_ids: vec![5, 5, -1, 8],
                excluded_item_ids: vec![8, 9, 9],
                ..CoverTargetConfig::default()
            },
        );
        let normalized = cfg.normalized();
        assert_eq!(normalized.default_bg_color, DEFAULT_COVER_BG_COLOR);
        assert_eq!(normalized.excluded_target_keys, vec!["library:7"]);

        let resolved = normalized.resolve_target(CoverTargetKind::Library, 3, "华语电影");
        assert_eq!(resolved.template, CoverTemplate::GridCollage);
        assert_eq!(resolved.aspect_ratio, CoverAspectRatio::Landscape16x9);
        assert_eq!(resolved.title, "华语电影");
        assert_eq!(resolved.subtitle, "CHINESE MOVIES");
        assert_eq!(resolved.bg_color, "#0F1E2D");
        assert_eq!(resolved.pinned_item_ids, vec![5, 8]);
        assert_eq!(resolved.excluded_item_ids, vec![9]);
        assert!(!resolved.excluded);

        let excluded_lib = normalized.resolve_target(CoverTargetKind::Library, 7, "动漫");
        assert!(excluded_lib.excluded);

        let collection = normalized.resolve_target(CoverTargetKind::Collection, 2, "指环王");
        assert_eq!(collection.aspect_ratio, CoverAspectRatio::Portrait2x3);
        assert_eq!(collection.subtitle, "COLLECTION");
    }
}
