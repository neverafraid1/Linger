//! Bundled, custom, and system fallback font management for cover rendering.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::SystemTime;

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

use emby_core::cover_generator::{
    CUSTOM_FONT_PREFIX, parse_custom_font_id, sanitize_custom_font_filename,
};
use fontdue::{Font, FontSettings};
use serde::{Deserialize, Serialize};
use tracing::warn;

/// Environment variable pointing to bundled open-source cover fonts.
pub const LINLANG_FONTS_DIR_ENV: &str = "LINLANG_FONTS_DIR";

/// Maximum allowed uploaded or loaded font file size (25 MiB).
pub const MAX_FONT_FILE_BYTES: usize = 25 * 1024 * 1024;

/// Bound parsed font cache entries so multiple CJK fonts cannot accumulate unbounded RSS.
const MAX_CACHED_FONTS: usize = 8;

const COVER_FONT_SETTINGS: FontSettings = FontSettings {
    collection_index: 0,
    scale: 112.0,
    load_substitutions: true,
};

#[derive(Debug, Clone, Copy)]
struct BuiltinFontSpec {
    id: &'static str,
    name: &'static str,
    file_name: &'static str,
    supports_cjk: bool,
}

const BUILTIN_FONTS: &[BuiltinFontSpec] = &[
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

/// Ordered fallback chains loaded for a cover render pass.
#[derive(Default)]
pub struct LoadedCoverFonts {
    pub title_chain: Vec<Arc<Font>>,
    pub subtitle_chain: Vec<Arc<Font>>,
}

impl LoadedCoverFonts {
    pub fn resolve_glyph(chain: &[Arc<Font>], ch: char) -> Option<&Font> {
        chain
            .iter()
            .find(|font| font.lookup_glyph_index(ch) != 0)
            .or_else(|| chain.first())
            .map(Arc::as_ref)
    }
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
    font: Arc<Font>,
    last_used: AtomicU64,
}

static FONT_CACHE: OnceLock<RwLock<HashMap<FontCacheKey, CachedFontEntry>>> = OnceLock::new();
static FONT_CACHE_TICK: AtomicU64 = AtomicU64::new(1);
static SYSTEM_CJK_FALLBACK_PATH: OnceLock<Option<PathBuf>> = OnceLock::new();
static SYSTEM_LATIN_FALLBACK_PATH: OnceLock<Option<PathBuf>> = OnceLock::new();

fn font_cache() -> &'static RwLock<HashMap<FontCacheKey, CachedFontEntry>> {
    FONT_CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

/// Evict any cached font entries associated with `path` (e.g. after overwriting
/// or deleting a custom font file).
pub fn evict_cached_font(path: &Path) {
    let mut guard = font_cache()
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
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
    let mut fonts: Vec<CoverFontInfo> = BUILTIN_FONTS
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

/// Validate uploaded font bytes before persisting to `{data_dir}/fonts/`.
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
    let font = Font::from_bytes(bytes, COVER_FONT_SETTINGS)
        .map_err(|err| format!("Invalid font file: {err}"))?;
    if font.chars().is_empty() {
        return Err("Font file contains no character mappings".to_string());
    }
    Ok(())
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
        let builtin_latin_backup = if need_subtitle_fallback {
            BUILTIN_FONTS
                .iter()
                .filter(|spec| {
                    !spec.supports_cjk && !spec.id.eq_ignore_ascii_case(subtitle_font_id)
                })
                .find_map(|spec| {
                    resolve_builtin_font_path(spec.file_name).and_then(|p| load_cached_font(&p))
                })
        } else {
            None
        };
        if need_subtitle_fallback {
            push_unique_font(&mut subtitle_chain, builtin_latin_backup);
        }

        let still_missing_title =
            title_chain.is_empty() || chain_missing_any_glyph(&title_chain, title_text);
        let still_missing_subtitle =
            subtitle_chain.is_empty() || chain_missing_any_glyph(&subtitle_chain, subtitle_text);

        if still_missing_title || still_missing_subtitle {
            let builtin_cjk_backup = BUILTIN_FONTS
                .iter()
                .filter(|spec| spec.supports_cjk && !spec.id.eq_ignore_ascii_case(title_font_id))
                .find_map(|spec| {
                    resolve_builtin_font_path(spec.file_name).and_then(|p| load_cached_font(&p))
                });
            if still_missing_title {
                push_unique_font(&mut title_chain, builtin_cjk_backup.clone());
            }
            if still_missing_subtitle {
                push_unique_font(&mut subtitle_chain, builtin_cjk_backup);
            }
        }

        let still_missing_title =
            title_chain.is_empty() || chain_missing_any_glyph(&title_chain, title_text);
        let still_missing_subtitle =
            subtitle_chain.is_empty() || chain_missing_any_glyph(&subtitle_chain, subtitle_text);

        if still_missing_title || still_missing_subtitle {
            let system_cjk = load_cached_system_cjk();
            let system_latin = load_cached_system_latin();
            if still_missing_title {
                push_unique_font(&mut title_chain, system_cjk.clone());
                push_unique_font(&mut title_chain, system_latin.clone());
            }
            if still_missing_subtitle {
                push_unique_font(&mut subtitle_chain, system_latin);
                push_unique_font(&mut subtitle_chain, system_cjk);
            }
        }
    }

    LoadedCoverFonts {
        title_chain,
        subtitle_chain,
    }
}

fn chain_missing_any_glyph(chain: &[Arc<Font>], text: &str) -> bool {
    text.chars()
        .filter(|ch| !ch.is_whitespace())
        .any(|ch| !chain.iter().any(|font| font.lookup_glyph_index(ch) != 0))
}

fn load_cached_system_cjk() -> Option<Arc<Font>> {
    let path = SYSTEM_CJK_FALLBACK_PATH
        .get_or_init(|| find_first_existing_path(SYSTEM_CJK_FALLBACKS))
        .as_deref()?;
    load_cached_font(path)
}

fn load_cached_system_latin() -> Option<Arc<Font>> {
    let path = SYSTEM_LATIN_FALLBACK_PATH
        .get_or_init(|| {
            find_first_existing_path(SYSTEM_LATIN_FALLBACKS)
                .or_else(|| find_any_system_font_path(Path::new("/usr/share/fonts"), 3))
        })
        .as_deref()?;
    load_cached_font(path)
}

fn load_font_by_id(font_id: &str, data_dir: &Path) -> Option<Arc<Font>> {
    let trimmed = font_id.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(custom_res) = parse_custom_font_id(trimmed) {
        let clean_name = custom_res.ok()?;
        let path = resolve_custom_font_path(data_dir, &clean_name)?;
        return load_cached_font(&path);
    }
    let spec = BUILTIN_FONTS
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

fn load_cached_font(path: &Path) -> Option<Arc<Font>> {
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
    let tick = FONT_CACHE_TICK.fetch_add(1, Ordering::Relaxed);
    {
        let guard = font_cache()
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(cached) = guard.get(&key) {
            cached.last_used.store(tick, Ordering::Relaxed);
            return Some(Arc::clone(&cached.font));
        }
    }

    // runtime-guard: allow-blocking(spawn_blocking-cover-fonts)
    let bytes = std::fs::read(path).ok()?;
    let parsed = match Font::from_bytes(bytes, COVER_FONT_SETTINGS) {
        Ok(font) => Arc::new(font),
        Err(err) => {
            warn!(path = %path.display(), error = %err, "Failed to parse cover generator font");
            return None;
        }
    };

    let mut guard = font_cache()
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(existing) = guard.get(&key) {
        existing.last_used.store(tick, Ordering::Relaxed);
        return Some(Arc::clone(&existing.font));
    }
    // Remove stale entries for the same path before inserting the updated file.
    guard.retain(|existing_key, _| existing_key.path != path);
    while guard.len() >= MAX_CACHED_FONTS {
        let oldest_key = guard
            .iter()
            .min_by_key(|(_, entry)| entry.last_used.load(Ordering::Relaxed))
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
            font: Arc::clone(&parsed),
            last_used: AtomicU64::new(tick),
        },
    );
    Some(parsed)
}

fn push_unique_font(chain: &mut Vec<Arc<Font>>, candidate: Option<Arc<Font>>) {
    let Some(font) = candidate else {
        return;
    };
    if !chain.iter().any(|existing| Arc::ptr_eq(existing, &font)) {
        chain.push(font);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_font_bytes_rejects_empty_invalid_and_oversized() {
        assert!(validate_font_bytes(&[]).is_err());
        assert!(validate_font_bytes(b"not a valid font file").is_err());
        let oversized = vec![0u8; MAX_FONT_FILE_BYTES + 1];
        assert!(validate_font_bytes(&oversized).is_err());

        // Validate against a real system font when present on the host.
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
        // Either system fallback fonts were discovered or chains are cleanly empty.
        let _ = LoadedCoverFonts::resolve_glyph(&loaded.title_chain, '电');
        let _ = LoadedCoverFonts::resolve_glyph(&loaded.subtitle_chain, 'A');
    }
}
