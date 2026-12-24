//! Pixel operations for resolved image plans. Each render owns its resize buffers.

use super::plan::{DEFAULT_JPEG_QUALITY, RenderImageFormat, RenderPlan, ResizeGeometry};
use super::{
    format_from_content_type, format_to_mime, library_fallback_primary_image_tag, stable_tag,
};
use emby_metadata::images::decode_image_with_limits;
use fast_image_resize::{FilterType, ResizeAlg, ResizeOptions, Resizer};
use image::{
    DynamicImage, GenericImageView, ImageError, ImageFormat, RgbImage, codecs::jpeg::JpegEncoder,
};
use std::io::Cursor;

pub(super) fn resize_dynamic_image(
    src: DynamicImage,
    geometry: ResizeGeometry,
) -> Result<DynamicImage, ImageError> {
    use DynamicImage::*;

    let options = ResizeOptions::new()
        .resize_alg(ResizeAlg::Convolution(FilterType::Lanczos3))
        .use_alpha(true);
    let (width, height, options) = match geometry {
        ResizeGeometry::Fit { width, height } => (width, height, options),
        ResizeGeometry::Fill { width, height } => (
            width,
            height,
            options.fit_into_destination(Some((0.5, 0.5))),
        ),
    };

    // Keep native channel counts and precision for every supported pixel type.
    let src = match src {
        ImageLuma8(_) | ImageLumaA8(_) | ImageRgb8(_) | ImageRgba8(_) | ImageLuma16(_)
        | ImageLumaA16(_) | ImageRgb16(_) | ImageRgba16(_) | ImageRgb32F(_) | ImageRgba32F(_) => {
            src
        }
        other => ImageRgba8(other.into_rgba8()),
    };
    let mut dst = DynamicImage::new(width, height, src.color());
    Resizer::new()
        .resize(&src, &mut dst, &options)
        .map_err(std::io::Error::other)?;
    Ok(dst)
}

/// JPEG has no alpha. Composite straight-alpha pixels over opaque black so
/// hidden color never leaks into the output, even at partially transparent edges.
fn composite_over_black(image: &DynamicImage) -> RgbImage {
    RgbImage::from_fn(image.width(), image.height(), |x, y| {
        let [r, g, b, alpha] = image.get_pixel(x, y).0;
        let composite = |channel: u8| ((u16::from(channel) * u16::from(alpha) + 127) / 255) as u8;
        image::Rgb([r, g, b].map(composite))
    })
}

pub(super) fn encode_dynamic_image(
    image: &DynamicImage,
    format: RenderImageFormat,
    jpeg_quality: Option<u8>,
) -> Result<(Vec<u8>, &'static str), ImageError> {
    let mut output = Vec::new();
    match format {
        RenderImageFormat::Jpeg => {
            let quality = jpeg_quality.unwrap_or(DEFAULT_JPEG_QUALITY).clamp(1, 100);
            let mut encoder = JpegEncoder::new_with_quality(&mut output, quality);
            match image {
                DynamicImage::ImageRgb8(rgb) => encoder.encode_image(rgb)?,
                DynamicImage::ImageLuma8(luma) => encoder.encode_image(luma)?,
                _ if image.color().has_alpha() => {
                    encoder.encode_image(&composite_over_black(image))?
                }
                _ => encoder.encode_image(&image.to_rgb8())?,
            }
        }
        RenderImageFormat::Png => {
            image.write_to(&mut Cursor::new(&mut output), ImageFormat::Png)?;
        }
        RenderImageFormat::WebP => {
            image.write_to(&mut Cursor::new(&mut output), ImageFormat::WebP)?;
        }
    }
    Ok((output, format.mime()))
}

pub(super) fn render_dynamic_image_with_plan(
    image: DynamicImage,
    plan: RenderPlan,
) -> Result<(Vec<u8>, &'static str), ImageError> {
    match plan {
        // A generated placeholder has pixels but no original file to stream.
        RenderPlan::Original => encode_dynamic_image(&image, RenderImageFormat::Png, None),
        RenderPlan::EncodeOnly {
            format,
            jpeg_quality,
        } => encode_dynamic_image(&image, format, jpeg_quality),
        RenderPlan::Resize {
            geometry,
            format,
            jpeg_quality,
        } => {
            let resized = resize_dynamic_image(image, geometry)?;
            encode_dynamic_image(&resized, format, jpeg_quality)
        }
    }
}

pub(super) fn render_bytes_with_plan(
    source: Vec<u8>,
    source_mime: &str,
    plan: RenderPlan,
) -> Result<(Vec<u8>, &'static str), ImageError> {
    if plan == RenderPlan::Original {
        let mime = format_from_content_type(source_mime)
            .map(format_to_mime)
            .unwrap_or("image/jpeg");
        return Ok((source, mime));
    }
    let image = decode_image_with_limits(&source)?;
    drop(source);
    render_dynamic_image_with_plan(image, plan)
}

pub(super) fn build_library_placeholder_image(library_id: i64) -> DynamicImage {
    let tag = library_fallback_primary_image_tag(library_id);
    let bytes = tag.as_bytes();
    let width = 512;
    let height = 288;
    let byte = |idx: usize| bytes.get(idx).copied().unwrap_or(b'0');
    let base = [
        36 + (byte(0) % 80),
        48 + (byte(5) % 80),
        60 + (byte(10) % 80),
    ];
    let accent = [
        96 + (byte(3) % 120),
        96 + (byte(8) % 120),
        96 + (byte(13) % 120),
    ];
    let img = image::ImageBuffer::from_fn(width, height, |x, y| {
        let mix = (((x * 255) / width + (y * 255) / height) / 2) as u8;
        let band = if x > width / 7 && x < width / 7 + 18 {
            34
        } else {
            0
        };
        image::Rgba([
            base[0].saturating_add(((accent[0] as u16 * mix as u16) / 512) as u8),
            base[1].saturating_add(((accent[1] as u16 * mix as u16) / 512) as u8),
            base[2].saturating_add(((accent[2] as u16 * mix as u16) / 512) as u8),
            255u8.saturating_sub(band),
        ])
    });
    DynamicImage::ImageRgba8(img)
}

pub(super) fn build_person_placeholder_image(seed: &str) -> DynamicImage {
    let tag = stable_tag(seed);
    let bytes = tag.as_bytes();
    let width = 300;
    let height = 450;
    let color = |idx: usize, base: u8, span: u8| {
        base.saturating_add(bytes.get(idx).copied().unwrap_or(b'0') % span)
    };
    let base = [color(0, 42, 62), color(5, 48, 58), color(10, 56, 54)];
    let accent = [color(3, 112, 90), color(8, 118, 86), color(13, 126, 78)];
    let img = image::ImageBuffer::from_fn(width, height, |x, y| {
        let mix = (((x * 255) / width + (y * 255) / height) / 2) as u8;
        let center_x = width / 2;
        let head_center_y = height / 3;
        let dx = x.abs_diff(center_x);
        let dy = y.abs_diff(head_center_y);
        let head = dx * dx + dy * dy < 54 * 54;
        let body = y > height / 2 && x > width / 5 && x < width - width / 5;
        let mut px = [
            base[0].saturating_add(((accent[0] as u16 * mix as u16) / 640) as u8),
            base[1].saturating_add(((accent[1] as u16 * mix as u16) / 640) as u8),
            base[2].saturating_add(((accent[2] as u16 * mix as u16) / 640) as u8),
            255,
        ];
        if head || body {
            px[0] = px[0].saturating_add(32);
            px[1] = px[1].saturating_add(32);
            px[2] = px[2].saturating_add(32);
        }
        image::Rgba(px)
    });
    DynamicImage::ImageRgba8(img)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ColorType, Rgb, Rgba, RgbaImage};

    #[test]
    fn simd_resize_downscales_rgb8_and_crops_fill_centered() {
        let source = DynamicImage::new_rgb8(640, 360);
        let (jpeg, mime) =
            encode_dynamic_image(&source, RenderImageFormat::Jpeg, Some(90)).unwrap();
        let plan = RenderPlan::Resize {
            geometry: ResizeGeometry::Fit {
                width: 100,
                height: 56,
            },
            format: RenderImageFormat::Jpeg,
            jpeg_quality: Some(90),
        };
        let (resized, mime) = render_bytes_with_plan(jpeg, mime, plan).unwrap();
        assert_eq!(mime, "image/jpeg");
        assert_eq!(image::guess_format(&resized).unwrap(), ImageFormat::Jpeg);
        assert_eq!(
            image::load_from_memory(&resized).unwrap().dimensions(),
            (100, 56)
        );

        let bordered = RgbImage::from_fn(400, 200, |x, _| {
            if (100..300).contains(&x) {
                Rgb([0, 255, 0])
            } else {
                Rgb([255, 0, 0])
            }
        });
        let cropped = resize_dynamic_image(
            DynamicImage::ImageRgb8(bordered),
            ResizeGeometry::Fill {
                width: 100,
                height: 100,
            },
        )
        .unwrap();
        let pixels = cropped.as_rgb8().unwrap();
        assert_eq!(pixels.dimensions(), (100, 100));
        for x in [5, 50, 94] {
            assert_eq!(pixels.get_pixel(x, 50), &Rgb([0, 255, 0]));
        }
    }

    #[test]
    fn resize_preserves_native_pixel_types_and_each_can_encode_to_jpeg() {
        let geometry = ResizeGeometry::Fit {
            width: 8,
            height: 8,
        };
        for color in [
            ColorType::L8,
            ColorType::La8,
            ColorType::Rgb8,
            ColorType::Rgba8,
            ColorType::L16,
            ColorType::La16,
            ColorType::Rgb16,
            ColorType::Rgba16,
            ColorType::Rgb32F,
            ColorType::Rgba32F,
        ] {
            let image = DynamicImage::new(16, 16, color);
            let resized = resize_dynamic_image(image, geometry).unwrap();
            assert_eq!(resized.color(), color);
            let (jpeg, _) = encode_dynamic_image(&resized, RenderImageFormat::Jpeg, None).unwrap();
            assert_eq!(image::load_from_memory(&jpeg).unwrap().dimensions(), (8, 8));
        }
    }

    #[test]
    fn simd_resize_preserves_transparent_edges_without_dark_halo_and_composites_png_to_jpeg() {
        let logo = RgbaImage::from_fn(64, 32, |x, _| {
            if x < 32 {
                Rgba([255, 255, 255, 255])
            } else {
                Rgba([0, 0, 0, 0])
            }
        });
        let resized = resize_dynamic_image(
            DynamicImage::ImageRgba8(logo),
            ResizeGeometry::Fit {
                width: 32,
                height: 16,
            },
        )
        .unwrap();
        let edge = resized.as_rgba8().unwrap();
        let mut has_partial_alpha = false;
        for x in 12..20 {
            let [r, g, b, alpha] = edge.get_pixel(x, 8).0;
            if alpha > 0 {
                has_partial_alpha |= alpha < 255;
                assert!(r >= 230 && g >= 230 && b >= 230, "dark edge at x={x}");
            }
        }
        assert!(has_partial_alpha);

        let transparent_green = RgbaImage::from_fn(64, 32, |x, _| {
            if x < 32 {
                Rgba([0, 255, 0, 0])
            } else {
                Rgba([255, 255, 255, 255])
            }
        });
        let (jpeg, mime) = encode_dynamic_image(
            &DynamicImage::ImageRgba8(transparent_green),
            RenderImageFormat::Jpeg,
            Some(90),
        )
        .unwrap();
        assert_eq!(mime, "image/jpeg");
        let decoded = image::load_from_memory(&jpeg).unwrap().into_rgb8();
        assert!(decoded.get_pixel(8, 16).0.iter().all(|&v| v < 20));
        assert!(decoded.get_pixel(48, 16).0.iter().all(|&v| v > 235));
    }

    #[test]
    fn partial_alpha_rounds_over_black_for_jpeg_and_survives_webp_conversion() {
        let pixel = Rgba([201, 100, 5, 128]);
        let image = DynamicImage::ImageRgba8(RgbaImage::from_pixel(4, 2, pixel));
        assert_eq!(composite_over_black(&image).get_pixel(0, 0).0, [101, 50, 3]);

        let (png, mime) = encode_dynamic_image(&image, RenderImageFormat::Png, None).unwrap();
        let plan = RenderPlan::EncodeOnly {
            format: RenderImageFormat::WebP,
            jpeg_quality: None,
        };
        let (webp, mime) = render_bytes_with_plan(png, mime, plan).unwrap();
        assert_eq!(mime, "image/webp");
        assert_eq!(image::guess_format(&webp).unwrap(), ImageFormat::WebP);
        let decoded = image::load_from_memory(&webp).unwrap();
        assert_eq!(decoded.dimensions(), (4, 2));
        assert_eq!(decoded.get_pixel(0, 0), pixel);
    }

    #[test]
    fn placeholder_builders_generate_direct_dynamic_images() {
        let library = build_library_placeholder_image(42);
        let person = build_person_placeholder_image("actor");
        assert_eq!(library.dimensions(), (512, 288));
        assert_eq!(person.dimensions(), (300, 450));
        assert_eq!(library.as_rgba8().unwrap().get_pixel(74, 0)[3], 221);
        assert_eq!(person.as_rgba8().unwrap().get_pixel(150, 150)[3], 255);
        let (png, mime) = render_dynamic_image_with_plan(library, RenderPlan::Original).unwrap();
        assert_eq!(mime, "image/png");
        assert_eq!(image::guess_format(&png).unwrap(), ImageFormat::Png);
    }

    #[test]
    fn original_bytes_skip_decode_and_keep_the_source_mime() {
        let source = b"GIF89a".to_vec();
        let (bytes, mime) =
            render_bytes_with_plan(source, "image/gif", RenderPlan::Original).unwrap();
        assert_eq!(bytes, b"GIF89a");
        assert_eq!(mime, "image/gif");
    }
}
