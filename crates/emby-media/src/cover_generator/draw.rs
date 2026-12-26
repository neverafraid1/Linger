//! Pure-Rust 2D drawing, rounded poster card, shadow blur, and vector typography primitives.

use fast_image_resize::{FilterType, ResizeAlg, ResizeOptions, Resizer};
use image::DynamicImage;
use tiny_skia::{
    BlendMode, Color, ColorU8, FillRule, FilterQuality, GradientStop, LinearGradient, Mask, Paint,
    Path, PathBuilder, Pixmap, PixmapPaint, Point, PremultipliedColorU8, RadialGradient, Rect,
    SpreadMode, Stroke, Transform,
};
use ttf_parser::GlyphId;

use super::fonts::{
    CoverFontBytes, FontFaceStack, glyph_advance_width, glyph_pair_kerning, outline_glyph_path,
};
use super::palette::CoverPalette;

const CUBIC_CIRCLE_K: f32 = 0.552_284_8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextAlign {
    Left,
    Center,
}

#[derive(Debug, Clone)]
pub struct TextStyle {
    pub font_size: f32,
    pub min_font_size: f32,
    pub tracking: f32,
    pub color: [u8; 4],
    pub shadow_color: [u8; 4],
    pub shadow_offset: (f32, f32),
    pub shadow_blur: u32,
    pub max_width: f32,
    pub max_lines: usize,
    pub line_height_factor: f32,
    pub align: TextAlign,
}

#[derive(Debug, Clone, Copy)]
pub struct TextBlockMetrics {
    pub width: f32,
    pub height: f32,
    pub font_size: f32,
    pub line_count: usize,
}

/// Construct a `tiny_skia::Color` from `[r, g, b]` and alpha `0..=255`.
pub fn rgba(rgb: [u8; 3], alpha: u8) -> Color {
    Color::from_rgba8(rgb[0], rgb[1], rgb[2], alpha)
}

/// Build an anti-aliased rounded rectangle path using cubic Bézier arcs.
pub fn rounded_rect_path(x: f32, y: f32, w: f32, h: f32, radius: f32) -> Option<Path> {
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
    let r = radius.clamp(0.0, (w * 0.5).min(h * 0.5));
    let mut pb = PathBuilder::new();
    if r <= 0.01 {
        let rect = Rect::from_xywh(x, y, w, h)?;
        pb.push_rect(rect);
        return pb.finish();
    }
    let c = r * CUBIC_CIRCLE_K;
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.cubic_to(x + w - r + c, y, x + w, y + r - c, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.cubic_to(x + w, y + h - r + c, x + w - r + c, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.cubic_to(x + r - c, y + h, x, y + h - r + c, x, y + h - r);
    pb.line_to(x, y + r);
    pb.cubic_to(x, y + r - c, x + r - c, y, x + r, y);
    pb.close();
    pb.finish()
}

/// Fill the entire canvas with a smooth multi-stop linear gradient.
pub fn fill_linear_gradient(
    pixmap: &mut Pixmap,
    start: (f32, f32),
    end: (f32, f32),
    stops: Vec<GradientStop>,
) {
    let Some(shader) = LinearGradient::new(
        Point::from_xy(start.0, start.1),
        Point::from_xy(end.0, end.1),
        stops,
        SpreadMode::Pad,
        Transform::identity(),
    ) else {
        return;
    };
    let Some(rect) = Rect::from_xywh(0.0, 0.0, pixmap.width() as f32, pixmap.height() as f32)
    else {
        return;
    };
    let paint = Paint {
        shader,
        anti_alias: true,
        ..Paint::default()
    };
    pixmap.fill_rect(rect, &paint, Transform::identity(), None);
}

/// Overlay a smooth radial gradient glow or vignette across the entire canvas.
pub fn fill_radial_gradient(
    pixmap: &mut Pixmap,
    center: (f32, f32),
    radius: f32,
    stops: Vec<GradientStop>,
) {
    let pt = Point::from_xy(center.0, center.1);
    let Some(shader) = RadialGradient::new(
        pt,
        pt,
        radius.max(1.0),
        stops,
        SpreadMode::Pad,
        Transform::identity(),
    ) else {
        return;
    };
    let Some(rect) = Rect::from_xywh(0.0, 0.0, pixmap.width() as f32, pixmap.height() as f32)
    else {
        return;
    };
    let paint = Paint {
        shader,
        anti_alias: true,
        ..Paint::default()
    };
    pixmap.fill_rect(rect, &paint, Transform::identity(), None);
}

/// Paint a layered jewel-tone aurora backdrop with dual ambient light orbs and soft corner depth.
pub fn fill_cinematic_backdrop(
    pixmap: &mut Pixmap,
    palette: &CoverPalette,
    glow_center: (f32, f32),
    glow_radius: f32,
) {
    let w = pixmap.width() as f32;
    let h = pixmap.height() as f32;

    fill_linear_gradient(
        pixmap,
        (0.0, 0.0),
        (w, h),
        vec![
            GradientStop::new(0.0, rgba(palette.base, 255)),
            GradientStop::new(0.52, rgba(palette.base, 255)),
            GradientStop::new(1.0, rgba(palette.deep, 255)),
        ],
    );

    // Primary jewel-tone highlight orb behind the hero artwork focal region.
    fill_radial_gradient(
        pixmap,
        glow_center,
        glow_radius,
        vec![
            GradientStop::new(0.0, rgba(palette.highlight, 175)),
            GradientStop::new(0.48, rgba(palette.highlight, 72)),
            GradientStop::new(1.0, rgba(palette.highlight, 0)),
        ],
    );

    // Secondary analogous aurora & warm accent orbs for rich multi-hue depth.
    let (secondary_center, accent_center) = if glow_center.0 > w * 0.55 {
        (
            (w * 0.22, h * 0.16),
            (
                (glow_center.0 + w * 0.10).min(w * 0.94),
                (glow_center.1 - h * 0.24).max(h * 0.12),
            ),
        )
    } else {
        ((w * 0.18, h * 0.74), (w * 0.84, h * 0.20))
    };

    fill_radial_gradient(
        pixmap,
        secondary_center,
        glow_radius * 0.76,
        vec![
            GradientStop::new(0.0, rgba(palette.glow, 86)),
            GradientStop::new(0.55, rgba(palette.glow, 28)),
            GradientStop::new(1.0, rgba(palette.glow, 0)),
        ],
    );

    fill_radial_gradient(
        pixmap,
        accent_center,
        glow_radius * 0.62,
        vec![
            GradientStop::new(0.0, rgba(palette.accent, 54)),
            GradientStop::new(0.58, rgba(palette.accent, 18)),
            GradientStop::new(1.0, rgba(palette.accent, 0)),
        ],
    );

    fill_radial_gradient(
        pixmap,
        (w * 0.5, h * 0.5),
        w.max(h) * 0.84,
        vec![
            GradientStop::new(0.50, rgba(palette.deep, 0)),
            GradientStop::new(1.0, rgba(palette.deep, 118)),
        ],
    );
}

/// Paint a jewel-tone aurora backdrop enriched with a soft heavily-blurred
/// color aura sampled from the hero poster(s) so real poster colors bleed
/// organically into the ambient light.
pub fn fill_poster_aura_backdrop(
    pixmap: &mut Pixmap,
    palette: &CoverPalette,
    posters: &[DynamicImage],
    glow_center: (f32, f32),
    glow_radius: f32,
) {
    fill_poster_aura_backdrop_refs(pixmap, palette, posters.iter(), glow_center, glow_radius);
}

pub fn fill_poster_aura_backdrop_refs<'a>(
    pixmap: &mut Pixmap,
    palette: &CoverPalette,
    posters: impl IntoIterator<Item = &'a DynamicImage>,
    glow_center: (f32, f32),
    glow_radius: f32,
) {
    fill_cinematic_backdrop(pixmap, palette, glow_center, glow_radius);

    let mut hero_iter = posters.into_iter().take(2);
    let Some(first) = hero_iter.next() else {
        return;
    };
    let second = hero_iter.next();

    let canvas_w = pixmap.width();
    let canvas_h = pixmap.height();
    let is_landscape = canvas_w >= canvas_h;
    let (aura_w, aura_h) = if is_landscape {
        (96u32, 54u32)
    } else {
        (80u32, 120u32)
    };

    let Some(mut aura) = resize_cover_pixmap(first, aura_w, aura_h, (0.5, 0.42)) else {
        return;
    };
    if let Some(sec) = second
        && let Some(sec_pm) = resize_cover_pixmap(sec, aura_w, aura_h, (0.5, 0.42))
    {
        let blend_paint = PixmapPaint {
            opacity: 0.48,
            blend_mode: BlendMode::SourceOver,
            quality: FilterQuality::Bilinear,
        };
        let offset_x = if is_landscape { (aura_w / 4) as i32 } else { 0 };
        aura.draw_pixmap(
            offset_x,
            0,
            sec_pm.as_ref(),
            &blend_paint,
            Transform::identity(),
            None,
        );
    }

    box_blur_pixmap(&mut aura, 14);
    apply_aura_directional_feather(&mut aura, is_landscape);

    let scale_transform = Transform::from_scale(
        canvas_w as f32 / aura_w as f32,
        canvas_h as f32 / aura_h as f32,
    );
    let aura_paint = PixmapPaint {
        opacity: 0.36,
        blend_mode: BlendMode::SourceOver,
        quality: FilterQuality::Bilinear,
    };
    pixmap.draw_pixmap(0, 0, aura.as_ref(), &aura_paint, scale_transform, None);
}

fn apply_aura_directional_feather(aura: &mut Pixmap, is_landscape: bool) {
    let w = aura.width() as usize;
    let h = aura.height() as usize;
    if w == 0 || h == 0 {
        return;
    }
    let pixels = aura.pixels_mut();
    for y in 0..h {
        let fy = if is_landscape {
            1.0_f32
        } else {
            let t = y as f32 / h.max(1) as f32;
            if t <= 0.65 {
                1.0
            } else {
                (1.0 - ((t - 0.65) / 0.35) * 0.78).clamp(0.22, 1.0)
            }
        };
        for x in 0..w {
            let fx = if is_landscape {
                let t = x as f32 / w.max(1) as f32;
                if t >= 0.46 {
                    1.0
                } else {
                    (0.20 + (t / 0.46) * 0.80).clamp(0.20, 1.0)
                }
            } else {
                1.0
            };
            let factor = (fx * fy).clamp(0.0, 1.0);
            if factor < 0.999 {
                let px = pixels[y * w + x];
                let a = (f32::from(px.alpha()) * factor).round() as u8;
                let r = ((f32::from(px.red()) * factor).round() as u8).min(a);
                let g = ((f32::from(px.green()) * factor).round() as u8).min(a);
                let b = ((f32::from(px.blue()) * factor).round() as u8).min(a);
                if let Some(scaled) = PremultipliedColorU8::from_rgba(r, g, b, a) {
                    pixels[y * w + x] = scaled;
                }
            }
        }
    }
}

/// Composite a lush full-bleed blurred color backdrop derived from a portrait poster,
/// avoiding awkward portrait face/forehead zoom crops on widescreen 16:9 covers.
pub fn draw_blurred_cover_backdrop(
    canvas: &mut Pixmap,
    src: &DynamicImage,
    blur_radius: usize,
    opacity: f32,
) {
    let cw = canvas.width();
    let ch = canvas.height();
    let (small_w, small_h) = if cw >= ch {
        (240u32, 135u32)
    } else {
        (160u32, 240u32)
    };
    let Some(mut blurred) = resize_cover_pixmap(src, small_w, small_h, (0.5, 0.40)) else {
        return;
    };
    box_blur_pixmap(&mut blurred, blur_radius);
    let transform = Transform::from_scale(cw as f32 / small_w as f32, ch as f32 / small_h as f32);
    let paint = PixmapPaint {
        opacity: opacity.clamp(0.0, 1.0),
        blend_mode: BlendMode::SourceOver,
        quality: FilterQuality::Bilinear,
    };
    canvas.draw_pixmap(0, 0, blurred.as_ref(), &paint, transform, None);
}

/// Fill an anti-aliased rounded rectangle on the canvas.
pub fn fill_rounded_rect(
    pixmap: &mut Pixmap,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    radius: f32,
    color: Color,
) {
    let Some(path) = rounded_rect_path(x, y, w, h, radius) else {
        return;
    };
    let mut paint = Paint::default();
    paint.set_color(color);
    paint.anti_alias = true;
    pixmap.fill_path(
        &path,
        &paint,
        FillRule::Winding,
        Transform::identity(),
        None,
    );
}

/// Fill an anti-aliased rounded rectangle with a linear gradient on the canvas.
pub fn fill_gradient_rounded_rect(
    pixmap: &mut Pixmap,
    rect: (f32, f32, f32, f32),
    radius: f32,
    start: (f32, f32),
    end: (f32, f32),
    stops: Vec<GradientStop>,
) {
    let (x, y, w, h) = rect;
    let Some(path) = rounded_rect_path(x, y, w, h, radius) else {
        return;
    };
    let Some(shader) = LinearGradient::new(
        Point::from_xy(start.0, start.1),
        Point::from_xy(end.0, end.1),
        stops,
        SpreadMode::Pad,
        Transform::identity(),
    ) else {
        return;
    };
    let paint = Paint {
        shader,
        anti_alias: true,
        ..Paint::default()
    };
    pixmap.fill_path(
        &path,
        &paint,
        FillRule::Winding,
        Transform::identity(),
        None,
    );
}

/// Stroke an anti-aliased rounded rectangle with a diagonal linear gradient.
pub fn stroke_rounded_rect_gradient(
    pixmap: &mut Pixmap,
    rect: (f32, f32, f32, f32),
    radius: f32,
    stroke_width: f32,
    stops: Vec<GradientStop>,
    clip_mask: Option<&Mask>,
) {
    let (x, y, w, h) = rect;
    let Some(path) = rounded_rect_path(x, y, w, h, radius) else {
        return;
    };
    let Some(shader) = LinearGradient::new(
        Point::from_xy(x, y),
        Point::from_xy(x + w, y + h),
        stops,
        SpreadMode::Pad,
        Transform::identity(),
    ) else {
        return;
    };
    let paint = Paint {
        shader,
        anti_alias: true,
        ..Paint::default()
    };
    let stroke = Stroke {
        width: stroke_width,
        ..Stroke::default()
    };
    pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), clip_mask);
}

/// Aspect-fill crop and Lanczos3 resize an image into a premultiplied `tiny_skia::Pixmap`.
pub fn resize_cover_pixmap(
    src: &DynamicImage,
    target_w: u32,
    target_h: u32,
    focal: (f64, f64),
) -> Option<Pixmap> {
    if target_w == 0 || target_h == 0 || src.width() == 0 || src.height() == 0 {
        return None;
    }
    let rgba_src = DynamicImage::ImageRgba8(src.to_rgba8());
    let mut dst = DynamicImage::new_rgba8(target_w, target_h);
    let options = ResizeOptions::new()
        .resize_alg(ResizeAlg::Convolution(FilterType::Lanczos3))
        .use_alpha(true)
        .fit_into_destination(Some(focal));
    Resizer::new().resize(&rgba_src, &mut dst, &options).ok()?;

    let rgba_buf = dst.into_rgba8();
    let mut pixmap = Pixmap::new(target_w, target_h)?;
    for (dst_px, src_px) in pixmap.pixels_mut().iter_mut().zip(rgba_buf.pixels()) {
        let [r, g, b, a] = src_px.0;
        *dst_px = ColorU8::from_rgba(r, g, b, a).premultiply();
    }
    Some(pixmap)
}

/// Render a poster image into a rounded-corner card pixmap with a 2-tier
/// tactile glass specular catch-light rim.
pub fn build_rounded_card(
    src: &DynamicImage,
    w: u32,
    h: u32,
    radius: f32,
    border_alpha: u8,
) -> Option<Pixmap> {
    let resized = resize_cover_pixmap(src, w, h, (0.5, 0.38))?;
    let mut mask = Mask::new(w, h)?;
    let path = rounded_rect_path(0.0, 0.0, w as f32, h as f32, radius)?;
    mask.fill_path(&path, FillRule::Winding, true, Transform::identity());

    let mut card = Pixmap::new(w, h)?;
    card.draw_pixmap(
        0,
        0,
        resized.as_ref(),
        &PixmapPaint::default(),
        Transform::identity(),
        Some(&mask),
    );

    if border_alpha > 0 {
        draw_specular_card_rim(&mut card, &mask, w, h, radius, border_alpha);
    }
    Some(card)
}

fn draw_specular_card_rim(
    card: &mut Pixmap,
    mask: &Mask,
    w: u32,
    h: u32,
    radius: f32,
    border_alpha: u8,
) {
    let wf = w as f32;
    let hf = h as f32;

    // Tier 1: Subtle inner depth hairline separating bright poster edges from the glass rim.
    if wf > 6.0
        && hf > 6.0
        && let Some(inner_path) =
            rounded_rect_path(2.0, 2.0, wf - 4.0, hf - 4.0, (radius - 2.0).max(0.0))
    {
        let mut inner_paint = Paint::default();
        inner_paint.set_color(Color::from_rgba8(0, 0, 0, (border_alpha / 2).clamp(14, 48)));
        inner_paint.anti_alias = true;
        let inner_stroke = Stroke {
            width: 1.0,
            ..Stroke::default()
        };
        card.stroke_path(
            &inner_path,
            &inner_paint,
            &inner_stroke,
            Transform::identity(),
            Some(mask),
        );
    }

    // Tier 2: Outer 2.0px top-left-to-bottom-right diagonal glass catch-light stroke.
    stroke_rounded_rect_gradient(
        card,
        (1.0, 1.0, (wf - 2.0).max(1.0), (hf - 2.0).max(1.0)),
        (radius - 1.0).max(0.0),
        2.0,
        vec![
            GradientStop::new(0.0, rgba([255, 255, 255], border_alpha.saturating_add(55))),
            GradientStop::new(0.46, rgba([255, 255, 255], border_alpha)),
            GradientStop::new(1.0, rgba([255, 255, 255], border_alpha / 3)),
        ],
        Some(mask),
    );
}

/// Precompute a soft blurred drop-shadow pixmap for a rounded card silhouette.
/// Returns `(shadow_pixmap, padding_px)`.
pub fn build_card_shadow(
    w: u32,
    h: u32,
    radius: f32,
    blur_radius: u32,
    opacity: u8,
) -> Option<(Pixmap, u32)> {
    let pad = blur_radius.saturating_mul(2).saturating_add(4);
    let sw = w.checked_add(pad.saturating_mul(2))?;
    let sh = h.checked_add(pad.saturating_mul(2))?;
    let mut mask = Mask::new(sw, sh)?;
    let path = rounded_rect_path(pad as f32, pad as f32, w as f32, h as f32, radius)?;
    mask.fill_path(&path, FillRule::Winding, true, Transform::identity());

    let mut alpha = mask.data().to_vec();
    if blur_radius > 0 {
        box_blur_alpha(&mut alpha, sw as usize, sh as usize, blur_radius as usize);
    }

    let mut shadow = Pixmap::new(sw, sh)?;
    for (px, a) in shadow.pixels_mut().iter_mut().zip(alpha) {
        let scaled = ((u16::from(a) * u16::from(opacity) + 127) / 255) as u8;
        if scaled > 0
            && let Some(c) = PremultipliedColorU8::from_rgba(0, 0, 0, scaled)
        {
            *px = c;
        }
    }
    Some((shadow, pad))
}

/// Composite a card and optional precomputed soft shadow at a rotated center position.
pub struct CardPlacement {
    pub center_x: f32,
    pub center_y: f32,
    pub angle_deg: f32,
    pub opacity: f32,
    pub shadow_offset: (f32, f32),
}

pub fn draw_transformed_card(
    canvas: &mut Pixmap,
    card: &Pixmap,
    shadow: Option<(&Pixmap, u32)>,
    placement: &CardPlacement,
) {
    let cw = card.width() as f32;
    let ch = card.height() as f32;
    let paint = PixmapPaint {
        opacity: placement.opacity.clamp(0.0, 1.0),
        blend_mode: BlendMode::SourceOver,
        quality: FilterQuality::Bilinear,
    };

    if let Some((shadow_pixmap, pad)) = shadow {
        let half_sw = cw * 0.5 + pad as f32;
        let half_sh = ch * 0.5 + pad as f32;
        let shadow_transform = Transform::from_translate(
            placement.center_x + placement.shadow_offset.0,
            placement.center_y + placement.shadow_offset.1,
        )
        .pre_rotate(placement.angle_deg)
        .pre_translate(-half_sw, -half_sh);
        canvas.draw_pixmap(0, 0, shadow_pixmap.as_ref(), &paint, shadow_transform, None);
    }

    let card_transform = Transform::from_translate(placement.center_x, placement.center_y)
        .pre_rotate(placement.angle_deg)
        .pre_translate(-cw * 0.5, -ch * 0.5);
    canvas.draw_pixmap(0, 0, card.as_ref(), &paint, card_transform, None);
}

/// Fast 3-pass separable O(W*H) box blur across all 4 premultiplied RGBA planes of a `Pixmap`.
pub fn box_blur_pixmap(pixmap: &mut Pixmap, radius: usize) {
    let w = pixmap.width() as usize;
    let h = pixmap.height() as usize;
    let len = w.saturating_mul(h);
    if radius == 0 || w < 2 || h < 2 || len == 0 {
        return;
    }
    let mut r_plane = Vec::with_capacity(len);
    let mut g_plane = Vec::with_capacity(len);
    let mut b_plane = Vec::with_capacity(len);
    let mut a_plane = Vec::with_capacity(len);
    for px in pixmap.pixels() {
        r_plane.push(px.red());
        g_plane.push(px.green());
        b_plane.push(px.blue());
        a_plane.push(px.alpha());
    }
    box_blur_alpha(&mut r_plane, w, h, radius);
    box_blur_alpha(&mut g_plane, w, h, radius);
    box_blur_alpha(&mut b_plane, w, h, radius);
    box_blur_alpha(&mut a_plane, w, h, radius);

    for (idx, px) in pixmap.pixels_mut().iter_mut().enumerate() {
        let a = a_plane[idx];
        let r = r_plane[idx].min(a);
        let g = g_plane[idx].min(a);
        let b = b_plane[idx].min(a);
        if let Some(c) = PremultipliedColorU8::from_rgba(r, g, b, a) {
            *px = c;
        }
    }
}

/// Fast 3-pass separable O(W*H) box blur on an 8-bit alpha plane (approximates Gaussian).
pub fn box_blur_alpha(buf: &mut [u8], width: usize, height: usize, radius: usize) {
    if radius == 0 || width < 2 || height < 2 || buf.len() < width * height {
        return;
    }
    let r = radius.min(width.min(height) / 2).max(1);
    let mut scratch = vec![0u8; width * height];
    for _ in 0..3 {
        blur_horizontal(buf, &mut scratch, width, height, r);
        blur_vertical(&scratch, buf, width, height, r);
    }
}

fn blur_horizontal(src: &[u8], dst: &mut [u8], width: usize, height: usize, radius: usize) {
    let window = (radius * 2 + 1) as u32;
    let half = window / 2;
    for y in 0..height {
        let row = y * width;
        let mut acc: u32 = u32::from(src[row]) * (radius as u32 + 1);
        for dx in 1..=radius {
            acc += u32::from(src[row + dx.min(width - 1)]);
        }
        for x in 0..width {
            dst[row + x] = ((acc + half) / window) as u8;
            let remove_idx = x.saturating_sub(radius);
            let add_idx = (x + radius + 1).min(width - 1);
            acc = acc + u32::from(src[row + add_idx]) - u32::from(src[row + remove_idx]);
        }
    }
}

fn blur_vertical(src: &[u8], dst: &mut [u8], width: usize, height: usize, radius: usize) {
    let window = (radius * 2 + 1) as u32;
    let half = window / 2;
    for x in 0..width {
        let mut acc: u32 = u32::from(src[x]) * (radius as u32 + 1);
        for dy in 1..=radius {
            acc += u32::from(src[dy.min(height - 1) * width + x]);
        }
        for y in 0..height {
            dst[y * width + x] = ((acc + half) / window) as u8;
            let remove_y = y.saturating_sub(radius);
            let add_y = (y + radius + 1).min(height - 1);
            acc = acc + u32::from(src[add_y * width + x]) - u32::from(src[remove_y * width + x]);
        }
    }
}

struct PreparedTextLayout {
    lines: Vec<String>,
    line_widths: Vec<f32>,
    font_size: f32,
    ascent: f32,
    line_step: f32,
    total_width: f32,
    total_height: f32,
}

pub struct PreparedTextBlock<'a> {
    stack: FontFaceStack<'a>,
    layout: Option<PreparedTextLayout>,
    style: &'a TextStyle,
    pub metrics: TextBlockMetrics,
}

pub fn prepare_text_block<'a>(
    text: &str,
    fonts: &'a [CoverFontBytes],
    style: &'a TextStyle,
) -> PreparedTextBlock<'a> {
    let stack = FontFaceStack::parse(fonts);
    let layout = prepare_text_layout(text, &stack, style);
    let metrics = match &layout {
        Some(layout) => TextBlockMetrics {
            width: layout.total_width,
            height: layout.total_height,
            font_size: layout.font_size,
            line_count: layout.lines.len(),
        },
        None => TextBlockMetrics {
            width: 0.0,
            height: 0.0,
            font_size: style.font_size,
            line_count: 0,
        },
    };
    PreparedTextBlock {
        stack,
        layout,
        style,
        metrics,
    }
}

impl PreparedTextBlock<'_> {
    pub fn draw(&self, canvas: &mut Pixmap, anchor_x: f32, top_y: f32) {
        let Some(layout) = &self.layout else { return };
        let style = self.style;
        let glyph_paths = build_layout_glyph_paths(layout, &self.stack, anchor_x, top_y, style);
        if !glyph_paths.is_empty() && style.shadow_color[3] > 0 {
            draw_dual_optical_text_shadow(canvas, &glyph_paths, style, layout.font_size);
        }
        if style.color[3] > 0 {
            let mut paint = Paint::default();
            paint.set_color(Color::from_rgba8(
                style.color[0],
                style.color[1],
                style.color[2],
                style.color[3],
            ));
            paint.anti_alias = true;
            for path in &glyph_paths {
                canvas.fill_path(path, &paint, FillRule::Winding, Transform::identity(), None);
            }
        }
    }
}

pub fn measure_text_block(
    text: &str,
    fonts: &[CoverFontBytes],
    style: &TextStyle,
) -> TextBlockMetrics {
    prepare_text_block(text, fonts, style).metrics
}

pub fn draw_text_block(
    canvas: &mut Pixmap,
    text: &str,
    fonts: &[CoverFontBytes],
    anchor_x: f32,
    top_y: f32,
    style: &TextStyle,
) -> TextBlockMetrics {
    let block = prepare_text_block(text, fonts, style);
    block.draw(canvas, anchor_x, top_y);
    block.metrics
}

fn prepare_text_layout(
    text: &str,
    stack: &FontFaceStack<'_>,
    style: &TextStyle,
) -> Option<PreparedTextLayout> {
    let cleaned: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if cleaned.is_empty() || stack.is_empty() || style.max_width <= 1.0 {
        return None;
    }

    let max_lines = style.max_lines.max(1);
    let mut font_size = style.font_size.max(8.0);
    let min_size = style.min_font_size.clamp(8.0, font_size);

    // Keep short <=4-char CJK phrases on a single punchy horizontal line when a mild
    // scale adjustment (>= 0.80x) avoids an awkward 2x2 line split.
    let single_width = measure_line_width(&cleaned, stack, font_size, style.tracking);
    if max_lines >= 2
        && single_width > style.max_width
        && !cleaned.contains(' ')
        && cleaned.chars().count() <= 4
    {
        let fit_ratio = style.max_width / single_width;
        if fit_ratio >= 0.80 {
            font_size = (font_size * fit_ratio * 0.995).max(min_size);
        }
    }

    let (mut lines, mut line_widths, mut widest) = layout_and_measure_lines(
        &cleaned,
        stack,
        font_size,
        style.tracking,
        style.max_width,
        max_lines,
    );

    if widest > style.max_width && font_size > min_size {
        let ratio = (style.max_width / widest).clamp(0.35, 1.0);
        font_size = (font_size * ratio).max(min_size);
        (lines, line_widths, widest) = layout_and_measure_lines(
            &cleaned,
            stack,
            font_size,
            style.tracking,
            style.max_width,
            max_lines,
        );
    }

    if widest > style.max_width {
        for line in &mut lines {
            if measure_line_width(line, stack, font_size, style.tracking) > style.max_width {
                *line = truncate_line_with_ellipsis(
                    line,
                    stack,
                    font_size,
                    style.tracking,
                    style.max_width,
                );
            }
        }
        line_widths = lines
            .iter()
            .map(|line| measure_line_width(line, stack, font_size, style.tracking))
            .collect();
        widest = line_widths.iter().copied().fold(0.0_f32, f32::max);
    }

    let (ascent, descent) = stack.primary_line_metrics(font_size);
    let base_line_height = (ascent - descent).max(font_size);
    let line_step = base_line_height * style.line_height_factor.max(1.0);
    let total_height = if lines.len() <= 1 {
        base_line_height
    } else {
        base_line_height + line_step * (lines.len() - 1) as f32
    };

    Some(PreparedTextLayout {
        lines,
        line_widths,
        font_size,
        ascent,
        line_step,
        total_width: widest,
        total_height,
    })
}

fn layout_and_measure_lines(
    text: &str,
    stack: &FontFaceStack<'_>,
    font_size: f32,
    tracking: f32,
    max_width: f32,
    max_lines: usize,
) -> (Vec<String>, Vec<f32>, f32) {
    let lines = layout_lines(text, stack, font_size, tracking, max_width, max_lines);
    let line_widths: Vec<f32> = lines
        .iter()
        .map(|line| measure_line_width(line, stack, font_size, tracking))
        .collect();
    let widest = line_widths.iter().copied().fold(0.0_f32, f32::max);
    (lines, line_widths, widest)
}

fn layout_lines(
    text: &str,
    stack: &FontFaceStack<'_>,
    font_size: f32,
    tracking: f32,
    max_width: f32,
    max_lines: usize,
) -> Vec<String> {
    if max_lines <= 1 || measure_line_width(text, stack, font_size, tracking) <= max_width {
        return vec![text.to_string()];
    }

    // Prefer a balanced 2-line split at spaces for Latin/mixed titles, or near the
    // visual midpoint for CJK titles without spaces.
    if text.contains(' ')
        && let Some((first, second)) = split_balanced_words(text, stack, font_size, tracking)
    {
        return vec![first, second];
    }

    let chars: Vec<char> = text.chars().collect();
    if chars.len() >= 4 {
        let mid = chars.len().div_ceil(2);
        let first: String = chars[..mid].iter().collect();
        let second: String = chars[mid..].iter().collect();
        if !first.is_empty() && !second.is_empty() {
            return vec![first, second];
        }
    }

    vec![text.to_string()]
}

fn split_balanced_words(
    text: &str,
    stack: &FontFaceStack<'_>,
    font_size: f32,
    tracking: f32,
) -> Option<(String, String)> {
    let words: Vec<&str> = text.split(' ').collect();
    if words.len() < 2 {
        return None;
    }
    let mut best: Option<(f32, String, String)> = None;
    for split_idx in 1..words.len() {
        let left = words[..split_idx].join(" ");
        let right = words[split_idx..].join(" ");
        let w_left = measure_line_width(&left, stack, font_size, tracking);
        let w_right = measure_line_width(&right, stack, font_size, tracking);
        let penalty = w_left.max(w_right) + (w_left - w_right).abs() * 0.25;
        if best.as_ref().is_none_or(|(best_p, _, _)| penalty < *best_p) {
            best = Some((penalty, left, right));
        }
    }
    best.map(|(_, l, r)| (l, r))
}

fn truncate_line_with_ellipsis(
    line: &str,
    stack: &FontFaceStack<'_>,
    font_size: f32,
    tracking: f32,
    max_width: f32,
) -> String {
    let mut chars: Vec<char> = line.chars().collect();
    while chars.len() > 1 {
        chars.pop();
        let mut candidate: String = chars.iter().collect();
        candidate = candidate.trim_end().to_string();
        candidate.push('…');
        if measure_line_width(&candidate, stack, font_size, tracking) <= max_width {
            return candidate;
        }
    }
    "…".to_string()
}

fn measure_line_width(line: &str, stack: &FontFaceStack<'_>, font_size: f32, tracking: f32) -> f32 {
    let mut pen_x = 0.0_f32;
    let mut prev: Option<(usize, GlyphId)> = None;
    let char_count = line.chars().count();
    for (idx, ch) in line.chars().enumerate() {
        let Some(resolved) = stack.resolve_glyph(ch) else {
            continue;
        };
        if let (Some((prev_font_idx, prev_gid)), Some(curr_gid)) = (prev, resolved.glyph_id)
            && prev_font_idx == resolved.font_index
        {
            pen_x += glyph_pair_kerning(resolved.face, prev_gid, curr_gid, font_size);
        }
        pen_x += glyph_advance_width(resolved.face, resolved.glyph_id, ch, font_size);
        if idx + 1 < char_count {
            pen_x += tracking;
        }
        prev = resolved.glyph_id.map(|gid| (resolved.font_index, gid));
    }
    pen_x.max(0.0)
}

fn build_layout_glyph_paths(
    layout: &PreparedTextLayout,
    stack: &FontFaceStack<'_>,
    anchor_x: f32,
    top_y: f32,
    style: &TextStyle,
) -> Vec<Path> {
    let mut paths = Vec::new();
    for (line_idx, (line, &line_width)) in layout
        .lines
        .iter()
        .zip(layout.line_widths.iter())
        .enumerate()
    {
        let start_x = match style.align {
            TextAlign::Left => anchor_x,
            TextAlign::Center => anchor_x - line_width * 0.5,
        };
        let baseline_y = top_y + layout.ascent + line_idx as f32 * layout.line_step;
        let mut pen_x = start_x;
        let mut prev: Option<(usize, GlyphId)> = None;
        let char_count = line.chars().count();

        for (char_idx, ch) in line.chars().enumerate() {
            let Some(resolved) = stack.resolve_glyph(ch) else {
                continue;
            };
            if let (Some((prev_font_idx, prev_gid)), Some(curr_gid)) = (prev, resolved.glyph_id)
                && prev_font_idx == resolved.font_index
            {
                pen_x += glyph_pair_kerning(resolved.face, prev_gid, curr_gid, layout.font_size);
            }
            if !ch.is_whitespace()
                && let Some(gid) = resolved.glyph_id
                && let Some(path) =
                    outline_glyph_path(resolved.face, gid, pen_x, baseline_y, layout.font_size)
            {
                paths.push(path);
            }
            pen_x += glyph_advance_width(resolved.face, resolved.glyph_id, ch, layout.font_size);
            if char_idx + 1 < char_count {
                pen_x += style.tracking;
            }
            prev = resolved.glyph_id.map(|gid| (resolved.font_index, gid));
        }
    }
    paths
}

fn draw_dual_optical_text_shadow(
    canvas: &mut Pixmap,
    glyph_paths: &[Path],
    style: &TextStyle,
    resolved_font_size: f32,
) {
    // Pass 1: Wide soft ambient shadow halo separating white glyphs from luminous backgrounds.
    let ambient_blur = style.shadow_blur.saturating_add(5);
    let ambient_offset = (style.shadow_offset.0, style.shadow_offset.1 + 3.0);
    draw_text_shadow_pass(
        canvas,
        glyph_paths,
        style.shadow_color,
        ambient_offset,
        ambient_blur,
    );

    // Pass 2: Tight crisp contact shadow anchoring glyph edges with 3D optical lift.
    let (contact_alpha, contact_offset, contact_blur) = if resolved_font_size >= 60.0 {
        (185u8, (0.0_f32, 4.0_f32), 2u32)
    } else {
        (style.shadow_color[3].max(150), (0.0_f32, 2.5_f32), 1u32)
    };
    draw_text_shadow_pass(
        canvas,
        glyph_paths,
        [0, 0, 0, contact_alpha],
        contact_offset,
        contact_blur,
    );
}

struct ShadowRegion {
    origin_x: i32,
    origin_y: i32,
    width: u32,
    height: u32,
}

fn compute_shadow_region(
    canvas_w: u32,
    canvas_h: u32,
    paths: &[Path],
    shadow_offset: (f32, f32),
    shadow_blur: u32,
) -> Option<ShadowRegion> {
    let cw = i32::try_from(canvas_w).ok()?;
    let ch = i32::try_from(canvas_h).ok()?;
    let pad = i32::try_from(shadow_blur.saturating_mul(2).saturating_add(4)).ok()?;

    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    for path in paths {
        let b = path.bounds();
        min_x = min_x.min(b.left() + shadow_offset.0);
        min_y = min_y.min(b.top() + shadow_offset.1);
        max_x = max_x.max(b.right() + shadow_offset.0);
        max_y = max_y.max(b.bottom() + shadow_offset.1);
    }
    if !min_x.is_finite() || !min_y.is_finite() || !max_x.is_finite() || !max_y.is_finite() {
        return None;
    }

    let ix0 = (min_x.floor() as i32).max(-pad);
    let iy0 = (min_y.floor() as i32).max(-pad);
    let ix1 = (max_x.ceil() as i32).min(cw.saturating_add(pad));
    let iy1 = (max_y.ceil() as i32).min(ch.saturating_add(pad));
    if ix0 >= ix1 || iy0 >= iy1 {
        return None;
    }

    let origin_x = ix0.saturating_sub(pad);
    let origin_y = iy0.saturating_sub(pad);
    let width = u32::try_from(
        ix1.saturating_sub(ix0)
            .saturating_add(pad.saturating_mul(2)),
    )
    .ok()?;
    let height = u32::try_from(
        iy1.saturating_sub(iy0)
            .saturating_add(pad.saturating_mul(2)),
    )
    .ok()?;
    if width == 0 || height == 0 || u64::from(width) * u64::from(height) > 8_000_000 {
        return None;
    }

    Some(ShadowRegion {
        origin_x,
        origin_y,
        width,
        height,
    })
}

fn draw_text_shadow_pass(
    canvas: &mut Pixmap,
    glyph_paths: &[Path],
    shadow_color: [u8; 4],
    shadow_offset: (f32, f32),
    shadow_blur: u32,
) {
    let [sr, sg, sb, sa] = shadow_color;
    if sa == 0 {
        return;
    }
    let Some(region) = compute_shadow_region(
        canvas.width(),
        canvas.height(),
        glyph_paths,
        shadow_offset,
        shadow_blur,
    ) else {
        return;
    };

    let Some(mut mask) = Mask::new(region.width, region.height) else {
        return;
    };
    let transform = Transform::from_translate(
        shadow_offset.0 - region.origin_x as f32,
        shadow_offset.1 - region.origin_y as f32,
    );
    for path in glyph_paths {
        mask.fill_path(path, FillRule::Winding, true, transform);
    }

    let mut alpha = mask.data().to_vec();
    if shadow_blur > 0 {
        box_blur_alpha(
            &mut alpha,
            region.width as usize,
            region.height as usize,
            shadow_blur as usize,
        );
    }

    let Some(mut shadow_pm) = Pixmap::new(region.width, region.height) else {
        return;
    };
    for (px, cov) in shadow_pm.pixels_mut().iter_mut().zip(alpha) {
        let scaled_a = ((u32::from(cov) * u32::from(sa) + 127) / 255) as u8;
        if scaled_a > 0 {
            *px = ColorU8::from_rgba(sr, sg, sb, scaled_a).premultiply();
        }
    }

    canvas.draw_pixmap(
        region.origin_x,
        region.origin_y,
        shadow_pm.as_ref(),
        &PixmapPaint::default(),
        Transform::identity(),
        None,
    );
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::cover_generator::fonts::test_support::build_test_ttf_bytes;
    use crate::cover_generator::palette::derive_palette;
    use image::{Rgb, RgbImage};

    fn sample_text_style(max_width: f32, max_lines: usize) -> TextStyle {
        TextStyle {
            font_size: 48.0,
            min_font_size: 20.0,
            tracking: 2.0,
            color: [255, 255, 255, 255],
            shadow_color: [0, 0, 0, 160],
            shadow_offset: (0.0, 4.0),
            shadow_blur: 5,
            max_width,
            max_lines,
            line_height_factor: 1.15,
            align: TextAlign::Left,
        }
    }

    #[test]
    fn box_blur_spreads_alpha_smoothly_without_panicking() {
        let mut buf = vec![0u8; 32 * 32];
        for y in 10..22 {
            for x in 10..22 {
                buf[y * 32 + x] = 255;
            }
        }
        box_blur_alpha(&mut buf, 32, 32, 3);
        assert!(buf[16 * 32 + 16] > 200);
        assert!(buf[8 * 32 + 16] > 0 && buf[8 * 32 + 16] < 200);
        assert_eq!(buf[0], 0);
    }

    #[test]
    fn rounded_card_and_shadow_composite_cleanly() {
        let mut canvas = Pixmap::new(320, 240).unwrap();
        let palette = derive_palette([24, 34, 53]);
        let poster = DynamicImage::ImageRgb8(RgbImage::from_fn(200, 300, |x, y| {
            Rgb([(x % 255) as u8, (y % 255) as u8, 180])
        }));
        fill_poster_aura_backdrop(
            &mut canvas,
            &palette,
            std::slice::from_ref(&poster),
            (200.0, 120.0),
            180.0,
        );

        let card = build_rounded_card(&poster, 100, 150, 14.0, 64).unwrap();
        let (shadow, pad) = build_card_shadow(100, 150, 14.0, 10, 140).unwrap();
        draw_transformed_card(
            &mut canvas,
            &card,
            Some((&shadow, pad)),
            &CardPlacement {
                center_x: 160.0,
                center_y: 120.0,
                angle_deg: -12.0,
                opacity: 1.0,
                shadow_offset: (6.0, 10.0),
            },
        );

        let center_px = canvas.pixels()[120 * 320 + 160].demultiply();
        assert!(center_px.blue() > 120);
    }

    #[test]
    fn draw_text_block_handles_empty_fonts_without_panicking() {
        let mut canvas = Pixmap::new(200, 100).unwrap();
        let style = sample_text_style(180.0, 2);
        let metrics = draw_text_block(&mut canvas, "华语电影", &[], 10.0, 20.0, &style);
        assert_eq!(metrics.line_count, 0);
    }

    #[test]
    fn vector_text_renders_antialiased_pixels_with_shadow_kerning_and_fallback() {
        let latin_font: CoverFontBytes = Arc::from(
            build_test_ttf_bytes(
                &[(' ', 300), ('A', 600), ('V', 600), ('…', 600)],
                &[('A', 'V', -120)],
            )
            .into_boxed_slice(),
        );
        let cjk_font: CoverFontBytes =
            Arc::from(build_test_ttf_bytes(&[('华', 1000), ('语', 1000)], &[]).into_boxed_slice());
        let fonts = vec![latin_font, cjk_font];
        let style = sample_text_style(520.0, 2);

        // Negative kerning makes "AV" narrower than "AA".
        let m_av = measure_text_block("AV", &fonts, &style);
        let m_aa = measure_text_block("AA", &fonts, &style);
        assert!(m_av.width > 0.0 && m_av.width < m_aa.width);

        // Render mixed Latin + whitespace + CJK fallback + missing emoji cleanly.
        let mut canvas = Pixmap::new(560, 140).unwrap();
        let rendered = draw_text_block(&mut canvas, "AV 华语 🚀", &fonts, 16.0, 20.0, &style);
        assert_eq!(rendered.line_count, 1);
        assert!(rendered.width > m_av.width);
        assert!(rendered.height >= style.font_size);

        let mut opaque_white = 0usize;
        let mut partial_alpha = 0usize;
        for px in canvas.pixels() {
            let a = px.alpha();
            if a == 255 && px.red() > 240 && px.green() > 240 && px.blue() > 240 {
                opaque_white += 1;
            } else if a > 0 && a < 255 {
                partial_alpha += 1;
            }
        }
        assert!(
            opaque_white > 100,
            "expected solid glyph interior pixels, got {opaque_white}"
        );
        assert!(
            partial_alpha > 40,
            "expected anti-aliased edge and blurred shadow pixels, got {partial_alpha}"
        );
    }

    #[test]
    fn vector_text_wrapping_ellipsis_and_whitespace_behave_cleanly() {
        let font: CoverFontBytes = Arc::from(
            build_test_ttf_bytes(
                &[
                    (' ', 300),
                    ('A', 600),
                    ('B', 600),
                    ('C', 600),
                    ('D', 600),
                    ('…', 600),
                ],
                &[],
            )
            .into_boxed_slice(),
        );
        let fonts = vec![font];

        // Balanced 2-line word wrap when single line exceeds max_width.
        let wrap_style = sample_text_style(160.0, 2);
        let wrapped = measure_text_block("ABCD ABCD ABCD", &fonts, &wrap_style);
        assert_eq!(wrapped.line_count, 2);
        assert!(wrapped.width <= wrap_style.max_width);

        // Single-line ellipsis truncation when even min_font_size exceeds narrow max_width.
        let mut narrow_style = sample_text_style(48.0, 1);
        narrow_style.min_font_size = 32.0;
        let mut canvas = Pixmap::new(120, 80).unwrap();
        let truncated = draw_text_block(
            &mut canvas,
            "ABCD ABCD ABCD",
            &fonts,
            8.0,
            12.0,
            &narrow_style,
        );
        assert_eq!(truncated.line_count, 1);
        assert!(truncated.width <= narrow_style.max_width);

        // Pure whitespace and unmapped outline-less characters never panic or draw stray pixels.
        let mut blank_canvas = Pixmap::new(120, 80).unwrap();
        let ws_metrics = draw_text_block(
            &mut blank_canvas,
            "   \t\n  ",
            &fonts,
            8.0,
            12.0,
            &wrap_style,
        );
        assert_eq!(ws_metrics.line_count, 0);
        let zwsp_metrics = draw_text_block(
            &mut blank_canvas,
            "\u{200B}",
            &fonts,
            8.0,
            12.0,
            &wrap_style,
        );
        assert_eq!(zwsp_metrics.line_count, 1);
        assert!(blank_canvas.pixels().iter().all(|px| px.alpha() == 0));
    }
}
