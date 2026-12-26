//! Bundled, custom, and system fallback font management for cover rendering.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

use emby_core::cover_generator::{
    CUSTOM_FONT_PREFIX, parse_custom_font_id, sanitize_custom_font_filename,
};
use serde::{Deserialize, Serialize};
use tiny_skia::{Path as SkiaPath, PathBuilder};
use tracing::warn;
use ttf_parser::{Face, GlyphId, OutlineBuilder};

/// Environment variable pointing to bundled open-source cover fonts.
pub const LINLANG_FONTS_DIR_ENV: &str = "LINLANG_FONTS_DIR";

/// Maximum allowed uploaded or loaded font file size (25 MiB).
pub const MAX_FONT_FILE_BYTES: usize = 25 * 1024 * 1024;

/// Evict cached raw font file bytes after 60 seconds of inactivity so idle
/// server processes retain zero font file buffers in RAM.
const FONT_CACHE_IDLE_TTL: Duration = Duration::from_secs(60);

/// Minimum sleep granularity for the active background font cache sweeper.
const FONT_SWEEPER_MIN_SLEEP: Duration = Duration::from_millis(250);

/// Cap concurrent raw font file buffers retained during rapid preview switching.
const MAX_CACHED_FONTS: usize = 4;

/// Zero-copy reference-counted raw TrueType/OpenType font bytes.
pub type CoverFontBytes = Arc<[u8]>;

#[derive(Debug, Clone, Copy)]
struct BuiltinFontSpec {
    id: &'static str,
    name: &'static str,
    file_name: &'static str,
    supports_cjk: bool,
}

const BUNDLED_FONT_SPECS: &[BuiltinFontSpec] = &[
    BuiltinFontSpec {
        id: "smiley-sans",
        name: "得意黑 · Smiley Sans",
        file_name: "SmileySans-Oblique.ttf",
        supports_cjk: true,
    },
    BuiltinFontSpec {
        id: "noto-sans-black",
        name: "思源黑体极粗 · Noto Sans SC Black",
        file_name: "NotoSansCJKsc-Black.otf",
        supports_cjk: true,
    },
    BuiltinFontSpec {
        id: "wdxl-lubrifont",
        name: "滑油海报体 · WD-XL Lubrifont",
        file_name: "WD-XLLubrifontSC-Regular.otf",
        supports_cjk: true,
    },
    BuiltinFontSpec {
        id: "zcool-xiaowei",
        name: "站酷小薇体 · ZCOOL XiaoWei",
        file_name: "ZCOOLXiaoWei-Regular.ttf",
        supports_cjk: true,
    },
    BuiltinFontSpec {
        id: "zcool-kuaile",
        name: "站酷快乐体 · ZCOOL KuaiLe",
        file_name: "ZCOOLKuaiLe-Regular.ttf",
        supports_cjk: true,
    },
    BuiltinFontSpec {
        id: "lxgw-wenkai",
        name: "霞鹜文楷粗体 · LXGW WenKai Bold",
        file_name: "LXGWWenKai-Bold.ttf",
        supports_cjk: true,
    },
    BuiltinFontSpec {
        id: "noto-serif",
        name: "思源宋体粗体 · Noto Serif SC Bold",
        file_name: "NotoSerifCJKsc-Bold.otf",
        supports_cjk: true,
    },
    BuiltinFontSpec {
        id: "montserrat",
        name: "Montserrat Bold（现代几何大写）",
        file_name: "Montserrat-Bold.ttf",
        supports_cjk: false,
    },
    BuiltinFontSpec {
        id: "bebas-neue",
        name: "Bebas Neue（高挑大片标题）",
        file_name: "BebasNeue-Regular.ttf",
        supports_cjk: false,
    },
    BuiltinFontSpec {
        id: "montserrat-black-italic",
        name: "Montserrat Black Italic（极粗动感斜体）",
        file_name: "Montserrat-BlackItalic.ttf",
        supports_cjk: false,
    },
    BuiltinFontSpec {
        id: "cinzel-decorative",
        name: "Cinzel Decorative Bold（古典史诗衬线）",
        file_name: "CinzelDecorative-Bold.ttf",
        supports_cjk: false,
    },
];

const SYSTEM_CJK_FALLBACKS: &[&str] = &[
    "/usr/share/fonts/opentype/noto/NotoSansCJK-Bold.ttc",
    "/usr/share/fonts/noto-cjk/NotoSansCJK-Bold.ttc",
    "/usr/share/fonts/truetype/noto/NotoSansCJK-Bold.ttc",
    "/usr/share/fonts/opentype/noto/NotoSerifCJK-Bold.ttc",
    "/usr/share/fonts/truetype/wqy/wqy-zenhei.ttc",
    "/usr/share/fonts/truetype/wqy/wqy-microhei.ttc",
    "/usr/share/fonts/truetype/droid/DroidSansFallbackFull.ttf",
    "/usr/share/fonts/truetype/ukai/ukai.ttc",
    "/usr/share/fonts/truetype/uming/uming.ttc",
];

const SYSTEM_LATIN_FALLBACKS: &[&str] = &[
    "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
    "/usr/share/fonts/truetype/liberation/LiberationSans-Bold.ttf",
    "/usr/share/fonts/truetype/noto/NotoSans-Bold.ttf",
    "/usr/share/fonts/truetype/freefont/FreeSansBold.ttf",
    "/usr/share/fonts/opentype/urw-base35/NimbusSans-Bold.otf",
    "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
];

/// Public metadata for an available or built-in cover font.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct CoverFontInfo {
    pub id: String,
    pub name: String,
    pub file_name: String,
    pub builtin: bool,
    pub supports_cjk: bool,
    pub available: bool,
}

/// Ordered raw font byte fallback stacks loaded for a cover render pass.
#[derive(Default, Clone)]
pub struct LoadedCoverFonts {
    pub title_chain: Vec<CoverFontBytes>,
    pub subtitle_chain: Vec<CoverFontBytes>,
}

/// Borrowed zero-copy stack of parsed `ttf_parser::Face` views over [`CoverFontBytes`].
pub(crate) struct FontFaceStack<'a> {
    faces: Vec<Face<'a>>,
}

/// Resolved glyph ownership within a [`FontFaceStack`].
#[derive(Clone, Copy)]
pub(crate) struct ResolvedGlyph<'s, 'a> {
    pub font_index: usize,
    pub face: &'s Face<'a>,
    pub glyph_id: Option<GlyphId>,
}

impl<'a> FontFaceStack<'a> {
    /// Parse zero-copy OpenType/TrueType table headers for each font in `chain`.
    pub(crate) fn parse(chain: &'a [CoverFontBytes]) -> Self {
        let faces = chain
            .iter()
            .filter_map(|bytes| Face::parse(bytes, 0).ok())
            .collect();
        Self { faces }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.faces.is_empty()
    }

    pub(crate) fn primary_line_metrics(&self, px_size: f32) -> (f32, f32) {
        if let Some(first) = self.faces.first() {
            scaled_line_metrics(first, px_size)
        } else {
            (px_size * 0.82, -px_size * 0.18)
        }
    }

    /// Select the first font in the fallback stack that owns a non-zero `GlyphId`
    /// for `ch`, or fall back cleanly to the primary face with `glyph_id: None`
    /// for missing glyphs or unmapped whitespace.
    pub(crate) fn resolve_glyph<'s>(&'s self, ch: char) -> Option<ResolvedGlyph<'s, 'a>> {
        let first = self.faces.first()?;
        for (font_index, face) in self.faces.iter().enumerate() {
            if let Some(gid) = face.glyph_index(ch)
                && gid.0 != 0
            {
                return Some(ResolvedGlyph {
                    font_index,
                    face,
                    glyph_id: Some(gid),
                });
            }
        }
        Some(ResolvedGlyph {
            font_index: 0,
            face: first,
            glyph_id: None,
        })
    }
}

/// Compute the font-unit-to-pixel scale factor for `px_size`.
#[inline]
pub(crate) fn face_scale(face: &Face<'_>, px_size: f32) -> f32 {
    px_size / f32::from(face.units_per_em().max(1))
}

/// Compute scaled `(ascender, descender)` in pixels for `px_size`.
pub(crate) fn scaled_line_metrics(face: &Face<'_>, px_size: f32) -> (f32, f32) {
    let scale = face_scale(face, px_size);
    let ascender = f32::from(face.ascender()) * scale;
    let descender = f32::from(face.descender()) * scale;
    if ascender > 0.0 {
        let normalized_descender = if descender > 0.0 {
            -descender
        } else {
            descender
        };
        (ascender, normalized_descender)
    } else {
        (px_size * 0.82, -px_size * 0.18)
    }
}

/// Compute scaled horizontal advance width for `glyph_id`, falling back to
/// `0.5 * px_size` for narrow whitespace or `px_size` for full-width/CJK characters.
pub(crate) fn glyph_advance_width(
    face: &Face<'_>,
    glyph_id: Option<GlyphId>,
    ch: char,
    px_size: f32,
) -> f32 {
    let scale = face_scale(face, px_size);
    if let Some(gid) = glyph_id
        && let Some(adv) = face.glyph_hor_advance(gid)
    {
        let scaled = f32::from(adv) * scale;
        if scaled > 0.0 || !ch.is_whitespace() {
            return scaled;
        }
    }
    default_char_advance(ch, px_size)
}

fn default_char_advance(ch: char, px_size: f32) -> f32 {
    if is_fullwidth_or_cjk(ch) {
        px_size
    } else if ch.is_whitespace() {
        px_size * 0.5
    } else {
        px_size * 0.55
    }
}

fn is_fullwidth_or_cjk(ch: char) -> bool {
    matches!(
        ch,
        '\u{2E80}'..='\u{9FFF}'
            | '\u{AC00}'..='\u{D7AF}'
            | '\u{F900}'..='\u{FAFF}'
            | '\u{FE30}'..='\u{FE4F}'
            | '\u{FF01}'..='\u{FF60}'
            | '\u{FFE0}'..='\u{FFE6}'
            | '\u{20000}'..='\u{323AF}'
    )
}

/// Sum horizontal non-cross-stream kerning adjustments between consecutive glyphs
/// belonging to the same font face.
pub(crate) fn glyph_pair_kerning(
    face: &Face<'_>,
    prev_id: GlyphId,
    curr_id: GlyphId,
    px_size: f32,
) -> f32 {
    let Some(kern_table) = face.tables().kern else {
        return 0.0;
    };
    let scale = face_scale(face, px_size);
    let mut total_units = 0i32;
    for subtable in kern_table.subtables {
        if subtable.horizontal
            && !subtable.has_cross_stream
            && !subtable.variable
            && let Some(kern_units) = subtable.glyphs_kerning(prev_id, curr_id)
        {
            total_units += i32::from(kern_units);
        }
    }
    total_units as f32 * scale
}

/// Adapter translating font design-unit outlines (+Y up) directly into a
/// `tiny_skia::PathBuilder` in canvas coordinates (+Y down from `baseline_y`).
pub(crate) struct OutlineSink<'a> {
    builder: &'a mut PathBuilder,
    pen_x: f32,
    baseline_y: f32,
    scale: f32,
}

impl<'a> OutlineSink<'a> {
    pub(crate) fn new(
        builder: &'a mut PathBuilder,
        pen_x: f32,
        baseline_y: f32,
        scale: f32,
    ) -> Self {
        Self {
            builder,
            pen_x,
            baseline_y,
            scale,
        }
    }

    #[inline]
    fn tx(&self, x: f32) -> f32 {
        self.pen_x + x * self.scale
    }

    #[inline]
    fn ty(&self, y: f32) -> f32 {
        self.baseline_y - y * self.scale
    }
}

impl OutlineBuilder for OutlineSink<'_> {
    fn move_to(&mut self, x: f32, y: f32) {
        self.builder.move_to(self.tx(x), self.ty(y));
    }

    fn line_to(&mut self, x: f32, y: f32) {
        self.builder.line_to(self.tx(x), self.ty(y));
    }

    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        self.builder
            .quad_to(self.tx(x1), self.ty(y1), self.tx(x), self.ty(y));
    }

    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        self.builder.cubic_to(
            self.tx(x1),
            self.ty(y1),
            self.tx(x2),
            self.ty(y2),
            self.tx(x),
            self.ty(y),
        );
    }

    fn close(&mut self) {
        self.builder.close();
    }
}

/// Extract a single glyph's vector outline positioned at `(pen_x, baseline_y)`.
/// Returns `None` cleanly for whitespace or contour-less glyphs.
pub(crate) fn outline_glyph_path(
    face: &Face<'_>,
    glyph_id: GlyphId,
    pen_x: f32,
    baseline_y: f32,
    px_size: f32,
) -> Option<SkiaPath> {
    let scale = face_scale(face, px_size);
    if scale <= 0.0 || !scale.is_finite() {
        return None;
    }
    let mut pb = PathBuilder::new();
    let mut sink = OutlineSink::new(&mut pb, pen_x, baseline_y, scale);
    let _bbox = face.outline_glyph(glyph_id, &mut sink)?;
    pb.finish()
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct FontCacheKey {
    path: PathBuf,
    len: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    dev_ino: (u64, u64),
}

struct CachedFontEntry {
    bytes: CoverFontBytes,
    last_used: Instant,
}

static FONT_CACHE: OnceLock<Mutex<HashMap<FontCacheKey, CachedFontEntry>>> = OnceLock::new();
static FONT_SWEEPER_RUNNING: AtomicBool = AtomicBool::new(false);
static SYSTEM_CJK_FALLBACK_PATH: OnceLock<Option<PathBuf>> = OnceLock::new();
static SYSTEM_LATIN_FALLBACK_PATH: OnceLock<Option<PathBuf>> = OnceLock::new();

fn font_cache() -> &'static Mutex<HashMap<FontCacheKey, CachedFontEntry>> {
    FONT_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn evict_expired_entries_with_ttl(
    map: &mut HashMap<FontCacheKey, CachedFontEntry>,
    now: Instant,
    idle_ttl: Duration,
) {
    map.retain(|_, entry| now.saturating_duration_since(entry.last_used) < idle_ttl);
}

fn evict_expired_entries(map: &mut HashMap<FontCacheKey, CachedFontEntry>, now: Instant) {
    evict_expired_entries_with_ttl(map, now, FONT_CACHE_IDLE_TTL);
}

fn ensure_font_cache_sweeper_for(
    cache: &'static Mutex<HashMap<FontCacheKey, CachedFontEntry>>,
    running: &'static AtomicBool,
    idle_ttl: Duration,
    min_sleep: Duration,
) {
    if running
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    let spawn_result = std::thread::Builder::new()
        .name("linlang-font-cache-evict".into())
        .spawn(move || run_font_cache_sweeper_loop(cache, running, idle_ttl, min_sleep));
    if let Err(error) = spawn_result {
        running.store(false, Ordering::Release);
        warn!(%error, "Failed to spawn cover font cache eviction thread");
    }
}

fn run_font_cache_sweeper_loop(
    cache: &Mutex<HashMap<FontCacheKey, CachedFontEntry>>,
    running: &AtomicBool,
    idle_ttl: Duration,
    min_sleep: Duration,
) {
    loop {
        let next_wait = {
            let now = Instant::now();
            let mut guard = cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            evict_expired_entries_with_ttl(&mut guard, now, idle_ttl);
            if guard.is_empty() {
                running.store(false, Ordering::Release);
                break;
            }
            guard
                .values()
                .map(|entry| {
                    idle_ttl.saturating_sub(now.saturating_duration_since(entry.last_used))
                })
                .min()
                .unwrap_or(min_sleep)
        };
        // runtime-guard: allow-blocking(dedicated-font-cache-eviction-thread)
        std::thread::sleep(next_wait.max(min_sleep));
    }
}

/// Sweep any cached raw font buffers that have been idle for at least
/// [`FONT_CACHE_IDLE_TTL`] (60 seconds) as of `now`.
#[cfg(test)]
pub(crate) fn evict_expired_cached_fonts(now: Instant) {
    let mut guard = font_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    evict_expired_entries(&mut guard, now);
}

/// Evict any cached font entries associated with `path` (e.g. after overwriting
/// or deleting a custom font file).
pub fn evict_cached_font(path: &Path) {
    let mut guard = font_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    evict_expired_entries(&mut guard, Instant::now());
    guard.retain(|key, _| key.path != path);
}

/// Ordered search paths checked for built-in open-source fonts.
pub fn builtin_font_search_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::with_capacity(3);
    if let Ok(env_dir) = std::env::var(LINLANG_FONTS_DIR_ENV) {
        let trimmed = env_dir.trim();
        if !trimmed.is_empty() {
            dirs.push(PathBuf::from(trimmed));
        }
    }
    dirs.push(PathBuf::from("/app/fonts"));
    dirs.push(PathBuf::from("./assets/fonts"));
    dirs
}

/// Locate a bundled font file across configured font directories.
pub fn resolve_builtin_font_path(file_name: &str) -> Option<PathBuf> {
    for dir in builtin_font_search_dirs() {
        let candidate = dir.join(file_name);
        // runtime-guard: allow-blocking(spawn_blocking-cover-fonts)
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Locate a validated custom uploaded font file under `{data_dir}/fonts/`.
pub fn resolve_custom_font_path(data_dir: &Path, file_name: &str) -> Option<PathBuf> {
    if data_dir.as_os_str().is_empty() {
        return None;
    }
    let clean = sanitize_custom_font_filename(file_name).ok()?;
    let candidate = data_dir.join("fonts").join(clean);
    // runtime-guard: allow-blocking(spawn_blocking-cover-fonts)
    candidate.is_file().then_some(candidate)
}

/// List all built-in fonts (with live availability status) plus any valid custom
/// fonts stored under `{data_dir}/fonts/`.
pub fn list_available_fonts(data_dir: &Path) -> Vec<CoverFontInfo> {
    let mut fonts: Vec<CoverFontInfo> = BUNDLED_FONT_SPECS
        .iter()
        .map(|spec| CoverFontInfo {
            id: spec.id.to_string(),
            name: spec.name.to_string(),
            file_name: spec.file_name.to_string(),
            builtin: true,
            supports_cjk: spec.supports_cjk,
            available: resolve_builtin_font_path(spec.file_name).is_some(),
        })
        .collect();

    if data_dir.as_os_str().is_empty() {
        return fonts;
    }

    let custom_dir = data_dir.join("fonts");
    // runtime-guard: allow-blocking(spawn_blocking-cover-fonts)
    let Ok(entries) = std::fs::read_dir(&custom_dir) else {
        return fonts;
    };

    let mut custom_files: Vec<String> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let path = entry.path();
            // runtime-guard: allow-blocking(spawn_blocking-cover-fonts)
            if !path.is_file() {
                return None;
            }
            let raw_name = entry.file_name().to_str()?.to_string();
            sanitize_custom_font_filename(&raw_name).ok()
        })
        .collect();
    custom_files.sort();

    for file_name in custom_files {
        let display_name = Path::new(&file_name)
            .file_stem()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(&file_name)
            .to_string();
        fonts.push(CoverFontInfo {
            id: format!("{CUSTOM_FONT_PREFIX}{file_name}"),
            name: display_name,
            file_name,
            builtin: false,
            supports_cjk: true,
            available: true,
        });
    }

    fonts
}

/// Validate uploaded font bytes using zero-copy `ttf_parser::Face::parse`
/// before persisting to `{data_dir}/fonts/`.
pub fn validate_font_bytes(bytes: &[u8]) -> Result<(), String> {
    if bytes.is_empty() {
        return Err("Font file is empty".to_string());
    }
    if bytes.len() > MAX_FONT_FILE_BYTES {
        return Err(format!(
            "Font file exceeds the {} MiB limit",
            MAX_FONT_FILE_BYTES / 1024 / 1024
        ));
    }
    let face = Face::parse(bytes, 0).map_err(|err| format!("Invalid font file: {err}"))?;
    if face.number_of_glyphs() == 0 || face.units_per_em() == 0 {
        return Err("Font file has invalid glyph or EM metrics".to_string());
    }
    if !face_has_unicode_cmap(&face) {
        return Err("Font file contains no character mappings".to_string());
    }
    Ok(())
}

fn face_has_unicode_cmap(face: &Face<'_>) -> bool {
    let Some(cmap) = face.tables().cmap else {
        return false;
    };
    for subtable in cmap.subtables {
        if subtable.is_unicode() {
            return true;
        }
    }
    false
}

/// Load ordered title and subtitle font fallback chains. Never panics even if
/// bundled fonts are absent; gracefully degrades to system fonts or an empty chain.
pub fn load_cover_fonts(
    title_font_id: &str,
    subtitle_font_id: &str,
    data_dir: &Path,
) -> LoadedCoverFonts {
    load_cover_fonts_for_text(title_font_id, subtitle_font_id, data_dir, "", "")
}

/// Load title and subtitle font chains, lazily resolving CJK/Latin backup fonts
/// only when the primary fonts are missing or lack glyphs for `title_text`/`subtitle_text`.
pub fn load_cover_fonts_for_text(
    title_font_id: &str,
    subtitle_font_id: &str,
    data_dir: &Path,
    title_text: &str,
    subtitle_text: &str,
) -> LoadedCoverFonts {
    let primary = load_font_by_id(title_font_id, data_dir);
    let english = load_font_by_id(subtitle_font_id, data_dir);

    let mut title_chain = Vec::new();
    push_unique_font(&mut title_chain, primary.clone());
    push_unique_font(&mut title_chain, english.clone());

    let mut subtitle_chain = Vec::new();
    push_unique_font(&mut subtitle_chain, english);
    push_unique_font(&mut subtitle_chain, primary);

    let need_title_fallback =
        title_chain.is_empty() || chain_missing_any_glyph(&title_chain, title_text);
    let need_subtitle_fallback =
        subtitle_chain.is_empty() || chain_missing_any_glyph(&subtitle_chain, subtitle_text);

    if need_title_fallback || need_subtitle_fallback {
        append_fallback_fonts(
            &mut title_chain,
            &mut subtitle_chain,
            title_font_id,
            subtitle_font_id,
            title_text,
            subtitle_text,
            need_subtitle_fallback,
        );
    }

    LoadedCoverFonts {
        title_chain,
        subtitle_chain,
    }
}

fn append_fallback_fonts(
    title_chain: &mut Vec<CoverFontBytes>,
    subtitle_chain: &mut Vec<CoverFontBytes>,
    title_font_id: &str,
    subtitle_font_id: &str,
    title_text: &str,
    subtitle_text: &str,
    need_subtitle_fallback: bool,
) {
    if need_subtitle_fallback {
        let builtin_latin_backup = BUNDLED_FONT_SPECS
            .iter()
            .filter(|spec| !spec.supports_cjk && !spec.id.eq_ignore_ascii_case(subtitle_font_id))
            .find_map(|spec| {
                resolve_builtin_font_path(spec.file_name).and_then(|p| load_cached_font(&p))
            });
        push_unique_font(subtitle_chain, builtin_latin_backup);
    }

    let still_missing_title =
        title_chain.is_empty() || chain_missing_any_glyph(title_chain, title_text);
    let still_missing_subtitle =
        subtitle_chain.is_empty() || chain_missing_any_glyph(subtitle_chain, subtitle_text);

    if still_missing_title || still_missing_subtitle {
        let builtin_cjk_backup = BUNDLED_FONT_SPECS
            .iter()
            .filter(|spec| spec.supports_cjk && !spec.id.eq_ignore_ascii_case(title_font_id))
            .find_map(|spec| {
                resolve_builtin_font_path(spec.file_name).and_then(|p| load_cached_font(&p))
            });
        if still_missing_title {
            push_unique_font(title_chain, builtin_cjk_backup.clone());
        }
        if still_missing_subtitle {
            push_unique_font(subtitle_chain, builtin_cjk_backup);
        }
    }

    let still_missing_title =
        title_chain.is_empty() || chain_missing_any_glyph(title_chain, title_text);
    let still_missing_subtitle =
        subtitle_chain.is_empty() || chain_missing_any_glyph(subtitle_chain, subtitle_text);

    if still_missing_title || still_missing_subtitle {
        let system_cjk = load_cached_system_cjk();
        let system_latin = load_cached_system_latin();
        if still_missing_title {
            push_unique_font(title_chain, system_cjk.clone());
            push_unique_font(title_chain, system_latin.clone());
        }
        if still_missing_subtitle {
            push_unique_font(subtitle_chain, system_latin);
            push_unique_font(subtitle_chain, system_cjk);
        }
    }
}

fn chain_missing_any_glyph(chain: &[CoverFontBytes], text: &str) -> bool {
    if text.chars().all(char::is_whitespace) {
        return false;
    }
    let faces: Vec<Face<'_>> = chain
        .iter()
        .filter_map(|bytes| Face::parse(bytes, 0).ok())
        .collect();
    if faces.is_empty() {
        return true;
    }
    text.chars()
        .filter(|ch| !ch.is_whitespace())
        .any(|ch| !faces.iter().any(|face| face_has_glyph(face, ch)))
}

#[inline]
fn face_has_glyph(face: &Face<'_>, ch: char) -> bool {
    face.glyph_index(ch).is_some_and(|gid| gid.0 != 0)
}

fn load_cached_system_cjk() -> Option<CoverFontBytes> {
    let path = SYSTEM_CJK_FALLBACK_PATH
        .get_or_init(|| find_first_existing_path(SYSTEM_CJK_FALLBACKS))
        .as_deref()?;
    load_cached_font(path)
}

fn load_cached_system_latin() -> Option<CoverFontBytes> {
    let path = SYSTEM_LATIN_FALLBACK_PATH
        .get_or_init(|| {
            find_first_existing_path(SYSTEM_LATIN_FALLBACKS)
                .or_else(|| find_any_system_font_path(Path::new("/usr/share/fonts"), 3))
        })
        .as_deref()?;
    load_cached_font(path)
}

fn load_font_by_id(font_id: &str, data_dir: &Path) -> Option<CoverFontBytes> {
    let trimmed = font_id.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(custom_res) = parse_custom_font_id(trimmed) {
        let clean_name = custom_res.ok()?;
        let path = resolve_custom_font_path(data_dir, &clean_name)?;
        return load_cached_font(&path);
    }
    let spec = BUNDLED_FONT_SPECS
        .iter()
        .find(|spec| spec.id.eq_ignore_ascii_case(trimmed))?;
    let path = resolve_builtin_font_path(spec.file_name)?;
    load_cached_font(&path)
}

fn find_first_existing_path(candidates: &[&str]) -> Option<PathBuf> {
    for raw in candidates {
        let path = Path::new(raw);
        // runtime-guard: allow-blocking(spawn_blocking-cover-fonts)
        if path.is_file() {
            return Some(path.to_path_buf());
        }
    }
    None
}

fn find_any_system_font_path(root: &Path, max_depth: usize) -> Option<PathBuf> {
    // runtime-guard: allow-blocking(spawn_blocking-cover-fonts)
    if !root.is_dir() {
        return None;
    }
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    let mut visited = 0usize;
    while let Some((dir, depth)) = stack.pop() {
        // runtime-guard: allow-blocking(spawn_blocking-cover-fonts)
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.filter_map(Result::ok) {
            visited += 1;
            if visited > 256 {
                return None;
            }
            let path = entry.path();
            // runtime-guard: allow-blocking(spawn_blocking-cover-fonts)
            if path.is_dir() {
                if depth < max_depth {
                    stack.push((path, depth + 1));
                }
                continue;
            }
            if is_supported_font_extension(&path) {
                return Some(path);
            }
        }
    }
    None
}

fn is_supported_font_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| matches!(ext.to_ascii_lowercase().as_str(), "ttf" | "otf" | "ttc"))
}

fn load_cached_font(path: &Path) -> Option<CoverFontBytes> {
    load_cached_font_in(
        path,
        font_cache(),
        &FONT_SWEEPER_RUNNING,
        FONT_CACHE_IDLE_TTL,
        FONT_SWEEPER_MIN_SLEEP,
    )
}

fn load_cached_font_in(
    path: &Path,
    cache: &'static Mutex<HashMap<FontCacheKey, CachedFontEntry>>,
    sweeper_running: &'static AtomicBool,
    idle_ttl: Duration,
    min_sleep: Duration,
) -> Option<CoverFontBytes> {
    // runtime-guard: allow-blocking(spawn_blocking-cover-fonts)
    let metadata = std::fs::metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() == 0 || metadata.len() > MAX_FONT_FILE_BYTES as u64 {
        return None;
    }
    let key = FontCacheKey {
        path: path.to_path_buf(),
        len: metadata.len(),
        modified: metadata.modified().ok(),
        #[cfg(unix)]
        dev_ino: (metadata.dev(), metadata.ino()),
    };

    {
        let now = Instant::now();
        let mut guard = cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        evict_expired_entries_with_ttl(&mut guard, now, idle_ttl);
        if let Some(cached) = guard.get_mut(&key) {
            cached.last_used = now;
            let bytes = Arc::clone(&cached.bytes);
            drop(guard);
            ensure_font_cache_sweeper_for(cache, sweeper_running, idle_ttl, min_sleep);
            return Some(bytes);
        }
    }

    // runtime-guard: allow-blocking(spawn_blocking-cover-fonts)
    let raw_bytes = std::fs::read(path).ok()?;
    if raw_bytes.is_empty() || raw_bytes.len() > MAX_FONT_FILE_BYTES {
        return None;
    }
    match Face::parse(&raw_bytes, 0) {
        Ok(face) if face.number_of_glyphs() > 0 && face.units_per_em() > 0 => {}
        Ok(_) => {
            warn!(
                path = %path.display(),
                "Rejected cover generator font with zero glyphs or invalid units_per_em"
            );
            return None;
        }
        Err(err) => {
            warn!(path = %path.display(), error = %err, "Failed to parse cover generator font");
            return None;
        }
    }
    let shared: CoverFontBytes = Arc::from(raw_bytes.into_boxed_slice());

    let insert_now = Instant::now();
    let mut guard = cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    evict_expired_entries_with_ttl(&mut guard, insert_now, idle_ttl);
    if let Some(existing) = guard.get_mut(&key) {
        existing.last_used = insert_now;
        let bytes = Arc::clone(&existing.bytes);
        drop(guard);
        ensure_font_cache_sweeper_for(cache, sweeper_running, idle_ttl, min_sleep);
        return Some(bytes);
    }
    // Remove stale entries for the same path before inserting the updated file.
    guard.retain(|existing_key, _| existing_key.path != path);
    while guard.len() >= MAX_CACHED_FONTS {
        let oldest_key = guard
            .iter()
            .min_by_key(|(_, entry)| entry.last_used)
            .map(|(k, _)| k.clone());
        if let Some(oldest_key) = oldest_key {
            guard.remove(&oldest_key);
        } else {
            break;
        }
    }
    guard.insert(
        key,
        CachedFontEntry {
            bytes: Arc::clone(&shared),
            last_used: insert_now,
        },
    );
    drop(guard);
    ensure_font_cache_sweeper_for(cache, sweeper_running, idle_ttl, min_sleep);
    Some(shared)
}

fn push_unique_font(chain: &mut Vec<CoverFontBytes>, candidate: Option<CoverFontBytes>) {
    let Some(font) = candidate else {
        return;
    };
    if !chain.iter().any(|existing| Arc::ptr_eq(existing, &font)) {
        chain.push(font);
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    /// Build a compact, spec-compliant TrueType (`.ttf`) binary in memory with
    /// curved quadratic Bézier arch contours (`move_to`, `line_to`, `quad_to`, `close`),
    /// empty-outline space glyphs for `' '`, Format 12 Unicode `cmap`, and
    /// Format 0 horizontal `kern` pairs.
    pub(crate) fn build_test_ttf_bytes(
        chars: &[(char, u16)],
        kern_pairs: &[(char, char, i16)],
    ) -> Vec<u8> {
        let mut sorted_chars: Vec<(char, u16)> = chars.to_vec();
        sorted_chars.sort_by_key(|&(ch, _)| u32::from(ch));
        sorted_chars.dedup_by_key(|(ch, _)| u32::from(*ch));

        let num_glyphs = u16::try_from(1 + sorted_chars.len()).unwrap();
        let arch = make_curved_arch_glyph();

        let mut glyf = Vec::new();
        let mut loca_offsets = vec![0u32];
        let mut hmtx = Vec::new();

        // Glyph 0: .notdef
        glyf.extend_from_slice(&arch);
        loca_offsets.push(u32::try_from(glyf.len()).unwrap());
        push_u16(&mut hmtx, 600);
        push_i16(&mut hmtx, 60);

        let mut char_to_gid = std::collections::HashMap::new();
        let mut cmap_groups = Vec::with_capacity(sorted_chars.len());
        for (idx, &(ch, adv)) in sorted_chars.iter().enumerate() {
            let gid = u16::try_from(idx + 1).unwrap();
            char_to_gid.insert(ch, gid);
            if ch == ' ' {
                loca_offsets.push(u32::try_from(glyf.len()).unwrap());
                push_u16(&mut hmtx, adv);
                push_i16(&mut hmtx, 0);
            } else {
                glyf.extend_from_slice(&arch);
                loca_offsets.push(u32::try_from(glyf.len()).unwrap());
                push_u16(&mut hmtx, adv);
                push_i16(&mut hmtx, 60);
            }
            let cp = u32::from(ch);
            cmap_groups.push((cp, cp, u32::from(gid)));
        }

        let mut loca = Vec::with_capacity(loca_offsets.len() * 4);
        for off in loca_offsets {
            push_u32(&mut loca, off);
        }

        let head = build_head_table();
        let hhea = build_hhea_table(num_glyphs);
        let maxp = build_maxp_table(num_glyphs);
        let cmap = build_cmap_format12_table(&cmap_groups);
        let kern = build_kern_format0_table(kern_pairs, &char_to_gid);

        let mut tables: Vec<([u8; 4], Vec<u8>)> = vec![
            (*b"cmap", cmap),
            (*b"glyf", glyf),
            (*b"head", head),
            (*b"hhea", hhea),
            (*b"hmtx", hmtx),
            (*b"kern", kern),
            (*b"loca", loca),
            (*b"maxp", maxp),
        ];
        tables.sort_by_key(|(tag, _)| *tag);

        assemble_sfnt(&tables)
    }

    fn make_curved_arch_glyph() -> Vec<u8> {
        let mut out = Vec::new();
        push_i16(&mut out, 1); // numberOfContours
        push_i16(&mut out, 60); // xMin
        push_i16(&mut out, 0); // yMin
        push_i16(&mut out, 540); // xMax
        push_i16(&mut out, 720); // yMax
        push_u16(&mut out, 4); // endPtsOfContours[0] = 4 (5 points)
        push_u16(&mut out, 0); // instructionLength = 0
        // Point 2 is off-curve (0x00) to exercise quadratic Bézier outlining.
        out.extend_from_slice(&[0x01, 0x01, 0x00, 0x01, 0x01]);
        for dx in [60i16, 0, 240, 240, 0] {
            push_i16(&mut out, dx);
        }
        for dy in [0i16, 560, 160, -160, -560] {
            push_i16(&mut out, dy);
        }
        while out.len() % 4 != 0 {
            out.push(0);
        }
        out
    }

    fn build_head_table() -> Vec<u8> {
        let mut head = Vec::with_capacity(54);
        push_u32(&mut head, 0x0001_0000); // version 1.0
        push_u32(&mut head, 0x0001_0000); // fontRevision
        push_u32(&mut head, 0); // checkSumAdjustment
        push_u32(&mut head, 0x5F0F_3CF5); // magicNumber
        push_u16(&mut head, 0x000B); // flags
        push_u16(&mut head, 1000); // unitsPerEm
        head.extend_from_slice(&[0u8; 16]); // created + modified
        push_i16(&mut head, 0); // xMin
        push_i16(&mut head, -200); // yMin
        push_i16(&mut head, 600); // xMax
        push_i16(&mut head, 800); // yMax
        push_u16(&mut head, 0); // macStyle
        push_u16(&mut head, 8); // lowestRecPPEM
        push_i16(&mut head, 2); // fontDirectionHint
        push_i16(&mut head, 1); // indexToLocFormat (long u32)
        push_i16(&mut head, 0); // glyphDataFormat
        head
    }

    fn build_hhea_table(num_glyphs: u16) -> Vec<u8> {
        let mut hhea = Vec::with_capacity(36);
        push_u32(&mut hhea, 0x0001_0000); // version 1.0
        push_i16(&mut hhea, 800); // ascender
        push_i16(&mut hhea, -200); // descender
        push_i16(&mut hhea, 0); // lineGap
        push_u16(&mut hhea, 1000); // advanceWidthMax
        push_i16(&mut hhea, 0); // minLeftSideBearing
        push_i16(&mut hhea, 0); // minRightSideBearing
        push_i16(&mut hhea, 600); // xMaxExtent
        push_i16(&mut hhea, 1); // caretSlopeRise
        push_i16(&mut hhea, 0); // caretSlopeRun
        push_i16(&mut hhea, 0); // caretOffset
        hhea.extend_from_slice(&[0u8; 8]); // reserved
        push_i16(&mut hhea, 0); // metricDataFormat
        push_u16(&mut hhea, num_glyphs); // numberOfHMetrics
        hhea
    }

    fn build_maxp_table(num_glyphs: u16) -> Vec<u8> {
        let mut maxp = Vec::with_capacity(32);
        push_u32(&mut maxp, 0x0001_0000); // version 1.0
        push_u16(&mut maxp, num_glyphs);
        push_u16(&mut maxp, 8); // maxPoints
        push_u16(&mut maxp, 1); // maxContours
        maxp.extend_from_slice(&[0u8; 22]);
        maxp
    }

    fn build_cmap_format12_table(groups: &[(u32, u32, u32)]) -> Vec<u8> {
        let mut cmap = Vec::new();
        push_u16(&mut cmap, 0); // version
        push_u16(&mut cmap, 1); // numTables
        push_u16(&mut cmap, 0); // platformID = Unicode
        push_u16(&mut cmap, 4); // encodingID = Unicode 2.0+ full
        push_u32(&mut cmap, 12); // subtable offset

        push_u16(&mut cmap, 12); // format 12
        push_u16(&mut cmap, 0); // reserved
        push_u32(&mut cmap, u32::try_from(16 + 12 * groups.len()).unwrap());
        push_u32(&mut cmap, 0); // language
        push_u32(&mut cmap, u32::try_from(groups.len()).unwrap());
        for &(start, end, gid) in groups {
            push_u32(&mut cmap, start);
            push_u32(&mut cmap, end);
            push_u32(&mut cmap, gid);
        }
        cmap
    }

    fn build_kern_format0_table(
        kern_pairs: &[(char, char, i16)],
        char_to_gid: &std::collections::HashMap<char, u16>,
    ) -> Vec<u8> {
        let mut resolved: Vec<(u16, u16, i16)> = kern_pairs
            .iter()
            .filter_map(|&(l, r, val)| Some((*char_to_gid.get(&l)?, *char_to_gid.get(&r)?, val)))
            .collect();
        resolved.sort_by_key(|&(l, r, _)| (l, r));
        resolved.dedup_by_key(|(l, r, _)| (*l, *r));

        let n_pairs = u16::try_from(resolved.len()).unwrap();
        let (search_range, entry_selector, range_shift) = if n_pairs == 0 {
            (0u16, 0u16, 0u16)
        } else {
            let pow2 = 1u16 << n_pairs.ilog2();
            let sr = pow2 * 6;
            let es = u16::try_from(n_pairs.ilog2()).unwrap();
            let rs = n_pairs * 6 - sr;
            (sr, es, rs)
        };

        let mut kern = Vec::new();
        push_u16(&mut kern, 0); // table version 0
        push_u16(&mut kern, 1); // nTables = 1
        push_u16(&mut kern, 0); // subtable version 0
        push_u16(&mut kern, 14 + 6 * n_pairs); // subtable byte length
        push_u16(&mut kern, 0x0001); // format 0, horizontal, non-cross-stream
        push_u16(&mut kern, n_pairs);
        push_u16(&mut kern, search_range);
        push_u16(&mut kern, entry_selector);
        push_u16(&mut kern, range_shift);
        for (l, r, val) in resolved {
            push_u16(&mut kern, l);
            push_u16(&mut kern, r);
            push_i16(&mut kern, val);
        }
        kern
    }

    fn assemble_sfnt(tables: &[([u8; 4], Vec<u8>)]) -> Vec<u8> {
        let num_tables = u16::try_from(tables.len()).unwrap();
        let pow2 = 1u16 << num_tables.ilog2();
        let search_range = pow2 * 16;
        let entry_selector = u16::try_from(num_tables.ilog2()).unwrap();
        let range_shift = num_tables * 16 - search_range;

        let mut out = Vec::new();
        push_u32(&mut out, 0x0001_0000);
        push_u16(&mut out, num_tables);
        push_u16(&mut out, search_range);
        push_u16(&mut out, entry_selector);
        push_u16(&mut out, range_shift);

        let dir_start = out.len();
        out.resize(dir_start + usize::from(num_tables) * 16, 0);

        for (idx, (tag, data)) in tables.iter().enumerate() {
            let offset = u32::try_from(out.len()).unwrap();
            let length = u32::try_from(data.len()).unwrap();
            let mut padded = data.clone();
            while padded.len() % 4 != 0 {
                padded.push(0);
            }
            let checksum = padded.as_chunks::<4>().0.iter().fold(0u32, |acc, chunk| {
                acc.wrapping_add(u32::from_be_bytes(*chunk))
            });
            out.extend_from_slice(&padded);

            let rec = dir_start + idx * 16;
            out[rec..rec + 4].copy_from_slice(tag);
            out[rec + 4..rec + 8].copy_from_slice(&checksum.to_be_bytes());
            out[rec + 8..rec + 12].copy_from_slice(&offset.to_be_bytes());
            out[rec + 12..rec + 16].copy_from_slice(&length.to_be_bytes());
        }
        out
    }

    fn push_u16(buf: &mut Vec<u8>, v: u16) {
        buf.extend_from_slice(&v.to_be_bytes());
    }

    fn push_i16(buf: &mut Vec<u8>, v: i16) {
        buf.extend_from_slice(&v.to_be_bytes());
    }

    fn push_u32(buf: &mut Vec<u8>, v: u32) {
        buf.extend_from_slice(&v.to_be_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::build_test_ttf_bytes;
    use super::*;

    fn is_path_cached(path: &Path) -> bool {
        let guard = font_cache()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.keys().any(|key| key.path == path)
    }

    #[test]
    fn validate_font_bytes_accepts_valid_ttf_and_rejects_invalid_inputs() {
        assert!(validate_font_bytes(&[]).is_err());
        assert!(validate_font_bytes(b"not a valid font file").is_err());
        let oversized = vec![0u8; MAX_FONT_FILE_BYTES + 1];
        assert!(validate_font_bytes(&oversized).is_err());

        let synthetic_ttf = build_test_ttf_bytes(&[(' ', 300), ('A', 600), ('华', 1000)], &[]);
        assert!(validate_font_bytes(&synthetic_ttf).is_ok());
        assert!(validate_font_bytes(&synthetic_ttf[..24]).is_err());

        // Also validate against a real system font when present on the host.
        for candidate in SYSTEM_LATIN_FALLBACKS {
            let path = Path::new(candidate);
            if path.is_file() {
                let bytes = std::fs::read(path).unwrap();
                assert!(validate_font_bytes(&bytes).is_ok());
                break;
            }
        }
    }

    #[test]
    fn evict_expired_cached_fonts_evicts_entries_older_than_60s() {
        let temp_dir =
            std::env::temp_dir().join(format!("linlang-font-ttl-{}", uuid::Uuid::new_v4()));
        let fonts_dir = temp_dir.join("fonts");
        std::fs::create_dir_all(&fonts_dir).unwrap();
        let font_path = fonts_dir.join("TtlTest.ttf");
        let font_bytes = build_test_ttf_bytes(&[('A', 600), ('B', 600)], &[]);
        std::fs::write(&font_path, &font_bytes).unwrap();

        let before_load = Instant::now();
        let loaded = load_cached_font(&font_path);
        let after_load = Instant::now();
        assert!(loaded.is_some());
        assert!(is_path_cached(&font_path));

        // Still fresh before the 60s idle TTL expires.
        evict_expired_cached_fonts(before_load + Duration::from_secs(59));
        assert!(is_path_cached(&font_path));

        // Swept once idle duration reaches >= 60s.
        evict_expired_cached_fonts(after_load + Duration::from_secs(60));
        assert!(!is_path_cached(&font_path));

        std::fs::remove_dir_all(&temp_dir).unwrap();
    }

    #[test]
    fn fallback_stack_resolves_glyphs_metrics_kerning_and_outlines() {
        let latin_bytes: CoverFontBytes = Arc::from(
            build_test_ttf_bytes(&[(' ', 300), ('A', 600), ('V', 600)], &[('A', 'V', -100)])
                .into_boxed_slice(),
        );
        let cjk_bytes: CoverFontBytes =
            Arc::from(build_test_ttf_bytes(&[('华', 1000)], &[]).into_boxed_slice());

        let chain = vec![latin_bytes, cjk_bytes];
        let stack = FontFaceStack::parse(&chain);
        assert!(!stack.is_empty());

        let (asc, desc) = stack.primary_line_metrics(100.0);
        assert!((asc - 80.0).abs() < 0.01);
        assert!((desc - (-20.0)).abs() < 0.01);

        // Primary font owns 'A' and 'V' with negative kerning.
        let res_a = stack.resolve_glyph('A').unwrap();
        let res_v = stack.resolve_glyph('V').unwrap();
        assert_eq!(res_a.font_index, 0);
        assert_eq!(res_v.font_index, 0);
        let kern = glyph_pair_kerning(
            res_a.face,
            res_a.glyph_id.unwrap(),
            res_v.glyph_id.unwrap(),
            100.0,
        );
        assert!((kern - (-10.0)).abs() < 0.01);

        let path_a = outline_glyph_path(res_a.face, res_a.glyph_id.unwrap(), 10.0, 90.0, 100.0);
        assert!(path_a.is_some());

        // Space glyph has an advance width of 30px (300/1000 * 100) and no outline path.
        let res_space = stack.resolve_glyph(' ').unwrap();
        assert_eq!(res_space.font_index, 0);
        let space_adv = glyph_advance_width(res_space.face, res_space.glyph_id, ' ', 100.0);
        assert!((space_adv - 30.0).abs() < 0.01);
        assert!(
            outline_glyph_path(
                res_space.face,
                res_space.glyph_id.unwrap(),
                10.0,
                90.0,
                100.0
            )
            .is_none()
        );

        // CJK glyph falls back to font index 1; unmapped glyph falls back cleanly without outline.
        let res_cjk = stack.resolve_glyph('华').unwrap();
        assert_eq!(res_cjk.font_index, 1);
        assert!(res_cjk.glyph_id.is_some());

        let res_missing = stack.resolve_glyph('🚀').unwrap();
        assert!(res_missing.glyph_id.is_none());
        assert!(glyph_advance_width(res_missing.face, res_missing.glyph_id, '🚀', 100.0) > 0.0);
    }

    #[test]
    fn list_available_fonts_includes_builtins_and_custom_fonts() {
        let temp_dir =
            std::env::temp_dir().join(format!("linlang-cover-fonts-{}", uuid::Uuid::new_v4()));
        let fonts_dir = temp_dir.join("fonts");
        std::fs::create_dir_all(&fonts_dir).unwrap();
        std::fs::write(fonts_dir.join("CustomDisplay.ttf"), b"stub").unwrap();
        std::fs::write(fonts_dir.join("ignored.txt"), b"stub").unwrap();
        std::fs::write(fonts_dir.join(".hidden.ttf"), b"stub").unwrap();

        let listed = list_available_fonts(&temp_dir);
        let builtins: Vec<&CoverFontInfo> = listed.iter().filter(|f| f.builtin).collect();
        assert_eq!(builtins.len(), 11);
        assert_eq!(builtins.iter().filter(|f| f.supports_cjk).count(), 7);
        assert_eq!(builtins.iter().filter(|f| !f.supports_cjk).count(), 4);

        let ids: Vec<&str> = listed.iter().map(|f| f.id.as_str()).collect();
        for expected_id in [
            "smiley-sans",
            "noto-sans-black",
            "wdxl-lubrifont",
            "zcool-xiaowei",
            "zcool-kuaile",
            "lxgw-wenkai",
            "noto-serif",
            "montserrat",
            "bebas-neue",
            "montserrat-black-italic",
            "cinzel-decorative",
            "custom:CustomDisplay.ttf",
        ] {
            assert!(ids.contains(&expected_id), "missing font id: {expected_id}");
        }
        assert!(!ids.iter().any(|id| id.contains("ignored.txt")));
        assert!(!ids.iter().any(|id| id.contains(".hidden.ttf")));

        let custom = listed
            .iter()
            .find(|f| f.id == "custom:CustomDisplay.ttf")
            .unwrap();
        assert!(!custom.builtin);
        assert!(custom.available);
        assert_eq!(custom.name, "CustomDisplay");

        std::fs::remove_dir_all(&temp_dir).unwrap();
    }

    #[test]
    fn load_cover_fonts_never_panics_when_missing() {
        let missing = PathBuf::from("/nonexistent/linlang/cover/data");
        let loaded = load_cover_fonts("smiley-sans", "montserrat", &missing);
        let title_stack = FontFaceStack::parse(&loaded.title_chain);
        let subtitle_stack = FontFaceStack::parse(&loaded.subtitle_chain);
        let _ = title_stack.resolve_glyph('电');
        let _ = subtitle_stack.resolve_glyph('A');
    }

    #[test]
    fn active_background_sweeper_evicts_idle_fonts_and_stops_when_empty() {
        static TEST_CACHE: OnceLock<Mutex<HashMap<FontCacheKey, CachedFontEntry>>> =
            OnceLock::new();
        static TEST_SWEEPER_RUNNING: AtomicBool = AtomicBool::new(false);

        let cache = TEST_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
        let ttl = Duration::from_millis(80);
        let min_sleep = Duration::from_millis(15);

        let temp_dir =
            std::env::temp_dir().join(format!("linlang-font-sweeper-{}", uuid::Uuid::new_v4()));
        let fonts_dir = temp_dir.join("fonts");
        std::fs::create_dir_all(&fonts_dir).unwrap();
        let font_path = fonts_dir.join("ActiveEvict.ttf");
        let font_bytes = build_test_ttf_bytes(&[('A', 600), ('B', 600)], &[]);
        std::fs::write(&font_path, &font_bytes).unwrap();

        let is_cached_in_test = || {
            cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .keys()
                .any(|key| key.path == font_path)
        };

        for _round in 0..2 {
            let loaded =
                load_cached_font_in(&font_path, cache, &TEST_SWEEPER_RUNNING, ttl, min_sleep);
            assert!(loaded.is_some());
            assert!(is_cached_in_test());
            assert!(TEST_SWEEPER_RUNNING.load(Ordering::Acquire));

            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline {
                if !is_cached_in_test() && !TEST_SWEEPER_RUNNING.load(Ordering::Acquire) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            assert!(
                !is_cached_in_test(),
                "background sweeper must actively evict idle font without another access"
            );
            assert!(
                !TEST_SWEEPER_RUNNING.load(Ordering::Acquire),
                "sweeper thread must exit and clear running flag once cache is empty"
            );
        }

        std::fs::remove_dir_all(&temp_dir).unwrap();
    }
}
