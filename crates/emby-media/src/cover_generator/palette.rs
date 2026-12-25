//! Dominant color extraction and luminous jewel-tone palette derivation.

use emby_core::cover_generator::is_valid_hex_color;
use image::{DynamicImage, GenericImageView};

/// Default cinematic slate-navy background (`#182235`).
pub const DEFAULT_BG_RGB: [u8; 3] = [24, 34, 53];

const HUE_BUCKETS: usize = 24;
const SAMPLE_GRID: u32 = 24;
const MAX_SAMPLED_POSTERS: usize = 6;

/// Derived palette tones used across aurora gradients, scrims, and accent lockups.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CoverPalette {
    pub base: [u8; 3],
    pub deep: [u8; 3],
    pub highlight: [u8; 3],
    pub glow: [u8; 3],
    pub accent: [u8; 3],
}

/// Parse a `#RRGGBB` hex string into `[r, g, b]`.
pub fn parse_hex_color(value: &str) -> Option<[u8; 3]> {
    let trimmed = value.trim();
    if !is_valid_hex_color(trimmed) {
        return None;
    }
    let r = u8::from_str_radix(&trimmed[1..3], 16).ok()?;
    let g = u8::from_str_radix(&trimmed[3..5], 16).ok()?;
    let b = u8::from_str_radix(&trimmed[5..7], 16).ok()?;
    Some([r, g, b])
}

/// Format `[r, g, b]` as uppercase `#RRGGBB`.
pub fn format_hex_color(rgb: [u8; 3]) -> String {
    format!("#{:02X}{:02X}{:02X}", rgb[0], rgb[1], rgb[2])
}

#[derive(Default, Clone, Copy)]
struct HueBucket {
    weight: f32,
    cos_h: f32,
    sin_h: f32,
    sat: f32,
    val: f32,
}

/// Extract a rich, jewel-tone, high-contrast dominant backdrop color from poster images.
///
/// Samples posters on a compact grid, converts to HSV, scores chromatic colors
/// weighted by saturation, and clamps to a vibrant jewel-tone range (`V` in `0.26..=0.46`,
/// `S` in `0.38..=0.78`) with verified relative luminance (`<= 0.17`) so white typography
/// always retains crisp contrast over colorful backgrounds. Falls back to [`DEFAULT_BG_RGB`] (`#182235`).
pub fn extract_dominant_color(posters: &[DynamicImage]) -> [u8; 3] {
    extract_dominant_color_refs(posters.iter())
}

pub(crate) fn extract_dominant_color_refs<'a>(
    posters: impl IntoIterator<Item = &'a DynamicImage>,
) -> [u8; 3] {
    let mut buckets = [HueBucket::default(); HUE_BUCKETS];
    let mut count = 0usize;
    for poster in posters.into_iter().take(MAX_SAMPLED_POSTERS) {
        accumulate_poster_samples(poster, &mut buckets);
        count += 1;
    }
    if count == 0 {
        return DEFAULT_BG_RGB;
    }

    let Some(best_idx) = pick_best_bucket(&buckets) else {
        return DEFAULT_BG_RGB;
    };

    let prev_idx = (best_idx + HUE_BUCKETS - 1) % HUE_BUCKETS;
    let next_idx = (best_idx + 1) % HUE_BUCKETS;
    let neighbor_weights = [
        (prev_idx, 0.25_f32),
        (best_idx, 1.0_f32),
        (next_idx, 0.25_f32),
    ];

    let mut total_w = 0.0_f32;
    let mut sum_cos = 0.0_f32;
    let mut sum_sin = 0.0_f32;
    let mut sum_s = 0.0_f32;
    let mut sum_v = 0.0_f32;

    for (idx, factor) in neighbor_weights {
        let b = buckets[idx];
        total_w += b.weight * factor;
        sum_cos += b.cos_h * factor;
        sum_sin += b.sin_h * factor;
        sum_s += b.sat * factor;
        sum_v += b.val * factor;
    }

    if total_w <= 0.5 {
        return DEFAULT_BG_RGB;
    }

    let mut hue = sum_sin.atan2(sum_cos).to_degrees();
    if hue < 0.0 {
        hue += 360.0;
    }
    let sat = (sum_s / total_w).clamp(0.38, 0.78);
    let mut val = (sum_v / total_w).clamp(0.26, 0.46);

    let mut rgb = hsv_to_rgb(hue, sat, val);
    // Guard WCAG contrast against white typography for naturally brighter hues (e.g. yellow/lime)
    // while keeping rich jewel-tone vibrancy.
    if relative_luminance(rgb) > 0.17 {
        val = (val * 0.84).max(0.24);
        rgb = hsv_to_rgb(hue, sat, val);
        if relative_luminance(rgb) > 0.17 {
            val = (val * 0.86).max(0.22);
            rgb = hsv_to_rgb(hue, sat, val);
        }
    }
    rgb
}

/// Derive a cohesive 5-tone luminous jewel-tone palette from a base color.
pub fn derive_palette(base: [u8; 3]) -> CoverPalette {
    let (h, s, v) = rgb_to_hsv(base[0], base[1], base[2]);
    if s < 0.06 {
        let deep_v = (v * 0.52).clamp(0.08, 0.16);
        let hi_v = (v * 1.85).clamp(0.36, 0.58);
        let glow_v = (v * 1.65).clamp(0.32, 0.54);
        return CoverPalette {
            base,
            deep: hsv_to_rgb(220.0, 0.16, deep_v),
            highlight: hsv_to_rgb(216.0, 0.18, hi_v),
            glow: hsv_to_rgb(248.0, 0.24, glow_v),
            accent: [148, 184, 232],
        };
    }

    let deep = hsv_to_rgb(
        (h + 352.0) % 360.0,
        (s * 1.15).clamp(0.28, 0.82),
        (v * 0.46).clamp(0.10, 0.20),
    );
    let highlight = hsv_to_rgb(
        (h + 18.0) % 360.0,
        (s * 0.96).clamp(0.40, 0.76),
        (v * 1.62).clamp(0.44, 0.68),
    );
    let glow = hsv_to_rgb(
        (h + 324.0) % 360.0,
        (s * 0.92).clamp(0.42, 0.80),
        (v * 1.48).clamp(0.38, 0.64),
    );
    let accent = hsv_to_rgb((h + 12.0) % 360.0, (s * 1.10).clamp(0.60, 0.88), 0.95);
    CoverPalette {
        base,
        deep,
        highlight,
        glow,
        accent,
    }
}

fn accumulate_poster_samples(poster: &DynamicImage, buckets: &mut [HueBucket; HUE_BUCKETS]) {
    let (width, height) = poster.dimensions();
    if width == 0 || height == 0 {
        return;
    }

    for gy in 0..SAMPLE_GRID {
        let py = ((gy as u64 * height as u64) / SAMPLE_GRID as u64).min(height as u64 - 1) as u32;
        for gx in 0..SAMPLE_GRID {
            let px = ((gx as u64 * width as u64) / SAMPLE_GRID as u64).min(width as u64 - 1) as u32;
            let [r, g, b, a] = poster.get_pixel(px, py).0;
            if a < 128 {
                continue;
            }
            let (h, s, v) = rgb_to_hsv(r, g, b);
            if v < 0.08 || s < 0.12 || (v > 0.96 && s < 0.16) {
                continue;
            }
            let midtone_bias = 1.0 - (v - 0.52).abs().min(0.48);
            let weight = s * s * midtone_bias;
            if weight <= 0.001 {
                continue;
            }
            let idx = ((h / (360.0 / HUE_BUCKETS as f32)).floor() as usize) % HUE_BUCKETS;
            let rad = h.to_radians();
            let bucket = &mut buckets[idx];
            bucket.weight += weight;
            bucket.cos_h += rad.cos() * weight;
            bucket.sin_h += rad.sin() * weight;
            bucket.sat += s * weight;
            bucket.val += v * weight;
        }
    }
}

fn pick_best_bucket(buckets: &[HueBucket; HUE_BUCKETS]) -> Option<usize> {
    let mut best_idx = None;
    let mut best_score = 0.5_f32;
    for i in 0..HUE_BUCKETS {
        let prev = (i + HUE_BUCKETS - 1) % HUE_BUCKETS;
        let next = (i + 1) % HUE_BUCKETS;
        let score = buckets[prev].weight * 0.25 + buckets[i].weight + buckets[next].weight * 0.25;
        if score > best_score {
            best_score = score;
            best_idx = Some(i);
        }
    }
    best_idx
}

pub(crate) fn rgb_to_hsv(r: u8, g: u8, b: u8) -> (f32, f32, f32) {
    let rf = f32::from(r) / 255.0;
    let gf = f32::from(g) / 255.0;
    let bf = f32::from(b) / 255.0;

    let max = rf.max(gf).max(bf);
    let min = rf.min(gf).min(bf);
    let delta = max - min;

    let h = if delta <= f32::EPSILON {
        0.0
    } else if (max - rf).abs() <= f32::EPSILON {
        60.0 * (((gf - bf) / delta).rem_euclid(6.0))
    } else if (max - gf).abs() <= f32::EPSILON {
        60.0 * (((bf - rf) / delta) + 2.0)
    } else {
        60.0 * (((rf - gf) / delta) + 4.0)
    };

    let s = if max <= f32::EPSILON {
        0.0
    } else {
        delta / max
    };
    (h.rem_euclid(360.0), s, max)
}

pub(crate) fn hsv_to_rgb(h: f32, s: f32, v: f32) -> [u8; 3] {
    let h = h.rem_euclid(360.0);
    let s = s.clamp(0.0, 1.0);
    let v = v.clamp(0.0, 1.0);
    let c = v * s;
    let x = c * (1.0 - ((h / 60.0) % 2.0 - 1.0).abs());
    let m = v - c;

    let (r1, g1, b1) = if h < 60.0 {
        (c, x, 0.0)
    } else if h < 120.0 {
        (x, c, 0.0)
    } else if h < 180.0 {
        (0.0, c, x)
    } else if h < 240.0 {
        (0.0, x, c)
    } else if h < 300.0 {
        (x, 0.0, c)
    } else {
        (c, 0.0, x)
    };

    [
        ((r1 + m) * 255.0).round().clamp(0.0, 255.0) as u8,
        ((g1 + m) * 255.0).round().clamp(0.0, 255.0) as u8,
        ((b1 + m) * 255.0).round().clamp(0.0, 255.0) as u8,
    ]
}

fn relative_luminance(rgb: [u8; 3]) -> f32 {
    let linearize = |c: u8| {
        let s = f32::from(c) / 255.0;
        if s <= 0.04045 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * linearize(rgb[0]) + 0.7152 * linearize(rgb[1]) + 0.0722 * linearize(rgb[2])
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgb, RgbImage};

    #[test]
    fn hex_parse_and_format_round_trip() {
        assert_eq!(parse_hex_color("#182235"), Some([24, 34, 53]));
        assert_eq!(parse_hex_color(" #ff0a7b "), Some([255, 10, 123]));
        assert_eq!(parse_hex_color("182235"), None);
        assert_eq!(parse_hex_color("#12345"), None);
        assert_eq!(format_hex_color([24, 34, 53]), "#182235");
        assert_eq!(format_hex_color([255, 10, 123]), "#FF0A7B");
    }

    #[test]
    fn dominant_color_falls_back_for_empty_and_grayscale_posters() {
        assert_eq!(extract_dominant_color(&[]), DEFAULT_BG_RGB);
        let gray = DynamicImage::ImageRgb8(RgbImage::from_pixel(64, 96, Rgb([120, 120, 120])));
        assert_eq!(extract_dominant_color(&[gray]), DEFAULT_BG_RGB);
    }

    #[test]
    fn dominant_color_extracts_dark_high_contrast_hue() {
        let crimson = DynamicImage::ImageRgb8(RgbImage::from_pixel(120, 180, Rgb([210, 42, 56])));
        let extracted = extract_dominant_color(&[crimson]);
        let (h, s, v) = rgb_to_hsv(extracted[0], extracted[1], extracted[2]);
        assert!(h <= 25.0 || h >= 335.0, "expected red hue, got {h}");
        assert!((0.36..=0.80).contains(&s), "s={s}");
        assert!((0.24..=0.48).contains(&v), "v={v}");
        assert!(relative_luminance(extracted) <= 0.18);

        let cyan = DynamicImage::ImageRgb8(RgbImage::from_pixel(120, 180, Rgb([30, 175, 220])));
        let extracted_cyan = extract_dominant_color(&[cyan]);
        let (hc, sc, vc) = rgb_to_hsv(extracted_cyan[0], extracted_cyan[1], extracted_cyan[2]);
        assert!((175.0..=215.0).contains(&hc), "expected cyan hue, got {hc}");
        assert!((0.36..=0.80).contains(&sc), "sc={sc}");
        assert!((0.24..=0.48).contains(&vc), "vc={vc}");
        assert!(relative_luminance(extracted_cyan) <= 0.18);

        let bright_lime =
            DynamicImage::ImageRgb8(RgbImage::from_pixel(120, 180, Rgb([150, 248, 70])));
        let extracted_lime = extract_dominant_color(&[bright_lime]);
        assert!(relative_luminance(extracted_lime) <= 0.18);
    }

    #[test]
    fn derive_palette_handles_chromatic_and_neutral_bases() {
        let p = derive_palette([24, 34, 53]);
        assert_eq!(p.base, [24, 34, 53]);
        assert_ne!(p.deep, p.highlight);
        assert_ne!(p.highlight, p.glow);
        assert_ne!(p.accent, p.base);

        let neutral = derive_palette([36, 36, 36]);
        assert_eq!(neutral.base, [36, 36, 36]);
        assert_ne!(neutral.highlight, neutral.glow);
        assert_eq!(neutral.accent, [148, 184, 232]);
    }
}
