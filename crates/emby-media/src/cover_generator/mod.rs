//! Pure-Rust Library & Collection Cover Generator Engine.

pub mod draw;
pub mod fonts;
pub mod palette;
pub mod templates;

use std::io::Cursor;
use std::path::PathBuf;

use emby_core::cover_generator::{
    CoverAspectRatio, CoverColorMode, CoverFontScale, CoverImageFormat, CoverTemplate,
    DEFAULT_COVER_BG_COLOR, DEFAULT_COVER_ENGLISH_FONT, DEFAULT_COVER_FONT,
};
use image::{DynamicImage, ImageFormat, RgbImage, codecs::jpeg::JpegEncoder};
use thiserror::Error;
use tiny_skia::Pixmap;
use tracing::warn;

pub use fonts::{CoverFontInfo, evict_cached_font, list_available_fonts, validate_font_bytes};
pub use palette::{
    CoverPalette, DEFAULT_BG_RGB, derive_palette, extract_dominant_color, format_hex_color,
    parse_hex_color,
};

const MAX_POSTER_INPUT_BYTES: usize = 32 * 1024 * 1024;
const MAX_POSTER_DIMENSION: u32 = 8192;
const MAX_POSTER_DECODE_ALLOC: u64 = 128 * 1024 * 1024;
const MAX_DECODED_POSTERS: usize = 12;
const MAX_CARD_POSTER_EDGE: u32 = 1024;
const MAX_HERO_POSTER_EDGE: u32 = 1920;
const COVER_JPEG_QUALITY: u8 = 90;

#[derive(Debug, Error)]
pub enum CoverRenderError {
    #[error("Failed to allocate cover canvas ({width}x{height})")]
    CanvasAllocation { width: u32, height: u32 },
    #[error("Failed to encode rendered cover image: {0}")]
    ImageEncode(String),
}

pub fn artwork_requirements(template: CoverTemplate, ratio: CoverAspectRatio) -> (usize, bool) {
    match template {
        CoverTemplate::DiagonalCollage | CoverTemplate::GridCollage => (9, false),
        CoverTemplate::LayeredFan => (5, false),
        CoverTemplate::HeroBackdrop => (4, !ratio.is_portrait()),
    }
}

/// Raw source artwork bytes supplied to the cover renderer.
#[derive(Debug, Clone)]
pub struct CoverPosterInput {
    pub bytes: Vec<u8>,
    pub is_backdrop: bool,
}

/// Complete rendering specification for a library or collection cover.
#[derive(Debug, Clone)]
pub struct CoverRenderInput {
    pub template: CoverTemplate,
    pub aspect_ratio: CoverAspectRatio,
    pub title: String,
    pub subtitle: String,
    pub font: String,
    pub english_font: String,
    pub font_scale: CoverFontScale,
    pub color_mode: CoverColorMode,
    pub bg_color: String,
    pub output_format: CoverImageFormat,
    pub posters: Vec<CoverPosterInput>,
    pub data_dir: PathBuf,
}

impl Default for CoverRenderInput {
    fn default() -> Self {
        Self {
            template: CoverTemplate::default(),
            aspect_ratio: CoverAspectRatio::default(),
            title: String::new(),
            subtitle: String::new(),
            font: DEFAULT_COVER_FONT.to_string(),
            english_font: DEFAULT_COVER_ENGLISH_FONT.to_string(),
            font_scale: CoverFontScale::default(),
            color_mode: CoverColorMode::default(),
            bg_color: DEFAULT_COVER_BG_COLOR.to_string(),
            output_format: CoverImageFormat::default(),
            posters: Vec::new(),
            data_dir: PathBuf::new(),
        }
    }
}

/// Encoded cover image output plus resolved canvas metadata.
#[derive(Debug, Clone)]
pub struct RenderedCover {
    pub bytes: Vec<u8>,
    pub content_type: &'static str,
    pub width: u32,
    pub height: u32,
    pub palette_hex: String,
}

/// Render a high-craft library or collection cover purely in Rust.
pub fn render_cover(input: &CoverRenderInput) -> Result<RenderedCover, CoverRenderError> {
    let (width, height) = input.aspect_ratio.dimensions();
    let decoded_posters = decode_poster_inputs(&input.posters, input.template);

    let base_rgb = match input.color_mode {
        CoverColorMode::Custom => parse_hex_color(&input.bg_color).unwrap_or(DEFAULT_BG_RGB),
        CoverColorMode::AutoPalette => {
            palette::extract_dominant_color_refs(decoded_posters.iter().map(|p| &p.image))
        }
    };
    let palette = derive_palette(base_rgb);
    let palette_hex = format_hex_color(base_rgb);

    let title = input.title.trim();
    let subtitle = input.subtitle.trim();
    let loaded_fonts = fonts::load_cover_fonts_for_text(
        &input.font,
        &input.english_font,
        &input.data_dir,
        title,
        subtitle,
    );

    let mut canvas =
        Pixmap::new(width, height).ok_or(CoverRenderError::CanvasAllocation { width, height })?;

    let ctx = templates::TemplateRenderContext {
        title,
        subtitle,
        font_scale: input.font_scale,
        palette: &palette,
        fonts: &loaded_fonts,
        posters: &decoded_posters,
    };
    templates::render_template(&mut canvas, input.template, input.aspect_ratio, &ctx);

    let encoded = encode_canvas(&canvas, input.output_format)?;
    Ok(RenderedCover {
        bytes: encoded,
        content_type: input.output_format.content_type(),
        width,
        height,
        palette_hex,
    })
}

fn decode_poster_inputs(
    inputs: &[CoverPosterInput],
    template: CoverTemplate,
) -> Vec<templates::DecodedPoster> {
    let mut decoded = Vec::with_capacity(inputs.len().min(MAX_DECODED_POSTERS));
    for (idx, item) in inputs.iter().take(MAX_DECODED_POSTERS).enumerate() {
        if item.bytes.is_empty() || item.bytes.len() > MAX_POSTER_INPUT_BYTES {
            warn!(
                bytes = item.bytes.len(),
                "Skipping cover poster outside allowed byte size"
            );
            continue;
        }
        let max_edge = if template == CoverTemplate::HeroBackdrop && (item.is_backdrop || idx == 0)
        {
            MAX_HERO_POSTER_EDGE
        } else {
            MAX_CARD_POSTER_EDGE
        };
        match decode_image_bounded(&item.bytes) {
            Ok(image) => {
                // Immediately shrink oversized posters before decoding the next
                // source so peak RAM never holds multiple full-res 4K/8K buffers.
                let bounded = if image.width() > max_edge || image.height() > max_edge {
                    image.resize(max_edge, max_edge, image::imageops::FilterType::Triangle)
                } else {
                    image
                };
                decoded.push(templates::DecodedPoster {
                    image: bounded,
                    is_backdrop: item.is_backdrop,
                });
            }
            Err(err) => {
                warn!(error = %err, "Skipping unreadable poster bytes during cover generation");
            }
        }
    }
    decoded
}

fn decode_image_bounded(source: &[u8]) -> Result<DynamicImage, image::ImageError> {
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_POSTER_DIMENSION);
    limits.max_image_height = Some(MAX_POSTER_DIMENSION);
    limits.max_alloc = Some(MAX_POSTER_DECODE_ALLOC);

    let mut reader = image::ImageReader::new(Cursor::new(source)).with_guessed_format()?;
    reader.limits(limits);
    reader.decode()
}

fn encode_canvas(canvas: &Pixmap, format: CoverImageFormat) -> Result<Vec<u8>, CoverRenderError> {
    let width = canvas.width();
    let height = canvas.height();
    let mut rgb_bytes = Vec::with_capacity(width as usize * height as usize * 3);
    for px in canvas.pixels() {
        let c = px.demultiply();
        rgb_bytes.push(c.red());
        rgb_bytes.push(c.green());
        rgb_bytes.push(c.blue());
    }
    let rgb = RgbImage::from_raw(width, height, rgb_bytes).ok_or_else(|| {
        CoverRenderError::ImageEncode("Failed to assemble RGB buffer from canvas".to_string())
    })?;

    let mut out = Vec::new();
    match format {
        CoverImageFormat::Jpeg => {
            let mut encoder = JpegEncoder::new_with_quality(&mut out, COVER_JPEG_QUALITY);
            encoder
                .encode_image(&rgb)
                .map_err(|err| CoverRenderError::ImageEncode(err.to_string()))?;
        }
        CoverImageFormat::Webp => {
            DynamicImage::ImageRgb8(rgb)
                .write_to(&mut Cursor::new(&mut out), ImageFormat::WebP)
                .map_err(|err| CoverRenderError::ImageEncode(err.to_string()))?;
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{GenericImageView, Rgb};

    fn make_synthetic_poster(width: u32, height: u32, accent: [u8; 3]) -> Vec<u8> {
        let img = RgbImage::from_fn(width, height, |x, y| {
            let fx = (x * 255 / width.max(1)) as u8;
            let fy = (y * 255 / height.max(1)) as u8;
            let stripe = if ((x / 18) + (y / 18)) % 2 == 0 {
                24u8
            } else {
                0u8
            };
            Rgb([
                accent[0].saturating_sub(fx / 4).saturating_add(stripe),
                accent[1].saturating_sub(fy / 4).saturating_add(stripe),
                accent[2].saturating_add(fx / 5),
            ])
        });
        let mut buf = Vec::new();
        JpegEncoder::new_with_quality(&mut buf, 85)
            .encode_image(&img)
            .unwrap();
        buf
    }

    fn sample_posters() -> Vec<CoverPosterInput> {
        vec![
            CoverPosterInput {
                bytes: make_synthetic_poster(240, 360, [215, 62, 54]),
                is_backdrop: false,
            },
            CoverPosterInput {
                bytes: make_synthetic_poster(240, 360, [48, 128, 224]),
                is_backdrop: false,
            },
            CoverPosterInput {
                bytes: make_synthetic_poster(240, 360, [235, 168, 42]),
                is_backdrop: false,
            },
            CoverPosterInput {
                bytes: make_synthetic_poster(320, 180, [46, 178, 146]),
                is_backdrop: true,
            },
            CoverPosterInput {
                bytes: make_synthetic_poster(240, 360, [152, 74, 210]),
                is_backdrop: false,
            },
        ]
    }

    fn assert_non_uniform_image(img: &DynamicImage) {
        let rgb = img.to_rgb8();
        let (w, h) = rgb.dimensions();
        let mut min_luma = u16::MAX;
        let mut max_luma = 0u16;
        for gy in 0..16 {
            let y = (gy * h) / 16;
            for gx in 0..16 {
                let x = (gx * w) / 16;
                let [r, g, b] = rgb.get_pixel(x, y).0;
                let luma = u16::from(r) + u16::from(g) + u16::from(b);
                min_luma = min_luma.min(luma);
                max_luma = max_luma.max(luma);
            }
        }
        assert!(
            max_luma.saturating_sub(min_luma) >= 18,
            "rendered cover looks blank/uniform (min_luma={min_luma}, max_luma={max_luma})"
        );
    }

    #[test]
    fn renders_all_templates_aspect_ratios_and_formats_with_posters() {
        let posters = sample_posters();

        for template in CoverTemplate::ALL {
            for aspect_ratio in CoverAspectRatio::ALL {
                let expected_dims = aspect_ratio.dimensions();
                for output_format in CoverImageFormat::ALL {
                    let input = CoverRenderInput {
                        template,
                        aspect_ratio,
                        title: "华语电影".to_string(),
                        subtitle: "CHINESE MOVIES".to_string(),
                        font: DEFAULT_COVER_FONT.to_string(),
                        english_font: DEFAULT_COVER_ENGLISH_FONT.to_string(),
                        font_scale: CoverFontScale::Standard,
                        color_mode: CoverColorMode::AutoPalette,
                        bg_color: DEFAULT_COVER_BG_COLOR.to_string(),
                        output_format,
                        posters: posters.clone(),
                        data_dir: PathBuf::new(),
                    };

                    let rendered = render_cover(&input).unwrap();
                    assert_eq!((rendered.width, rendered.height), expected_dims);
                    assert_eq!(rendered.content_type, output_format.content_type());
                    assert!(parse_hex_color(&rendered.palette_hex).is_some());

                    match output_format {
                        CoverImageFormat::Jpeg => {
                            assert!(
                                rendered.bytes.starts_with(b"\xff\xd8\xff"),
                                "expected JPEG magic bytes for {template:?}/{aspect_ratio:?}"
                            );
                        }
                        CoverImageFormat::Webp => {
                            assert!(
                                rendered.bytes.starts_with(b"RIFF")
                                    && rendered.bytes.get(8..12) == Some(b"WEBP"),
                                "expected WebP magic bytes for {template:?}/{aspect_ratio:?}"
                            );
                        }
                    }

                    let decoded = image::load_from_memory(&rendered.bytes).unwrap();
                    assert_eq!(decoded.dimensions(), expected_dims);
                    assert_non_uniform_image(&decoded);
                }
            }
        }
    }

    #[test]
    fn renders_all_templates_gracefully_with_zero_posters_and_custom_color() {
        for template in CoverTemplate::ALL {
            for aspect_ratio in CoverAspectRatio::ALL {
                let input = CoverRenderInput {
                    template,
                    aspect_ratio,
                    title: "空媒体库测试".to_string(),
                    subtitle: "MEDIA LIBRARY".to_string(),
                    color_mode: CoverColorMode::Custom,
                    bg_color: "#223344".to_string(),
                    output_format: CoverImageFormat::Jpeg,
                    posters: Vec::new(),
                    ..CoverRenderInput::default()
                };
                let rendered = render_cover(&input).unwrap();
                assert_eq!((rendered.width, rendered.height), aspect_ratio.dimensions());
                assert_eq!(rendered.palette_hex, "#223344");
                assert!(rendered.bytes.starts_with(b"\xff\xd8\xff"));
                let decoded = image::load_from_memory(&rendered.bytes).unwrap();
                assert_eq!(decoded.dimensions(), aspect_ratio.dimensions());
                assert_non_uniform_image(&decoded);
            }
        }
    }

    #[test]
    fn skips_corrupt_poster_bytes_without_failing_render() {
        let mut posters = vec![CoverPosterInput {
            bytes: b"definitely not an image".to_vec(),
            is_backdrop: false,
        }];
        posters.push(CoverPosterInput {
            bytes: make_synthetic_poster(240, 360, [32, 160, 210]),
            is_backdrop: false,
        });

        let input = CoverRenderInput {
            template: CoverTemplate::LayeredFan,
            aspect_ratio: CoverAspectRatio::Landscape16x9,
            title: "高分佳作".to_string(),
            subtitle: "TOP RATED".to_string(),
            posters,
            ..CoverRenderInput::default()
        };
        let rendered = render_cover(&input).unwrap();
        assert_eq!((rendered.width, rendered.height), (1920, 1080));
        assert_ne!(rendered.palette_hex, DEFAULT_COVER_BG_COLOR);
    }

    #[test]
    fn renders_all_font_scales_and_portrait_only_hero_backdrop() {
        let portrait_only_posters = vec![
            CoverPosterInput {
                bytes: make_synthetic_poster(240, 360, [215, 62, 54]),
                is_backdrop: false,
            },
            CoverPosterInput {
                bytes: make_synthetic_poster(240, 360, [48, 128, 224]),
                is_backdrop: false,
            },
        ];

        for font_scale in CoverFontScale::ALL {
            for template in CoverTemplate::ALL {
                let input = CoverRenderInput {
                    template,
                    aspect_ratio: CoverAspectRatio::Landscape16x9,
                    title: "CINEMA SHOWCASE".to_string(),
                    subtitle: "TOP RATED".to_string(),
                    font_scale,
                    posters: portrait_only_posters.clone(),
                    ..CoverRenderInput::default()
                };
                let rendered = render_cover(&input).unwrap();
                assert_eq!((rendered.width, rendered.height), (1920, 1080));
                let decoded = image::load_from_memory(&rendered.bytes).unwrap();
                assert_non_uniform_image(&decoded);
            }
        }
    }
}
