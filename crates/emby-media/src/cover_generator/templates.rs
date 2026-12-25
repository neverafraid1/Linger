//! Cover layout templates for both Landscape 16:9 (1920x1080) and Portrait 2:3 (1000x1500).

use emby_core::cover_generator::{CoverAspectRatio, CoverTemplate};
use image::DynamicImage;
use tiny_skia::{BlendMode, Color, FilterQuality, GradientStop, Pixmap, PixmapPaint, Transform};

use super::draw::{
    CardPlacement, TextAlign, TextStyle, build_card_shadow, build_rounded_card, draw_text_block,
    draw_transformed_card, fill_cinematic_backdrop, fill_linear_gradient, fill_radial_gradient,
    fill_rounded_rect, measure_text_block, resize_cover_pixmap, rgba, stroke_rounded_rect,
};
use super::fonts::LoadedCoverFonts;
use super::palette::CoverPalette;

pub struct DecodedPoster {
    pub image: DynamicImage,
    pub is_backdrop: bool,
}

pub struct TemplateRenderContext<'a> {
    pub title: &'a str,
    pub subtitle: &'a str,
    pub palette: &'a CoverPalette,
    pub fonts: &'a LoadedCoverFonts,
    pub posters: &'a [DecodedPoster],
}

pub fn render_template(
    canvas: &mut Pixmap,
    template: CoverTemplate,
    aspect_ratio: CoverAspectRatio,
    ctx: &TemplateRenderContext<'_>,
) {
    match (template, aspect_ratio) {
        (CoverTemplate::DiagonalCollage, CoverAspectRatio::Landscape16x9) => {
            render_diagonal_collage_landscape(canvas, ctx);
        }
        (CoverTemplate::DiagonalCollage, CoverAspectRatio::Portrait2x3) => {
            render_diagonal_collage_portrait(canvas, ctx);
        }
        (CoverTemplate::LayeredFan, CoverAspectRatio::Landscape16x9) => {
            render_layered_fan_landscape(canvas, ctx);
        }
        (CoverTemplate::LayeredFan, CoverAspectRatio::Portrait2x3) => {
            render_layered_fan_portrait(canvas, ctx);
        }
        (CoverTemplate::HeroBackdrop, CoverAspectRatio::Landscape16x9) => {
            render_hero_backdrop_landscape(canvas, ctx);
        }
        (CoverTemplate::HeroBackdrop, CoverAspectRatio::Portrait2x3) => {
            render_hero_backdrop_portrait(canvas, ctx);
        }
        (CoverTemplate::GridCollage, CoverAspectRatio::Landscape16x9) => {
            render_grid_collage_landscape(canvas, ctx);
        }
        (CoverTemplate::GridCollage, CoverAspectRatio::Portrait2x3) => {
            render_grid_collage_portrait(canvas, ctx);
        }
    }
}

// =============================================================================
// Template 1: DiagonalCollage
// =============================================================================

fn render_diagonal_collage_landscape(canvas: &mut Pixmap, ctx: &TemplateRenderContext<'_>) {
    fill_cinematic_backdrop(canvas, ctx.palette, (1320.0, 520.0), 820.0);

    let card_w = 272u32;
    let card_h = 408u32;
    let radius = 18.0;
    let gap = 26.0;
    let angle_deg = -16.0_f32;
    let origin = (1380.0_f32, 540.0_f32);

    if ctx.posters.is_empty() {
        draw_empty_diagonal_motif(
            canvas,
            ctx.palette,
            origin,
            card_w,
            card_h,
            radius,
            angle_deg,
        );
    } else {
        draw_tilted_grid(
            canvas,
            ctx.posters,
            TiltedGridSpec {
                origin,
                card_w,
                card_h,
                radius,
                gap,
                angle_deg,
                col_stagger: 46.0,
                shadow_blur: 18,
                shadow_opacity: 130,
                shadow_offset: (10.0, 16.0),
                border_alpha: 42,
            },
        );
    }

    // Smooth left-to-right dark scrim anchoring the editorial typography zone.
    fill_linear_gradient(
        canvas,
        (0.0, 0.0),
        (1340.0, 0.0),
        vec![
            GradientStop::new(0.0, rgba(ctx.palette.deep, 250)),
            GradientStop::new(0.40, rgba(ctx.palette.deep, 236)),
            GradientStop::new(0.66, rgba(ctx.palette.base, 155)),
            GradientStop::new(0.86, rgba(ctx.palette.deep, 38)),
            GradientStop::new(1.0, rgba(ctx.palette.deep, 0)),
        ],
    );

    draw_left_centered_typography(
        canvas,
        ctx,
        LeftTypographySpec {
            left_x: 112.0,
            center_y: 540.0,
            max_width: 760.0,
            title_size: 114.0,
            title_min_size: 62.0,
            subtitle_size: 30.0,
            subtitle_tracking: 7.5,
            accent_width: 78.0,
        },
    );
}

fn render_diagonal_collage_portrait(canvas: &mut Pixmap, ctx: &TemplateRenderContext<'_>) {
    fill_cinematic_backdrop(canvas, ctx.palette, (520.0, 440.0), 680.0);

    let card_w = 248u32;
    let card_h = 372u32;
    let radius = 16.0;
    let gap = 22.0;
    let angle_deg = -14.0_f32;
    let origin = (520.0_f32, 460.0_f32);

    if ctx.posters.is_empty() {
        draw_empty_diagonal_motif(
            canvas,
            ctx.palette,
            origin,
            card_w,
            card_h,
            radius,
            angle_deg,
        );
    } else {
        draw_tilted_grid(
            canvas,
            ctx.posters,
            TiltedGridSpec {
                origin,
                card_w,
                card_h,
                radius,
                gap,
                angle_deg,
                col_stagger: 36.0,
                shadow_blur: 16,
                shadow_opacity: 130,
                shadow_offset: (8.0, 14.0),
                border_alpha: 42,
            },
        );
    }

    // Smooth bottom-to-top dark scrim.
    fill_linear_gradient(
        canvas,
        (0.0, 1500.0),
        (0.0, 420.0),
        vec![
            GradientStop::new(0.0, rgba(ctx.palette.deep, 255)),
            GradientStop::new(0.32, rgba(ctx.palette.deep, 245)),
            GradientStop::new(0.58, rgba(ctx.palette.base, 170)),
            GradientStop::new(0.82, rgba(ctx.palette.deep, 42)),
            GradientStop::new(1.0, rgba(ctx.palette.deep, 0)),
        ],
    );

    draw_bottom_typography(
        canvas,
        ctx,
        BottomTypographySpec {
            left_x: 76.0,
            bottom_y: 1396.0,
            max_width: 848.0,
            title_size: 96.0,
            title_min_size: 56.0,
            subtitle_size: 26.0,
            subtitle_tracking: 6.5,
            accent_width: 72.0,
            accent_above: false,
        },
    );
}

// =============================================================================
// Template 2: LayeredFan
// =============================================================================

fn render_layered_fan_landscape(canvas: &mut Pixmap, ctx: &TemplateRenderContext<'_>) {
    fill_cinematic_backdrop(canvas, ctx.palette, (1330.0, 540.0), 720.0);

    // Subtle radial spotlight behind the fanned hero cards.
    fill_radial_gradient(
        canvas,
        (1330.0, 520.0),
        560.0,
        vec![
            GradientStop::new(0.0, rgba(ctx.palette.accent, 64)),
            GradientStop::new(0.55, rgba(ctx.palette.highlight, 36)),
            GradientStop::new(1.0, rgba(ctx.palette.highlight, 0)),
        ],
    );

    draw_fan_trio(
        canvas,
        ctx.posters,
        ctx.palette,
        FanTrioSpec {
            left_center: (1135.0, 565.0),
            right_center: (1525.0, 565.0),
            hero_center: (1330.0, 520.0),
            side_size: (356, 534),
            hero_size: (412, 618),
            side_radius: 20.0,
            hero_radius: 22.0,
            angle_deg: 11.0,
        },
    );

    // Light left edge scrim keeps typography razor-sharp.
    fill_linear_gradient(
        canvas,
        (0.0, 0.0),
        (920.0, 0.0),
        vec![
            GradientStop::new(0.0, rgba(ctx.palette.deep, 215)),
            GradientStop::new(0.62, rgba(ctx.palette.deep, 115)),
            GradientStop::new(1.0, rgba(ctx.palette.deep, 0)),
        ],
    );

    draw_left_centered_typography(
        canvas,
        ctx,
        LeftTypographySpec {
            left_x: 112.0,
            center_y: 540.0,
            max_width: 740.0,
            title_size: 112.0,
            title_min_size: 62.0,
            subtitle_size: 29.0,
            subtitle_tracking: 7.0,
            accent_width: 76.0,
        },
    );
}

fn render_layered_fan_portrait(canvas: &mut Pixmap, ctx: &TemplateRenderContext<'_>) {
    fill_cinematic_backdrop(canvas, ctx.palette, (500.0, 520.0), 600.0);

    fill_radial_gradient(
        canvas,
        (500.0, 520.0),
        480.0,
        vec![
            GradientStop::new(0.0, rgba(ctx.palette.accent, 66)),
            GradientStop::new(0.55, rgba(ctx.palette.highlight, 34)),
            GradientStop::new(1.0, rgba(ctx.palette.highlight, 0)),
        ],
    );

    draw_fan_trio(
        canvas,
        ctx.posters,
        ctx.palette,
        FanTrioSpec {
            left_center: (316.0, 565.0),
            right_center: (684.0, 565.0),
            hero_center: (500.0, 515.0),
            side_size: (316, 474),
            hero_size: (372, 558),
            side_radius: 18.0,
            hero_radius: 20.0,
            angle_deg: 11.0,
        },
    );

    fill_linear_gradient(
        canvas,
        (0.0, 1500.0),
        (0.0, 780.0),
        vec![
            GradientStop::new(0.0, rgba(ctx.palette.deep, 250)),
            GradientStop::new(0.45, rgba(ctx.palette.deep, 210)),
            GradientStop::new(0.78, rgba(ctx.palette.deep, 75)),
            GradientStop::new(1.0, rgba(ctx.palette.deep, 0)),
        ],
    );

    draw_centered_bottom_typography(canvas, ctx, 500.0, 1384.0, 840.0);
}

// =============================================================================
// Template 3: HeroBackdrop
// =============================================================================

fn render_hero_backdrop_landscape(canvas: &mut Pixmap, ctx: &TemplateRenderContext<'_>) {
    draw_hero_backdrop_surface(canvas, ctx, (1180.0, 460.0), 1260.0);

    // Editorial bottom-up scrim.
    fill_linear_gradient(
        canvas,
        (0.0, 1080.0),
        (0.0, 320.0),
        vec![
            GradientStop::new(0.0, rgba(ctx.palette.deep, 248)),
            GradientStop::new(0.36, rgba(ctx.palette.deep, 185)),
            GradientStop::new(0.72, rgba(ctx.palette.deep, 54)),
            GradientStop::new(1.0, rgba(ctx.palette.deep, 0)),
        ],
    );

    // Editorial left-to-right scrim.
    fill_linear_gradient(
        canvas,
        (0.0, 0.0),
        (1140.0, 0.0),
        vec![
            GradientStop::new(0.0, rgba(ctx.palette.deep, 215)),
            GradientStop::new(0.48, rgba(ctx.palette.deep, 118)),
            GradientStop::new(1.0, rgba(ctx.palette.deep, 0)),
        ],
    );

    draw_bottom_typography(
        canvas,
        ctx,
        BottomTypographySpec {
            left_x: 112.0,
            bottom_y: 966.0,
            max_width: 1180.0,
            title_size: 116.0,
            title_min_size: 64.0,
            subtitle_size: 30.0,
            subtitle_tracking: 8.0,
            accent_width: 84.0,
            accent_above: true,
        },
    );
}

fn render_hero_backdrop_portrait(canvas: &mut Pixmap, ctx: &TemplateRenderContext<'_>) {
    draw_hero_backdrop_surface(canvas, ctx, (500.0, 480.0), 960.0);

    fill_linear_gradient(
        canvas,
        (0.0, 1500.0),
        (0.0, 500.0),
        vec![
            GradientStop::new(0.0, rgba(ctx.palette.deep, 252)),
            GradientStop::new(0.38, rgba(ctx.palette.deep, 224)),
            GradientStop::new(0.70, rgba(ctx.palette.deep, 96)),
            GradientStop::new(1.0, rgba(ctx.palette.deep, 0)),
        ],
    );

    draw_bottom_typography(
        canvas,
        ctx,
        BottomTypographySpec {
            left_x: 76.0,
            bottom_y: 1396.0,
            max_width: 848.0,
            title_size: 98.0,
            title_min_size: 56.0,
            subtitle_size: 26.0,
            subtitle_tracking: 7.0,
            accent_width: 76.0,
            accent_above: true,
        },
    );
}

fn draw_hero_backdrop_surface(
    canvas: &mut Pixmap,
    ctx: &TemplateRenderContext<'_>,
    vignette_center: (f32, f32),
    vignette_radius: f32,
) {
    let w = canvas.width();
    let h = canvas.height();
    fill_cinematic_backdrop(canvas, ctx.palette, vignette_center, vignette_radius * 0.72);

    let chosen = ctx
        .posters
        .iter()
        .find(|p| p.is_backdrop)
        .or_else(|| ctx.posters.first());

    if let Some(hero) = chosen
        && let Some(resized) = resize_cover_pixmap(&hero.image, w, h, (0.5, 0.35))
    {
        canvas.draw_pixmap(
            0,
            0,
            resized.as_ref(),
            &PixmapPaint::default(),
            Transform::identity(),
            None,
        );
        // Subtle color-grading glaze tying artwork into the palette.
        fill_linear_gradient(
            canvas,
            (0.0, 0.0),
            (w as f32, h as f32),
            vec![
                GradientStop::new(0.0, rgba(ctx.palette.base, 42)),
                GradientStop::new(1.0, rgba(ctx.palette.deep, 68)),
            ],
        );
    }

    // Cinematic radial vignette.
    fill_radial_gradient(
        canvas,
        vignette_center,
        vignette_radius,
        vec![
            GradientStop::new(0.32, rgba(ctx.palette.deep, 0)),
            GradientStop::new(0.75, rgba(ctx.palette.deep, 78)),
            GradientStop::new(1.0, rgba(ctx.palette.deep, 175)),
        ],
    );
}

// =============================================================================
// Template 4: GridCollage
// =============================================================================

fn render_grid_collage_landscape(canvas: &mut Pixmap, ctx: &TemplateRenderContext<'_>) {
    fill_cinematic_backdrop(canvas, ctx.palette, (960.0, 420.0), 960.0);

    if ctx.posters.is_empty() {
        draw_empty_grid_motif(
            canvas,
            ctx.palette,
            StraightGridSpec {
                cols: 4,
                rows: 2,
                pad_x: 56.0,
                pad_y: 48.0,
                gap: 24.0,
                card_h_override: None,
                radius: 16.0,
                border_alpha: 0,
            },
        );
    } else if ctx.posters.len() <= 4 {
        draw_straight_grid(
            canvas,
            ctx.posters,
            StraightGridSpec {
                cols: 4,
                rows: 1,
                pad_x: 64.0,
                pad_y: 72.0,
                gap: 28.0,
                card_h_override: Some(640),
                radius: 18.0,
                border_alpha: 40,
            },
        );
    } else {
        draw_straight_grid(
            canvas,
            ctx.posters,
            StraightGridSpec {
                cols: 4,
                rows: 2,
                pad_x: 56.0,
                pad_y: 48.0,
                gap: 24.0,
                card_h_override: None,
                radius: 16.0,
                border_alpha: 36,
            },
        );
    }

    // Dark lower gradient overlay for clean lower-left typography.
    fill_linear_gradient(
        canvas,
        (0.0, 1080.0),
        (0.0, 420.0),
        vec![
            GradientStop::new(0.0, rgba(ctx.palette.deep, 252)),
            GradientStop::new(0.36, rgba(ctx.palette.deep, 222)),
            GradientStop::new(0.68, rgba(ctx.palette.deep, 86)),
            GradientStop::new(1.0, rgba(ctx.palette.deep, 0)),
        ],
    );

    draw_bottom_typography(
        canvas,
        ctx,
        BottomTypographySpec {
            left_x: 96.0,
            bottom_y: 984.0,
            max_width: 1180.0,
            title_size: 104.0,
            title_min_size: 58.0,
            subtitle_size: 28.0,
            subtitle_tracking: 7.0,
            accent_width: 72.0,
            accent_above: false,
        },
    );
}

fn render_grid_collage_portrait(canvas: &mut Pixmap, ctx: &TemplateRenderContext<'_>) {
    fill_cinematic_backdrop(canvas, ctx.palette, (500.0, 500.0), 760.0);

    if ctx.posters.is_empty() {
        draw_empty_grid_motif(
            canvas,
            ctx.palette,
            StraightGridSpec {
                cols: 2,
                rows: 3,
                pad_x: 48.0,
                pad_y: 48.0,
                gap: 22.0,
                card_h_override: None,
                radius: 16.0,
                border_alpha: 0,
            },
        );
    } else if ctx.posters.len() <= 4 {
        draw_straight_grid(
            canvas,
            ctx.posters,
            StraightGridSpec {
                cols: 2,
                rows: 2,
                pad_x: 52.0,
                pad_y: 56.0,
                gap: 24.0,
                card_h_override: Some(540),
                radius: 18.0,
                border_alpha: 40,
            },
        );
    } else {
        draw_straight_grid(
            canvas,
            ctx.posters,
            StraightGridSpec {
                cols: 2,
                rows: 3,
                pad_x: 48.0,
                pad_y: 48.0,
                gap: 22.0,
                card_h_override: None,
                radius: 16.0,
                border_alpha: 36,
            },
        );
    }

    fill_linear_gradient(
        canvas,
        (0.0, 1500.0),
        (0.0, 640.0),
        vec![
            GradientStop::new(0.0, rgba(ctx.palette.deep, 255)),
            GradientStop::new(0.34, rgba(ctx.palette.deep, 238)),
            GradientStop::new(0.66, rgba(ctx.palette.deep, 118)),
            GradientStop::new(1.0, rgba(ctx.palette.deep, 0)),
        ],
    );

    draw_bottom_typography(
        canvas,
        ctx,
        BottomTypographySpec {
            left_x: 76.0,
            bottom_y: 1404.0,
            max_width: 848.0,
            title_size: 92.0,
            title_min_size: 54.0,
            subtitle_size: 25.0,
            subtitle_tracking: 6.5,
            accent_width: 68.0,
            accent_above: false,
        },
    );
}

// =============================================================================
// Shared Geometry & Poster Arrangement Helpers
// =============================================================================

struct TiltedGridSpec {
    origin: (f32, f32),
    card_w: u32,
    card_h: u32,
    radius: f32,
    gap: f32,
    angle_deg: f32,
    col_stagger: f32,
    shadow_blur: u32,
    shadow_opacity: u8,
    shadow_offset: (f32, f32),
    border_alpha: u8,
}

fn draw_tilted_grid(canvas: &mut Pixmap, posters: &[DecodedPoster], spec: TiltedGridSpec) {
    let unique_count = posters.len().min(9);
    let cards: Vec<Pixmap> = posters
        .iter()
        .take(unique_count)
        .filter_map(|p| {
            build_rounded_card(
                &p.image,
                spec.card_w,
                spec.card_h,
                spec.radius,
                spec.border_alpha,
            )
        })
        .collect();
    if cards.is_empty() {
        return;
    }

    let shadow = build_card_shadow(
        spec.card_w,
        spec.card_h,
        spec.radius,
        spec.shadow_blur,
        spec.shadow_opacity,
    );
    let shadow_ref = shadow.as_ref().map(|(pm, pad)| (pm, *pad));

    let step_x = spec.card_w as f32 + spec.gap;
    let step_y = spec.card_h as f32 + spec.gap;
    let rad = spec.angle_deg.to_radians();
    let cos_a = rad.cos();
    let sin_a = rad.sin();

    let mut idx = 0usize;
    for row in 0..3 {
        for col in 0..3 {
            let local_x = (col as f32 - 1.0) * step_x;
            let local_y = (row as f32 - 1.0) * step_y + (col as f32 - 1.0) * spec.col_stagger;
            let cx = spec.origin.0 + local_x * cos_a - local_y * sin_a;
            let cy = spec.origin.1 + local_x * sin_a + local_y * cos_a;
            let card = &cards[idx % cards.len()];
            draw_transformed_card(
                canvas,
                card,
                shadow_ref,
                &CardPlacement {
                    center_x: cx,
                    center_y: cy,
                    angle_deg: spec.angle_deg,
                    opacity: 1.0,
                    shadow_offset: spec.shadow_offset,
                },
            );
            idx += 1;
        }
    }
}

struct FanTrioSpec {
    left_center: (f32, f32),
    right_center: (f32, f32),
    hero_center: (f32, f32),
    side_size: (u32, u32),
    hero_size: (u32, u32),
    side_radius: f32,
    hero_radius: f32,
    angle_deg: f32,
}

fn draw_fan_trio(
    canvas: &mut Pixmap,
    posters: &[DecodedPoster],
    palette: &CoverPalette,
    spec: FanTrioSpec,
) {
    if posters.is_empty() {
        draw_empty_fan_motif(canvas, palette, &spec);
        return;
    }

    let side_shadow = build_card_shadow(
        spec.side_size.0,
        spec.side_size.1,
        spec.side_radius,
        22,
        145,
    );
    let side_shadow_ref = side_shadow.as_ref().map(|(pm, pad)| (pm, *pad));

    let (left_poster, right_poster, side_opacity) = match posters.len() {
        1 => (&posters[0], &posters[0], 0.34_f32),
        2 => (&posters[1], &posters[1], 0.90_f32),
        _ => (&posters[1], &posters[2], 1.0_f32),
    };

    if let Some(left_card) = build_rounded_card(
        &left_poster.image,
        spec.side_size.0,
        spec.side_size.1,
        spec.side_radius,
        56,
    ) {
        draw_transformed_card(
            canvas,
            &left_card,
            side_shadow_ref,
            &CardPlacement {
                center_x: spec.left_center.0,
                center_y: spec.left_center.1,
                angle_deg: -spec.angle_deg,
                opacity: side_opacity,
                shadow_offset: (-6.0, 18.0),
            },
        );
    }

    if let Some(right_card) = build_rounded_card(
        &right_poster.image,
        spec.side_size.0,
        spec.side_size.1,
        spec.side_radius,
        56,
    ) {
        draw_transformed_card(
            canvas,
            &right_card,
            side_shadow_ref,
            &CardPlacement {
                center_x: spec.right_center.0,
                center_y: spec.right_center.1,
                angle_deg: spec.angle_deg,
                opacity: side_opacity,
                shadow_offset: (6.0, 18.0),
            },
        );
    }

    let hero_shadow = build_card_shadow(
        spec.hero_size.0,
        spec.hero_size.1,
        spec.hero_radius,
        28,
        180,
    );
    let hero_shadow_ref = hero_shadow.as_ref().map(|(pm, pad)| (pm, *pad));
    if let Some(hero_card) = build_rounded_card(
        &posters[0].image,
        spec.hero_size.0,
        spec.hero_size.1,
        spec.hero_radius,
        92,
    ) {
        draw_transformed_card(
            canvas,
            &hero_card,
            hero_shadow_ref,
            &CardPlacement {
                center_x: spec.hero_center.0,
                center_y: spec.hero_center.1,
                angle_deg: 0.0,
                opacity: 1.0,
                shadow_offset: (0.0, 26.0),
            },
        );
    }
}

struct StraightGridSpec {
    cols: usize,
    rows: usize,
    pad_x: f32,
    pad_y: f32,
    gap: f32,
    card_h_override: Option<u32>,
    radius: f32,
    border_alpha: u8,
}

fn draw_straight_grid(canvas: &mut Pixmap, posters: &[DecodedPoster], spec: StraightGridSpec) {
    let w = canvas.width() as f32;
    let h = canvas.height() as f32;
    let total_cells = spec.cols * spec.rows;
    let card_w = ((w - spec.pad_x * 2.0 - spec.gap * (spec.cols - 1) as f32) / spec.cols as f32)
        .floor()
        .max(32.0) as u32;
    let card_h = spec.card_h_override.unwrap_or_else(|| {
        ((h - spec.pad_y * 2.0 - spec.gap * (spec.rows - 1) as f32) / spec.rows as f32)
            .floor()
            .max(32.0) as u32
    });

    let unique_count = posters.len().min(total_cells);
    let cards: Vec<Pixmap> = posters
        .iter()
        .take(unique_count)
        .filter_map(|p| {
            build_rounded_card(&p.image, card_w, card_h, spec.radius, spec.border_alpha)
        })
        .collect();
    if cards.is_empty() {
        return;
    }

    let shadow = build_card_shadow(card_w, card_h, spec.radius, 14, 115);
    let shadow_ref = shadow.as_ref().map(|(pm, pad)| (pm, *pad));

    let mut idx = 0usize;
    for row in 0..spec.rows {
        for col in 0..spec.cols {
            let cx = spec.pad_x + col as f32 * (card_w as f32 + spec.gap) + card_w as f32 * 0.5;
            let cy = spec.pad_y + row as f32 * (card_h as f32 + spec.gap) + card_h as f32 * 0.5;
            let card = &cards[idx % cards.len()];
            draw_transformed_card(
                canvas,
                card,
                shadow_ref,
                &CardPlacement {
                    center_x: cx,
                    center_y: cy,
                    angle_deg: 0.0,
                    opacity: 1.0,
                    shadow_offset: (0.0, 10.0),
                },
            );
            idx += 1;
        }
    }
}

// =============================================================================
// Empty-State Glass Card Motifs (0 Posters)
// =============================================================================

fn build_glass_placeholder_card(
    w: u32,
    h: u32,
    radius: f32,
    palette: &CoverPalette,
    fill_alpha: u8,
) -> Option<Pixmap> {
    let mut card = Pixmap::new(w, h)?;
    fill_rounded_rect(
        &mut card,
        0.0,
        0.0,
        w as f32,
        h as f32,
        radius,
        rgba(palette.highlight, fill_alpha),
    );
    stroke_rounded_rect(
        &mut card,
        (
            1.0,
            1.0,
            (w as f32 - 2.0).max(1.0),
            (h as f32 - 2.0).max(1.0),
        ),
        (radius - 1.0).max(0.0),
        2.0,
        Color::from_rgba8(255, 255, 255, 38),
    );
    Some(card)
}

fn draw_empty_diagonal_motif(
    canvas: &mut Pixmap,
    palette: &CoverPalette,
    origin: (f32, f32),
    card_w: u32,
    card_h: u32,
    radius: f32,
    angle_deg: f32,
) {
    let Some(card) = build_glass_placeholder_card(card_w, card_h, radius, palette, 44) else {
        return;
    };
    let step_x = card_w as f32 + 26.0;
    let step_y = card_h as f32 + 26.0;
    let rad = angle_deg.to_radians();
    let (cos_a, sin_a) = (rad.cos(), rad.sin());
    for row in 0..3 {
        for col in 0..3 {
            let local_x = (col as f32 - 1.0) * step_x;
            let local_y = (row as f32 - 1.0) * step_y + (col as f32 - 1.0) * 36.0;
            let cx = origin.0 + local_x * cos_a - local_y * sin_a;
            let cy = origin.1 + local_x * sin_a + local_y * cos_a;
            draw_transformed_card(
                canvas,
                &card,
                None,
                &CardPlacement {
                    center_x: cx,
                    center_y: cy,
                    angle_deg,
                    opacity: 0.72,
                    shadow_offset: (0.0, 0.0),
                },
            );
        }
    }
}

fn draw_empty_fan_motif(canvas: &mut Pixmap, palette: &CoverPalette, spec: &FanTrioSpec) {
    if let Some(side) = build_glass_placeholder_card(
        spec.side_size.0,
        spec.side_size.1,
        spec.side_radius,
        palette,
        38,
    ) {
        for (center, angle) in [
            (spec.left_center, -spec.angle_deg),
            (spec.right_center, spec.angle_deg),
        ] {
            draw_transformed_card(
                canvas,
                &side,
                None,
                &CardPlacement {
                    center_x: center.0,
                    center_y: center.1,
                    angle_deg: angle,
                    opacity: 0.75,
                    shadow_offset: (0.0, 0.0),
                },
            );
        }
    }
    if let Some(hero) = build_glass_placeholder_card(
        spec.hero_size.0,
        spec.hero_size.1,
        spec.hero_radius,
        palette,
        58,
    ) {
        draw_transformed_card(
            canvas,
            &hero,
            None,
            &CardPlacement {
                center_x: spec.hero_center.0,
                center_y: spec.hero_center.1,
                angle_deg: 0.0,
                opacity: 0.9,
                shadow_offset: (0.0, 0.0),
            },
        );
    }
}

fn draw_empty_grid_motif(canvas: &mut Pixmap, palette: &CoverPalette, spec: StraightGridSpec) {
    let w = canvas.width() as f32;
    let h = canvas.height() as f32;
    let card_w = ((w - spec.pad_x * 2.0 - spec.gap * (spec.cols - 1) as f32) / spec.cols as f32)
        .floor()
        .max(32.0) as u32;
    let card_h = ((h - spec.pad_y * 2.0 - spec.gap * (spec.rows - 1) as f32) / spec.rows as f32)
        .floor()
        .max(32.0) as u32;
    let Some(card) = build_glass_placeholder_card(card_w, card_h, spec.radius, palette, 40) else {
        return;
    };
    let paint = PixmapPaint {
        opacity: 0.75,
        blend_mode: BlendMode::SourceOver,
        quality: FilterQuality::Bilinear,
    };
    for row in 0..spec.rows {
        for col in 0..spec.cols {
            let x = (spec.pad_x + col as f32 * (card_w as f32 + spec.gap)).round() as i32;
            let y = (spec.pad_y + row as f32 * (card_h as f32 + spec.gap)).round() as i32;
            canvas.draw_pixmap(x, y, card.as_ref(), &paint, Transform::identity(), None);
        }
    }
}

// =============================================================================
// Shared Typography Blocks
// =============================================================================

struct LeftTypographySpec {
    left_x: f32,
    center_y: f32,
    max_width: f32,
    title_size: f32,
    title_min_size: f32,
    subtitle_size: f32,
    subtitle_tracking: f32,
    accent_width: f32,
}

fn draw_left_centered_typography(
    canvas: &mut Pixmap,
    ctx: &TemplateRenderContext<'_>,
    spec: LeftTypographySpec,
) {
    let title_style = make_title_style(
        spec.title_size,
        spec.title_min_size,
        spec.max_width,
        TextAlign::Left,
    );
    let subtitle_style = make_subtitle_style(
        spec.subtitle_size,
        spec.subtitle_tracking,
        spec.max_width,
        TextAlign::Left,
    );

    let title_m = measure_text_block(ctx.title, &ctx.fonts.title_chain, &title_style);
    let subtitle_m = measure_text_block(ctx.subtitle, &ctx.fonts.subtitle_chain, &subtitle_style);

    let accent_h = 6.0_f32;
    let gap_title_accent = if title_m.line_count > 0 { 26.0 } else { 0.0 };
    let gap_accent_sub = if subtitle_m.line_count > 0 { 24.0 } else { 0.0 };
    let total_h = title_m.height + gap_title_accent + accent_h + gap_accent_sub + subtitle_m.height;
    let mut cursor_y = (spec.center_y - total_h * 0.5).max(80.0);

    if title_m.line_count > 0 {
        draw_text_block(
            canvas,
            ctx.title,
            &ctx.fonts.title_chain,
            spec.left_x,
            cursor_y,
            &title_style,
        );
        cursor_y += title_m.height + gap_title_accent;
    }

    fill_rounded_rect(
        canvas,
        spec.left_x,
        cursor_y,
        spec.accent_width,
        accent_h,
        3.0,
        rgba(ctx.palette.accent, 245),
    );
    cursor_y += accent_h + gap_accent_sub;

    if subtitle_m.line_count > 0 {
        draw_text_block(
            canvas,
            ctx.subtitle,
            &ctx.fonts.subtitle_chain,
            spec.left_x,
            cursor_y,
            &subtitle_style,
        );
    }
}

struct BottomTypographySpec {
    left_x: f32,
    bottom_y: f32,
    max_width: f32,
    title_size: f32,
    title_min_size: f32,
    subtitle_size: f32,
    subtitle_tracking: f32,
    accent_width: f32,
    accent_above: bool,
}

fn draw_bottom_typography(
    canvas: &mut Pixmap,
    ctx: &TemplateRenderContext<'_>,
    spec: BottomTypographySpec,
) {
    let title_style = make_title_style(
        spec.title_size,
        spec.title_min_size,
        spec.max_width,
        TextAlign::Left,
    );
    let subtitle_style = make_subtitle_style(
        spec.subtitle_size,
        spec.subtitle_tracking,
        spec.max_width,
        TextAlign::Left,
    );

    let title_m = measure_text_block(ctx.title, &ctx.fonts.title_chain, &title_style);
    let subtitle_m = measure_text_block(ctx.subtitle, &ctx.fonts.subtitle_chain, &subtitle_style);
    let accent_h = 6.0_f32;
    let gap_1 = 22.0_f32;
    let gap_2 = if subtitle_m.line_count > 0 { 20.0 } else { 0.0 };
    let total_h = title_m.height + accent_h + subtitle_m.height + gap_1 + gap_2;
    let mut cursor_y = (spec.bottom_y - total_h).max(60.0);

    if spec.accent_above {
        fill_rounded_rect(
            canvas,
            spec.left_x,
            cursor_y,
            spec.accent_width,
            accent_h,
            3.0,
            rgba(ctx.palette.accent, 245),
        );
        cursor_y += accent_h + gap_1;
        if title_m.line_count > 0 {
            draw_text_block(
                canvas,
                ctx.title,
                &ctx.fonts.title_chain,
                spec.left_x,
                cursor_y,
                &title_style,
            );
            cursor_y += title_m.height + gap_2;
        }
    } else {
        if title_m.line_count > 0 {
            draw_text_block(
                canvas,
                ctx.title,
                &ctx.fonts.title_chain,
                spec.left_x,
                cursor_y,
                &title_style,
            );
            cursor_y += title_m.height + gap_1;
        }
        fill_rounded_rect(
            canvas,
            spec.left_x,
            cursor_y,
            spec.accent_width,
            accent_h,
            3.0,
            rgba(ctx.palette.accent, 245),
        );
        cursor_y += accent_h + gap_2;
    }

    if subtitle_m.line_count > 0 {
        draw_text_block(
            canvas,
            ctx.subtitle,
            &ctx.fonts.subtitle_chain,
            spec.left_x,
            cursor_y,
            &subtitle_style,
        );
    }
}

fn draw_centered_bottom_typography(
    canvas: &mut Pixmap,
    ctx: &TemplateRenderContext<'_>,
    center_x: f32,
    bottom_y: f32,
    max_width: f32,
) {
    let title_style = make_title_style(92.0, 54.0, max_width, TextAlign::Center);
    let subtitle_style = make_subtitle_style(25.0, 6.5, max_width, TextAlign::Center);

    let title_m = measure_text_block(ctx.title, &ctx.fonts.title_chain, &title_style);
    let subtitle_m = measure_text_block(ctx.subtitle, &ctx.fonts.subtitle_chain, &subtitle_style);
    let accent_w = 68.0_f32;
    let accent_h = 5.0_f32;
    let gap_1 = 22.0_f32;
    let gap_2 = if subtitle_m.line_count > 0 { 20.0 } else { 0.0 };
    let total_h = accent_h + gap_1 + title_m.height + gap_2 + subtitle_m.height;
    let mut cursor_y = (bottom_y - total_h).max(860.0);

    fill_rounded_rect(
        canvas,
        center_x - accent_w * 0.5,
        cursor_y,
        accent_w,
        accent_h,
        2.5,
        rgba(ctx.palette.accent, 245),
    );
    cursor_y += accent_h + gap_1;

    if title_m.line_count > 0 {
        draw_text_block(
            canvas,
            ctx.title,
            &ctx.fonts.title_chain,
            center_x,
            cursor_y,
            &title_style,
        );
        cursor_y += title_m.height + gap_2;
    }

    if subtitle_m.line_count > 0 {
        draw_text_block(
            canvas,
            ctx.subtitle,
            &ctx.fonts.subtitle_chain,
            center_x,
            cursor_y,
            &subtitle_style,
        );
    }
}

fn make_title_style(
    font_size: f32,
    min_font_size: f32,
    max_width: f32,
    align: TextAlign,
) -> TextStyle {
    TextStyle {
        font_size,
        min_font_size,
        tracking: 2.5,
        color: [255, 255, 255, 255],
        shadow_color: [0, 0, 0, 155],
        shadow_offset: (0.0, 5.0),
        shadow_blur: 9,
        max_width,
        max_lines: 2,
        line_height_factor: 1.16,
        align,
    }
}

fn make_subtitle_style(
    font_size: f32,
    tracking: f32,
    max_width: f32,
    align: TextAlign,
) -> TextStyle {
    TextStyle {
        font_size,
        min_font_size: 16.0,
        tracking,
        color: [236, 242, 252, 212],
        shadow_color: [0, 0, 0, 130],
        shadow_offset: (0.0, 3.0),
        shadow_blur: 6,
        max_width,
        max_lines: 1,
        line_height_factor: 1.15,
        align,
    }
}
