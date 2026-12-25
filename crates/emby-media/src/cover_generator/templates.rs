//! High-craft commercial streaming cover layout templates for both
//! Landscape 16:9 (1920x1080) and Portrait 2:3 (1000x1500).

use emby_core::cover_generator::{CoverAspectRatio, CoverFontScale, CoverTemplate};
use image::DynamicImage;
use tiny_skia::{GradientStop, Pixmap, PixmapPaint, Transform};

use super::draw::{
    CardPlacement, TextAlign, TextStyle, build_card_shadow, build_rounded_card,
    draw_blurred_cover_backdrop, draw_text_block, draw_transformed_card, fill_cinematic_backdrop,
    fill_gradient_rounded_rect, fill_linear_gradient, fill_poster_aura_backdrop_refs,
    fill_radial_gradient, fill_rounded_rect, measure_text_block, resize_cover_pixmap, rgba,
    stroke_rounded_rect_gradient,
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
    pub font_scale: CoverFontScale,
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
    fill_poster_aura_backdrop_refs(
        canvas,
        ctx.palette,
        ctx.posters.iter().map(|p| &p.image),
        (1385.0, 520.0),
        880.0,
    );

    let spec = TiltedGridSpec {
        origin: (1405.0, 535.0),
        card_w: 332,
        card_h: 498,
        radius: 22.0,
        gap: 24.0,
        angle_deg: -13.5,
        col_stagger: 56.0,
        left_col_opacity: 0.84,
        shadow_blur: 24,
        shadow_opacity: 165,
        shadow_offset: (12.0, 20.0),
        border_alpha: 72,
    };

    if ctx.posters.is_empty() {
        draw_empty_diagonal_motif(canvas, ctx.palette, &spec);
    } else {
        draw_tilted_grid(canvas, ctx.posters, &spec);
    }

    // Compact left scrim (0..1060px only) so the right artwork zone glows with unobstructed color.
    fill_linear_gradient(
        canvas,
        (0.0, 0.0),
        (1060.0, 0.0),
        vec![
            GradientStop::new(0.0, rgba(ctx.palette.deep, 246)),
            GradientStop::new(0.45, rgba(ctx.palette.deep, 218)),
            GradientStop::new(0.74, rgba(ctx.palette.base, 122)),
            GradientStop::new(0.90, rgba(ctx.palette.deep, 32)),
            GradientStop::new(1.0, rgba(ctx.palette.deep, 0)),
        ],
    );

    draw_left_centered_typography(
        canvas,
        ctx,
        LeftTypographySpec {
            left_x: 108.0,
            center_y: 540.0,
            max_width: 800.0,
            title_size: 186.0,
            title_min_size: 96.0,
            subtitle_size: 46.0,
            subtitle_tracking: 8.5,
            accent_width: 96.0,
        },
    );
}

fn render_diagonal_collage_portrait(canvas: &mut Pixmap, ctx: &TemplateRenderContext<'_>) {
    fill_poster_aura_backdrop_refs(
        canvas,
        ctx.palette,
        ctx.posters.iter().map(|p| &p.image),
        (520.0, 470.0),
        740.0,
    );

    let spec = TiltedGridSpec {
        origin: (515.0, 485.0),
        card_w: 292,
        card_h: 438,
        radius: 20.0,
        gap: 22.0,
        angle_deg: -13.0,
        col_stagger: 44.0,
        left_col_opacity: 0.90,
        shadow_blur: 20,
        shadow_opacity: 155,
        shadow_offset: (10.0, 18.0),
        border_alpha: 68,
    };

    if ctx.posters.is_empty() {
        draw_empty_diagonal_motif(canvas, ctx.palette, &spec);
    } else {
        draw_tilted_grid(canvas, ctx.posters, &spec);
    }

    // Smooth bottom-to-top cinema scrim leaving the upper 72% vibrant.
    fill_linear_gradient(
        canvas,
        (0.0, 1500.0),
        (0.0, 480.0),
        vec![
            GradientStop::new(0.0, rgba(ctx.palette.deep, 252)),
            GradientStop::new(0.32, rgba(ctx.palette.deep, 236)),
            GradientStop::new(0.58, rgba(ctx.palette.base, 148)),
            GradientStop::new(0.82, rgba(ctx.palette.deep, 36)),
            GradientStop::new(1.0, rgba(ctx.palette.deep, 0)),
        ],
    );

    draw_bottom_typography(
        canvas,
        ctx,
        BottomTypographySpec {
            left_x: 76.0,
            bottom_y: 1406.0,
            max_width: 848.0,
            title_size: 136.0,
            title_min_size: 72.0,
            subtitle_size: 35.0,
            subtitle_tracking: 7.5,
            accent_width: 84.0,
            accent_above: false,
        },
    );
}

// =============================================================================
// Template 2: LayeredFan (5-Card 3D Perspective Showcase)
// =============================================================================

fn render_layered_fan_landscape(canvas: &mut Pixmap, ctx: &TemplateRenderContext<'_>) {
    fill_poster_aura_backdrop_refs(
        canvas,
        ctx.palette,
        ctx.posters.iter().map(|p| &p.image),
        (1385.0, 530.0),
        840.0,
    );

    // Luminous radial spotlight behind the 3D hero stack.
    fill_radial_gradient(
        canvas,
        (1395.0, 524.0),
        640.0,
        vec![
            GradientStop::new(0.0, rgba(ctx.palette.accent, 86)),
            GradientStop::new(0.48, rgba(ctx.palette.highlight, 48)),
            GradientStop::new(1.0, rgba(ctx.palette.highlight, 0)),
        ],
    );

    draw_fan_showcase(
        canvas,
        ctx.posters,
        ctx.palette,
        &FanShowcaseSpec {
            outer_left_center: (1035.0, 592.0),
            outer_right_center: (1755.0, 592.0),
            outer_size: (330, 495),
            outer_radius: 20.0,
            outer_angle_deg: 17.0,
            outer_opacity: 0.72,
            inner_left_center: (1188.0, 558.0),
            inner_right_center: (1602.0, 558.0),
            inner_size: (404, 606),
            inner_radius: 23.0,
            inner_angle_deg: 8.5,
            inner_opacity: 0.94,
            hero_center: (1395.0, 524.0),
            hero_size: (484, 726),
            hero_radius: 26.0,
            hero_shadow_blur: 32,
            hero_shadow_opacity: 195,
        },
    );

    // Compact left edge scrim keeping bold left typography razor-sharp.
    fill_linear_gradient(
        canvas,
        (0.0, 0.0),
        (960.0, 0.0),
        vec![
            GradientStop::new(0.0, rgba(ctx.palette.deep, 224)),
            GradientStop::new(0.58, rgba(ctx.palette.deep, 118)),
            GradientStop::new(1.0, rgba(ctx.palette.deep, 0)),
        ],
    );

    draw_left_centered_typography(
        canvas,
        ctx,
        LeftTypographySpec {
            left_x: 108.0,
            center_y: 540.0,
            max_width: 760.0,
            title_size: 186.0,
            title_min_size: 96.0,
            subtitle_size: 46.0,
            subtitle_tracking: 8.5,
            accent_width: 96.0,
        },
    );
}

fn render_layered_fan_portrait(canvas: &mut Pixmap, ctx: &TemplateRenderContext<'_>) {
    fill_poster_aura_backdrop_refs(
        canvas,
        ctx.palette,
        ctx.posters.iter().map(|p| &p.image),
        (500.0, 510.0),
        660.0,
    );

    fill_radial_gradient(
        canvas,
        (500.0, 510.0),
        520.0,
        vec![
            GradientStop::new(0.0, rgba(ctx.palette.accent, 88)),
            GradientStop::new(0.50, rgba(ctx.palette.highlight, 46)),
            GradientStop::new(1.0, rgba(ctx.palette.highlight, 0)),
        ],
    );

    draw_fan_showcase(
        canvas,
        ctx.posters,
        ctx.palette,
        &FanShowcaseSpec {
            outer_left_center: (155.0, 578.0),
            outer_right_center: (845.0, 578.0),
            outer_size: (276, 414),
            outer_radius: 18.0,
            outer_angle_deg: 16.5,
            outer_opacity: 0.70,
            inner_left_center: (295.0, 545.0),
            inner_right_center: (705.0, 545.0),
            inner_size: (348, 522),
            inner_radius: 21.0,
            inner_angle_deg: 8.5,
            inner_opacity: 0.94,
            hero_center: (500.0, 510.0),
            hero_size: (424, 636),
            hero_radius: 24.0,
            hero_shadow_blur: 30,
            hero_shadow_opacity: 195,
        },
    );

    fill_linear_gradient(
        canvas,
        (0.0, 1500.0),
        (0.0, 760.0),
        vec![
            GradientStop::new(0.0, rgba(ctx.palette.deep, 250)),
            GradientStop::new(0.45, rgba(ctx.palette.deep, 206)),
            GradientStop::new(0.78, rgba(ctx.palette.deep, 68)),
            GradientStop::new(1.0, rgba(ctx.palette.deep, 0)),
        ],
    );

    draw_centered_bottom_typography(
        canvas,
        ctx,
        CenteredBottomTypographySpec {
            center_x: 500.0,
            bottom_y: 1408.0,
            max_width: 856.0,
            title_size: 132.0,
            title_min_size: 70.0,
            subtitle_size: 34.0,
            subtitle_tracking: 7.5,
            accent_width: 84.0,
        },
    );
}

// =============================================================================
// Template 3: HeroBackdrop (Cinema Hero + Floating Poster Card)
// =============================================================================

fn render_hero_backdrop_landscape(canvas: &mut Pixmap, ctx: &TemplateRenderContext<'_>) {
    let has_backdrop = draw_hero_backdrop_landscape_surface(canvas, ctx);

    // Editorial bottom-up scrim.
    fill_linear_gradient(
        canvas,
        (0.0, 1080.0),
        (0.0, 340.0),
        vec![
            GradientStop::new(0.0, rgba(ctx.palette.deep, 246)),
            GradientStop::new(0.36, rgba(ctx.palette.deep, 178)),
            GradientStop::new(0.72, rgba(ctx.palette.deep, 48)),
            GradientStop::new(1.0, rgba(ctx.palette.deep, 0)),
        ],
    );

    // Editorial left-to-right scrim.
    fill_linear_gradient(
        canvas,
        (0.0, 0.0),
        (1140.0, 0.0),
        vec![
            GradientStop::new(0.0, rgba(ctx.palette.deep, 216)),
            GradientStop::new(0.48, rgba(ctx.palette.deep, 114)),
            GradientStop::new(1.0, rgba(ctx.palette.deep, 0)),
        ],
    );

    // Composite floating angled hero poster card when only portrait posters exist
    // OR whenever >= 2 posters are available, plus an atmospheric placeholder when empty.
    draw_floating_hero_card_landscape(canvas, ctx, has_backdrop);

    draw_bottom_typography(
        canvas,
        ctx,
        BottomTypographySpec {
            left_x: 108.0,
            bottom_y: 976.0,
            max_width: 1060.0,
            title_size: 192.0,
            title_min_size: 98.0,
            subtitle_size: 48.0,
            subtitle_tracking: 8.5,
            accent_width: 100.0,
            accent_above: true,
        },
    );
}

fn draw_hero_backdrop_landscape_surface(
    canvas: &mut Pixmap,
    ctx: &TemplateRenderContext<'_>,
) -> bool {
    let w = canvas.width();
    let h = canvas.height();
    fill_cinematic_backdrop(canvas, ctx.palette, (1240.0, 460.0), 960.0);

    let backdrop = ctx.posters.iter().find(|p| p.is_backdrop);
    let has_backdrop = if let Some(hero) = backdrop {
        if let Some(resized) = resize_cover_pixmap(&hero.image, w, h, (0.5, 0.35)) {
            canvas.draw_pixmap(
                0,
                0,
                resized.as_ref(),
                &PixmapPaint::default(),
                Transform::identity(),
                None,
            );
            apply_hero_color_glaze(canvas, ctx.palette, w as f32, h as f32);
        }
        true
    } else if let Some(portrait_first) = ctx.posters.first() {
        // Portrait-only fallback: lush blurred full-bleed color backdrop instead of cropped face zoom.
        draw_blurred_cover_backdrop(canvas, &portrait_first.image, 14, 0.78);
        apply_hero_color_glaze(canvas, ctx.palette, w as f32, h as f32);
        false
    } else {
        false
    };

    fill_radial_gradient(
        canvas,
        (1240.0, 460.0),
        1280.0,
        vec![
            GradientStop::new(0.36, rgba(ctx.palette.deep, 0)),
            GradientStop::new(0.76, rgba(ctx.palette.deep, 68)),
            GradientStop::new(1.0, rgba(ctx.palette.deep, 158)),
        ],
    );

    has_backdrop
}

fn draw_floating_hero_card_landscape(
    canvas: &mut Pixmap,
    ctx: &TemplateRenderContext<'_>,
    has_backdrop: bool,
) {
    let card_center = (1470.0_f32, 525.0_f32);
    let card_w = 388u32;
    let card_h = 582u32;
    let card_radius = 24.0_f32;
    let card_angle = -4.5_f32;

    if ctx.posters.is_empty() {
        if let Some(glass) =
            build_glass_placeholder_card(card_w, card_h, card_radius, ctx.palette, 52)
        {
            draw_transformed_card(
                canvas,
                &glass,
                None,
                &CardPlacement {
                    center_x: card_center.0,
                    center_y: card_center.1,
                    angle_deg: card_angle,
                    opacity: 0.85,
                    shadow_offset: (0.0, 0.0),
                },
            );
        }
        return;
    }

    let floating_source = if !has_backdrop {
        Some(&ctx.posters[0].image)
    } else if ctx.posters.len() >= 2 {
        Some(
            &ctx.posters
                .iter()
                .find(|p| !p.is_backdrop)
                .unwrap_or(&ctx.posters[1])
                .image,
        )
    } else {
        None
    };

    let Some(poster_img) = floating_source else {
        return;
    };

    // Subtle warm spotlight halo behind the floating card.
    fill_radial_gradient(
        canvas,
        card_center,
        460.0,
        vec![
            GradientStop::new(0.0, rgba(ctx.palette.accent, 74)),
            GradientStop::new(0.55, rgba(ctx.palette.highlight, 34)),
            GradientStop::new(1.0, rgba(ctx.palette.highlight, 0)),
        ],
    );

    let shadow = build_card_shadow(card_w, card_h, card_radius, 32, 195);
    let shadow_ref = shadow.as_ref().map(|(pm, pad)| (pm, *pad));
    if let Some(card) = build_rounded_card(poster_img, card_w, card_h, card_radius, 112) {
        draw_transformed_card(
            canvas,
            &card,
            shadow_ref,
            &CardPlacement {
                center_x: card_center.0,
                center_y: card_center.1,
                angle_deg: card_angle,
                opacity: 1.0,
                shadow_offset: (10.0, 26.0),
            },
        );
    }
}

fn render_hero_backdrop_portrait(canvas: &mut Pixmap, ctx: &TemplateRenderContext<'_>) {
    let w = canvas.width();
    let h = canvas.height();
    fill_cinematic_backdrop(canvas, ctx.palette, (500.0, 480.0), 740.0);

    // For 2:3 portrait covers, prefer a true 2:3 portrait poster over a 16:9 backdrop.
    let chosen = ctx
        .posters
        .iter()
        .find(|p| !p.is_backdrop)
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
        apply_hero_color_glaze(canvas, ctx.palette, w as f32, h as f32);
    }

    fill_radial_gradient(
        canvas,
        (500.0, 480.0),
        980.0,
        vec![
            GradientStop::new(0.36, rgba(ctx.palette.deep, 0)),
            GradientStop::new(0.76, rgba(ctx.palette.deep, 76)),
            GradientStop::new(1.0, rgba(ctx.palette.deep, 165)),
        ],
    );

    fill_linear_gradient(
        canvas,
        (0.0, 1500.0),
        (0.0, 520.0),
        vec![
            GradientStop::new(0.0, rgba(ctx.palette.deep, 250)),
            GradientStop::new(0.38, rgba(ctx.palette.deep, 218)),
            GradientStop::new(0.70, rgba(ctx.palette.deep, 86)),
            GradientStop::new(1.0, rgba(ctx.palette.deep, 0)),
        ],
    );

    draw_bottom_typography(
        canvas,
        ctx,
        BottomTypographySpec {
            left_x: 76.0,
            bottom_y: 1408.0,
            max_width: 848.0,
            title_size: 138.0,
            title_min_size: 74.0,
            subtitle_size: 36.0,
            subtitle_tracking: 7.5,
            accent_width: 86.0,
            accent_above: true,
        },
    );
}

fn apply_hero_color_glaze(canvas: &mut Pixmap, palette: &CoverPalette, w: f32, h: f32) {
    fill_linear_gradient(
        canvas,
        (0.0, 0.0),
        (w, h),
        vec![
            GradientStop::new(0.0, rgba(palette.highlight, 28)),
            GradientStop::new(0.55, rgba(palette.base, 34)),
            GradientStop::new(1.0, rgba(palette.deep, 58)),
        ],
    );
}

// =============================================================================
// Template 4: GridCollage (Editorial Asymmetric Bento Mosaic)
// =============================================================================

fn render_grid_collage_landscape(canvas: &mut Pixmap, ctx: &TemplateRenderContext<'_>) {
    fill_poster_aura_backdrop_refs(
        canvas,
        ctx.palette,
        ctx.posters.iter().map(|p| &p.image),
        (1380.0, 540.0),
        860.0,
    );

    draw_bento_mosaic_landscape(canvas, ctx.posters, ctx.palette);

    // Compact left scrim stops cleanly before the Bento showcase at x = 924 so zero text
    // or heavy dark overlay obscures poster faces on the right!
    fill_linear_gradient(
        canvas,
        (0.0, 0.0),
        (930.0, 0.0),
        vec![
            GradientStop::new(0.0, rgba(ctx.palette.deep, 238)),
            GradientStop::new(0.62, rgba(ctx.palette.deep, 172)),
            GradientStop::new(0.88, rgba(ctx.palette.base, 48)),
            GradientStop::new(1.0, rgba(ctx.palette.deep, 0)),
        ],
    );

    draw_left_centered_typography(
        canvas,
        ctx,
        LeftTypographySpec {
            left_x: 104.0,
            center_y: 540.0,
            max_width: 720.0,
            title_size: 180.0,
            title_min_size: 94.0,
            subtitle_size: 44.0,
            subtitle_tracking: 8.5,
            accent_width: 94.0,
        },
    );
}

fn render_grid_collage_portrait(canvas: &mut Pixmap, ctx: &TemplateRenderContext<'_>) {
    fill_poster_aura_backdrop_refs(
        canvas,
        ctx.palette,
        ctx.posters.iter().map(|p| &p.image),
        (500.0, 480.0),
        760.0,
    );

    draw_staggered_masonry_portrait(canvas, ctx.posters, ctx.palette);

    fill_linear_gradient(
        canvas,
        (0.0, 1500.0),
        (0.0, 660.0),
        vec![
            GradientStop::new(0.0, rgba(ctx.palette.deep, 252)),
            GradientStop::new(0.36, rgba(ctx.palette.deep, 236)),
            GradientStop::new(0.68, rgba(ctx.palette.deep, 108)),
            GradientStop::new(1.0, rgba(ctx.palette.deep, 0)),
        ],
    );

    draw_bottom_typography(
        canvas,
        ctx,
        BottomTypographySpec {
            left_x: 76.0,
            bottom_y: 1410.0,
            max_width: 848.0,
            title_size: 132.0,
            title_min_size: 72.0,
            subtitle_size: 35.0,
            subtitle_tracking: 7.5,
            accent_width: 84.0,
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
    left_col_opacity: f32,
    shadow_blur: u32,
    shadow_opacity: u8,
    shadow_offset: (f32, f32),
    border_alpha: u8,
}

fn draw_tilted_grid(canvas: &mut Pixmap, posters: &[DecodedPoster], spec: &TiltedGridSpec) {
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

    // Prioritize hero poster[0] on the center focal slot (row=1, col=1).
    const POSTER_ORDER: [usize; 9] = [4, 1, 2, 3, 0, 5, 6, 7, 8];
    let mut slot = 0usize;
    for row in 0..3 {
        for col in 0..3 {
            let local_x = (col as f32 - 1.0) * step_x;
            let local_y = (row as f32 - 1.0) * step_y + (col as f32 - 1.0) * spec.col_stagger;
            let cx = spec.origin.0 + local_x * cos_a - local_y * sin_a;
            let cy = spec.origin.1 + local_x * sin_a + local_y * cos_a;
            let card = &cards[POSTER_ORDER[slot] % cards.len()];
            let opacity = if col == 0 { spec.left_col_opacity } else { 1.0 };
            draw_transformed_card(
                canvas,
                card,
                shadow_ref,
                &CardPlacement {
                    center_x: cx,
                    center_y: cy,
                    angle_deg: spec.angle_deg,
                    opacity,
                    shadow_offset: spec.shadow_offset,
                },
            );
            slot += 1;
        }
    }
}

struct FanShowcaseSpec {
    outer_left_center: (f32, f32),
    outer_right_center: (f32, f32),
    outer_size: (u32, u32),
    outer_radius: f32,
    outer_angle_deg: f32,
    outer_opacity: f32,
    inner_left_center: (f32, f32),
    inner_right_center: (f32, f32),
    inner_size: (u32, u32),
    inner_radius: f32,
    inner_angle_deg: f32,
    inner_opacity: f32,
    hero_center: (f32, f32),
    hero_size: (u32, u32),
    hero_radius: f32,
    hero_shadow_blur: u32,
    hero_shadow_opacity: u8,
}

struct FanWingPairSpec<'a> {
    left_img: &'a DynamicImage,
    right_img: &'a DynamicImage,
    left_center: (f32, f32),
    right_center: (f32, f32),
    size: (u32, u32),
    radius: f32,
    angle_deg: f32,
    opacity: f32,
    shadow_blur: u32,
    shadow_opacity: u8,
    border_alpha: u8,
}

fn draw_fan_showcase(
    canvas: &mut Pixmap,
    posters: &[DecodedPoster],
    palette: &CoverPalette,
    spec: &FanShowcaseSpec,
) {
    if posters.is_empty() {
        draw_empty_fan_motif(canvas, palette, spec);
        return;
    }

    // Tier 1: Outer perspective wings when >= 4 posters exist.
    if posters.len() >= 4 {
        let right_outer = if posters.len() >= 5 {
            &posters[4].image
        } else {
            &posters[2].image
        };
        draw_fan_wing_pair(
            canvas,
            &FanWingPairSpec {
                left_img: &posters[3].image,
                right_img: right_outer,
                left_center: spec.outer_left_center,
                right_center: spec.outer_right_center,
                size: spec.outer_size,
                radius: spec.outer_radius,
                angle_deg: spec.outer_angle_deg,
                opacity: spec.outer_opacity,
                shadow_blur: 18,
                shadow_opacity: 130,
                border_alpha: 56,
            },
        );
    }

    // Tier 2: Inner flanking wings (graceful fallback for 1..=3 posters).
    let (inner_left, inner_right, inner_opacity) = match posters.len() {
        1 => (&posters[0].image, &posters[0].image, 0.42_f32),
        2 => (&posters[1].image, &posters[1].image, spec.inner_opacity),
        _ => (&posters[1].image, &posters[2].image, spec.inner_opacity),
    };
    draw_fan_wing_pair(
        canvas,
        &FanWingPairSpec {
            left_img: inner_left,
            right_img: inner_right,
            left_center: spec.inner_left_center,
            right_center: spec.inner_right_center,
            size: spec.inner_size,
            radius: spec.inner_radius,
            angle_deg: spec.inner_angle_deg,
            opacity: inner_opacity,
            shadow_blur: 24,
            shadow_opacity: 165,
            border_alpha: 78,
        },
    );

    // Tier 3: Towering center hero poster card.
    let hero_shadow = build_card_shadow(
        spec.hero_size.0,
        spec.hero_size.1,
        spec.hero_radius,
        spec.hero_shadow_blur,
        spec.hero_shadow_opacity,
    );
    let hero_shadow_ref = hero_shadow.as_ref().map(|(pm, pad)| (pm, *pad));
    if let Some(hero_card) = build_rounded_card(
        &posters[0].image,
        spec.hero_size.0,
        spec.hero_size.1,
        spec.hero_radius,
        112,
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
                shadow_offset: (0.0, 28.0),
            },
        );
    }
}

fn draw_fan_wing_pair(canvas: &mut Pixmap, spec: &FanWingPairSpec<'_>) {
    let shadow = build_card_shadow(
        spec.size.0,
        spec.size.1,
        spec.radius,
        spec.shadow_blur,
        spec.shadow_opacity,
    );
    let shadow_ref = shadow.as_ref().map(|(pm, pad)| (pm, *pad));

    if let Some(left_card) = build_rounded_card(
        spec.left_img,
        spec.size.0,
        spec.size.1,
        spec.radius,
        spec.border_alpha,
    ) {
        draw_transformed_card(
            canvas,
            &left_card,
            shadow_ref,
            &CardPlacement {
                center_x: spec.left_center.0,
                center_y: spec.left_center.1,
                angle_deg: -spec.angle_deg,
                opacity: spec.opacity,
                shadow_offset: (-8.0, 20.0),
            },
        );
    }

    if let Some(right_card) = build_rounded_card(
        spec.right_img,
        spec.size.0,
        spec.size.1,
        spec.radius,
        spec.border_alpha,
    ) {
        draw_transformed_card(
            canvas,
            &right_card,
            shadow_ref,
            &CardPlacement {
                center_x: spec.right_center.0,
                center_y: spec.right_center.1,
                angle_deg: spec.angle_deg,
                opacity: spec.opacity,
                shadow_offset: (8.0, 20.0),
            },
        );
    }
}

#[derive(Clone, Copy)]
struct BentoSlot {
    center_x: f32,
    center_y: f32,
    w: u32,
    h: u32,
    radius: f32,
    poster_idx: usize,
    opacity: f32,
    border_alpha: u8,
    is_hero: bool,
}

fn landscape_bento_slots() -> [BentoSlot; 9] {
    // Tight 22px-gap asymmetric Bento showcase across x: 924..1936:
    // Column A (x: 924..1360, w=436): 436x654 hero card + top/bottom full-bleed accent cards
    // Column B (x: 1382..1642, w=260): 3 vertical 260x390 gallery cards bleeding top & bottom
    // Column C (x: 1664..1924, w=260): 3 staggered 260x390 gallery cards bleeding top/right/bottom
    [
        BentoSlot {
            center_x: 1142.0,
            center_y: 27.0,
            w: 436,
            h: 280,
            radius: 20.0,
            poster_idx: 5,
            opacity: 0.78,
            border_alpha: 56,
            is_hero: false,
        },
        BentoSlot {
            center_x: 1142.0,
            center_y: 1005.0,
            w: 436,
            h: 280,
            radius: 20.0,
            poster_idx: 6,
            opacity: 0.82,
            border_alpha: 58,
            is_hero: false,
        },
        BentoSlot {
            center_x: 1512.0,
            center_y: 116.0,
            w: 260,
            h: 390,
            radius: 18.0,
            poster_idx: 1,
            opacity: 0.94,
            border_alpha: 68,
            is_hero: false,
        },
        BentoSlot {
            center_x: 1512.0,
            center_y: 528.0,
            w: 260,
            h: 390,
            radius: 18.0,
            poster_idx: 2,
            opacity: 1.0,
            border_alpha: 74,
            is_hero: false,
        },
        BentoSlot {
            center_x: 1512.0,
            center_y: 940.0,
            w: 260,
            h: 390,
            radius: 18.0,
            poster_idx: 7,
            opacity: 0.90,
            border_alpha: 64,
            is_hero: false,
        },
        BentoSlot {
            center_x: 1794.0,
            center_y: 184.0,
            w: 260,
            h: 390,
            radius: 18.0,
            poster_idx: 3,
            opacity: 0.92,
            border_alpha: 66,
            is_hero: false,
        },
        BentoSlot {
            center_x: 1794.0,
            center_y: 596.0,
            w: 260,
            h: 390,
            radius: 18.0,
            poster_idx: 4,
            opacity: 0.96,
            border_alpha: 70,
            is_hero: false,
        },
        BentoSlot {
            center_x: 1794.0,
            center_y: 1008.0,
            w: 260,
            h: 390,
            radius: 18.0,
            poster_idx: 8,
            opacity: 0.88,
            border_alpha: 62,
            is_hero: false,
        },
        // Draw the main 436x654 Hero Card last so its deep shadow overlaps neighbors cleanly.
        BentoSlot {
            center_x: 1142.0,
            center_y: 516.0,
            w: 436,
            h: 654,
            radius: 24.0,
            poster_idx: 0,
            opacity: 1.0,
            border_alpha: 106,
            is_hero: true,
        },
    ]
}

fn draw_bento_mosaic_landscape(
    canvas: &mut Pixmap,
    posters: &[DecodedPoster],
    palette: &CoverPalette,
) {
    let slots = landscape_bento_slots();
    if posters.is_empty() {
        for slot in slots {
            let alpha = if slot.is_hero { 56 } else { 40 };
            if let Some(card) =
                build_glass_placeholder_card(slot.w, slot.h, slot.radius, palette, alpha)
            {
                draw_transformed_card(
                    canvas,
                    &card,
                    None,
                    &CardPlacement {
                        center_x: slot.center_x,
                        center_y: slot.center_y,
                        angle_deg: 0.0,
                        opacity: slot.opacity * 0.85,
                        shadow_offset: (0.0, 0.0),
                    },
                );
            }
        }
        return;
    }

    let gallery_shadow = build_card_shadow(260, 390, 18.0, 18, 148);
    let bleed_shadow = build_card_shadow(436, 280, 20.0, 18, 140);
    let hero_shadow = build_card_shadow(436, 654, 24.0, 28, 185);

    for slot in slots {
        let src = &posters[slot.poster_idx % posters.len()].image;
        let Some(card) = build_rounded_card(src, slot.w, slot.h, slot.radius, slot.border_alpha)
        else {
            continue;
        };
        let shadow_ref = if slot.is_hero {
            hero_shadow.as_ref().map(|(pm, pad)| (pm, *pad))
        } else if slot.w == 436 {
            bleed_shadow.as_ref().map(|(pm, pad)| (pm, *pad))
        } else {
            gallery_shadow.as_ref().map(|(pm, pad)| (pm, *pad))
        };
        let shadow_offset = if slot.is_hero {
            (0.0, 22.0)
        } else {
            (0.0, 14.0)
        };
        draw_transformed_card(
            canvas,
            &card,
            shadow_ref,
            &CardPlacement {
                center_x: slot.center_x,
                center_y: slot.center_y,
                angle_deg: 0.0,
                opacity: slot.opacity,
                shadow_offset,
            },
        );
    }
}

fn draw_staggered_masonry_portrait(
    canvas: &mut Pixmap,
    posters: &[DecodedPoster],
    palette: &CoverPalette,
) {
    // 2-column staggered masonry gallery (436x654 cards, 24px gap) bleeding off top edge.
    let card_w = 436u32;
    let card_h = 654u32;
    let radius = 22.0_f32;
    let slots: [(f32, f32, usize, f32); 5] = [
        (270.0, -230.0, 3, 0.80),
        (730.0, 270.0, 1, 0.98),
        (270.0, 448.0, 0, 1.0),
        (730.0, 948.0, 2, 0.92),
        (270.0, 1126.0, 4, 0.86),
    ];

    if posters.is_empty() {
        let Some(glass) = build_glass_placeholder_card(card_w, card_h, radius, palette, 44) else {
            return;
        };
        for (cx, cy, _, opacity) in slots {
            draw_transformed_card(
                canvas,
                &glass,
                None,
                &CardPlacement {
                    center_x: cx,
                    center_y: cy,
                    angle_deg: 0.0,
                    opacity: opacity * 0.82,
                    shadow_offset: (0.0, 0.0),
                },
            );
        }
        return;
    }

    let shadow = build_card_shadow(card_w, card_h, radius, 22, 165);
    let shadow_ref = shadow.as_ref().map(|(pm, pad)| (pm, *pad));

    for (cx, cy, idx, opacity) in slots {
        let src = &posters[idx % posters.len()].image;
        let border_alpha = if idx == 0 { 96 } else { 72 };
        if let Some(card) = build_rounded_card(src, card_w, card_h, radius, border_alpha) {
            draw_transformed_card(
                canvas,
                &card,
                shadow_ref,
                &CardPlacement {
                    center_x: cx,
                    center_y: cy,
                    angle_deg: 0.0,
                    opacity,
                    shadow_offset: (0.0, 16.0),
                },
            );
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
    stroke_rounded_rect_gradient(
        &mut card,
        (
            1.0,
            1.0,
            (w as f32 - 2.0).max(1.0),
            (h as f32 - 2.0).max(1.0),
        ),
        (radius - 1.0).max(0.0),
        2.0,
        vec![
            GradientStop::new(0.0, rgba([255, 255, 255], 88)),
            GradientStop::new(0.5, rgba([255, 255, 255], 42)),
            GradientStop::new(1.0, rgba([255, 255, 255], 16)),
        ],
        None,
    );
    Some(card)
}

fn draw_empty_diagonal_motif(canvas: &mut Pixmap, palette: &CoverPalette, spec: &TiltedGridSpec) {
    let Some(card) =
        build_glass_placeholder_card(spec.card_w, spec.card_h, spec.radius, palette, 46)
    else {
        return;
    };
    let step_x = spec.card_w as f32 + spec.gap;
    let step_y = spec.card_h as f32 + spec.gap;
    let rad = spec.angle_deg.to_radians();
    let (cos_a, sin_a) = (rad.cos(), rad.sin());
    for row in 0..3 {
        for col in 0..3 {
            let local_x = (col as f32 - 1.0) * step_x;
            let local_y = (row as f32 - 1.0) * step_y + (col as f32 - 1.0) * spec.col_stagger;
            let cx = spec.origin.0 + local_x * cos_a - local_y * sin_a;
            let cy = spec.origin.1 + local_x * sin_a + local_y * cos_a;
            draw_transformed_card(
                canvas,
                &card,
                None,
                &CardPlacement {
                    center_x: cx,
                    center_y: cy,
                    angle_deg: spec.angle_deg,
                    opacity: if col == 0 { 0.58 } else { 0.78 },
                    shadow_offset: (0.0, 0.0),
                },
            );
        }
    }
}

fn draw_empty_fan_motif(canvas: &mut Pixmap, palette: &CoverPalette, spec: &FanShowcaseSpec) {
    if let Some(outer) = build_glass_placeholder_card(
        spec.outer_size.0,
        spec.outer_size.1,
        spec.outer_radius,
        palette,
        30,
    ) {
        for (center, angle) in [
            (spec.outer_left_center, -spec.outer_angle_deg),
            (spec.outer_right_center, spec.outer_angle_deg),
        ] {
            draw_transformed_card(
                canvas,
                &outer,
                None,
                &CardPlacement {
                    center_x: center.0,
                    center_y: center.1,
                    angle_deg: angle,
                    opacity: 0.62,
                    shadow_offset: (0.0, 0.0),
                },
            );
        }
    }
    if let Some(inner) = build_glass_placeholder_card(
        spec.inner_size.0,
        spec.inner_size.1,
        spec.inner_radius,
        palette,
        42,
    ) {
        for (center, angle) in [
            (spec.inner_left_center, -spec.inner_angle_deg),
            (spec.inner_right_center, spec.inner_angle_deg),
        ] {
            draw_transformed_card(
                canvas,
                &inner,
                None,
                &CardPlacement {
                    center_x: center.0,
                    center_y: center.1,
                    angle_deg: angle,
                    opacity: 0.78,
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
        62,
    ) {
        draw_transformed_card(
            canvas,
            &hero,
            None,
            &CardPlacement {
                center_x: spec.hero_center.0,
                center_y: spec.hero_center.1,
                angle_deg: 0.0,
                opacity: 0.94,
                shadow_offset: (0.0, 0.0),
            },
        );
    }
}

// =============================================================================
// Shared Cinema Typography & Glowing Accent Ornaments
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
    let scale = ctx.font_scale.multiplier();
    let title_style = make_title_style(
        spec.title_size * scale,
        spec.title_min_size * scale,
        spec.max_width,
        TextAlign::Left,
    );
    let subtitle_style = make_subtitle_style(
        spec.subtitle_size * scale,
        spec.subtitle_tracking,
        spec.max_width,
        TextAlign::Left,
    );

    let title_m = measure_text_block(ctx.title, &ctx.fonts.title_chain, &title_style);
    let subtitle_m = measure_text_block(ctx.subtitle, &ctx.fonts.subtitle_chain, &subtitle_style);

    let accent_h = 8.0_f32;
    let gap_title_accent = if title_m.line_count > 0 { 28.0 } else { 0.0 };
    let gap_accent_sub = if subtitle_m.line_count > 0 { 26.0 } else { 0.0 };
    let total_h = title_m.height + gap_title_accent + accent_h + gap_accent_sub + subtitle_m.height;
    let mut cursor_y = (spec.center_y - total_h * 0.5).max(72.0);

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

    draw_accent_ornament(
        canvas,
        spec.left_x,
        cursor_y,
        spec.accent_width,
        accent_h,
        ctx.palette,
        false,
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
    let scale = ctx.font_scale.multiplier();
    let title_style = make_title_style(
        spec.title_size * scale,
        spec.title_min_size * scale,
        spec.max_width,
        TextAlign::Left,
    );
    let subtitle_style = make_subtitle_style(
        spec.subtitle_size * scale,
        spec.subtitle_tracking,
        spec.max_width,
        TextAlign::Left,
    );

    let title_m = measure_text_block(ctx.title, &ctx.fonts.title_chain, &title_style);
    let subtitle_m = measure_text_block(ctx.subtitle, &ctx.fonts.subtitle_chain, &subtitle_style);
    let accent_h = 8.0_f32;
    let gap_1 = 24.0_f32;
    let gap_2 = if subtitle_m.line_count > 0 { 22.0 } else { 0.0 };
    let total_h = title_m.height + accent_h + subtitle_m.height + gap_1 + gap_2;
    let mut cursor_y = (spec.bottom_y - total_h).max(56.0);

    if spec.accent_above {
        draw_accent_ornament(
            canvas,
            spec.left_x,
            cursor_y,
            spec.accent_width,
            accent_h,
            ctx.palette,
            false,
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
        draw_accent_ornament(
            canvas,
            spec.left_x,
            cursor_y,
            spec.accent_width,
            accent_h,
            ctx.palette,
            false,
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

struct CenteredBottomTypographySpec {
    center_x: f32,
    bottom_y: f32,
    max_width: f32,
    title_size: f32,
    title_min_size: f32,
    subtitle_size: f32,
    subtitle_tracking: f32,
    accent_width: f32,
}

fn draw_centered_bottom_typography(
    canvas: &mut Pixmap,
    ctx: &TemplateRenderContext<'_>,
    spec: CenteredBottomTypographySpec,
) {
    let scale = ctx.font_scale.multiplier();
    let title_style = make_title_style(
        spec.title_size * scale,
        spec.title_min_size * scale,
        spec.max_width,
        TextAlign::Center,
    );
    let subtitle_style = make_subtitle_style(
        spec.subtitle_size * scale,
        spec.subtitle_tracking,
        spec.max_width,
        TextAlign::Center,
    );

    let title_m = measure_text_block(ctx.title, &ctx.fonts.title_chain, &title_style);
    let subtitle_m = measure_text_block(ctx.subtitle, &ctx.fonts.subtitle_chain, &subtitle_style);
    let accent_h = 7.0_f32;
    let gap_1 = 24.0_f32;
    let gap_2 = if subtitle_m.line_count > 0 { 22.0 } else { 0.0 };
    let total_h = accent_h + gap_1 + title_m.height + gap_2 + subtitle_m.height;
    let mut cursor_y = (spec.bottom_y - total_h).max(820.0);

    draw_accent_ornament(
        canvas,
        spec.center_x - spec.accent_width * 0.5,
        cursor_y,
        spec.accent_width,
        accent_h,
        ctx.palette,
        true,
    );
    cursor_y += accent_h + gap_1;

    if title_m.line_count > 0 {
        draw_text_block(
            canvas,
            ctx.title,
            &ctx.fonts.title_chain,
            spec.center_x,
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
            spec.center_x,
            cursor_y,
            &subtitle_style,
        );
    }
}

fn draw_accent_ornament(
    canvas: &mut Pixmap,
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    palette: &CoverPalette,
    centered: bool,
) {
    let r = height * 0.5;
    // Soft ambient bloom halo behind the accent bar.
    fill_rounded_rect(
        canvas,
        x - 5.0,
        y - 4.0,
        width + 10.0,
        height + 8.0,
        r + 4.0,
        rgba(palette.accent, 46),
    );

    // Dual-tone gradient pill bar.
    fill_gradient_rounded_rect(
        canvas,
        (x, y, width, height),
        r,
        (x, y),
        (x + width, y),
        vec![
            GradientStop::new(0.0, rgba([255, 255, 255], 240)),
            GradientStop::new(0.32, rgba(palette.accent, 255)),
            GradientStop::new(1.0, rgba(palette.highlight, 235)),
        ],
    );

    // Translucent jewel accent dot(s).
    if centered {
        fill_rounded_rect(
            canvas,
            x - height - 10.0,
            y,
            height,
            height,
            r,
            rgba(palette.accent, 165),
        );
        fill_rounded_rect(
            canvas,
            x + width + 10.0,
            y,
            height,
            height,
            r,
            rgba(palette.accent, 165),
        );
    } else {
        fill_rounded_rect(
            canvas,
            x + width + 12.0,
            y,
            height,
            height,
            r,
            rgba(palette.accent, 180),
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
        min_font_size: min_font_size.min(font_size),
        tracking: 3.0,
        color: [255, 255, 255, 255],
        shadow_color: [0, 0, 0, 165],
        shadow_offset: (0.0, 6.0),
        shadow_blur: 11,
        max_width,
        max_lines: 2,
        line_height_factor: 1.14,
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
        min_font_size: (18.0_f32).min(font_size),
        tracking,
        color: [240, 245, 255, 224],
        shadow_color: [0, 0, 0, 145],
        shadow_offset: (0.0, 3.5),
        shadow_blur: 7,
        max_width,
        max_lines: 1,
        line_height_factor: 1.15,
        align,
    }
}
