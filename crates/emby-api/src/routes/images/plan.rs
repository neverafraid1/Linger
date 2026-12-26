//! Resolve the representation before opening or decoding the source image.

use super::{ImageQuery, format_from_content_type, quoted_etag};
use crate::middleware::etag::if_none_match_matches;
use axum::{
    body::Body,
    http::{HeaderMap, StatusCode, header},
    response::Response,
};
use sha2::{Digest, Sha256};

pub(super) const IMAGE_CACHE_CONTROL_IMMUTABLE: &str = "public, max-age=31536000, immutable";
pub(super) const IMAGE_CACHE_CONTROL_REVALIDATE: &str = "public, max-age=0, must-revalidate";
pub(super) const DEFAULT_JPEG_QUALITY: u8 = 90;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RenderImageFormat {
    Jpeg,
    Png,
    WebP,
}

impl RenderImageFormat {
    pub(super) fn from_request(requested: Option<&str>, source_mime: &str) -> Self {
        requested
            .and_then(|value| Self::from_extension(&value.trim().to_ascii_lowercase()))
            .or_else(|| Self::from_source_mime(source_mime))
            .unwrap_or(Self::Jpeg)
    }

    pub(super) fn from_source_mime(source_mime: &str) -> Option<Self> {
        format_from_content_type(source_mime).and_then(Self::from_extension)
    }

    fn from_extension(extension: &str) -> Option<Self> {
        match extension {
            "jpg" | "jpeg" => Some(Self::Jpeg),
            "png" => Some(Self::Png),
            "webp" => Some(Self::WebP),
            _ => None,
        }
    }

    pub(super) fn mime(self) -> &'static str {
        match self {
            Self::Jpeg => "image/jpeg",
            Self::Png => "image/png",
            Self::WebP => "image/webp",
        }
    }

    pub(super) fn extension(self) -> &'static str {
        match self {
            Self::Jpeg => "jpg",
            Self::Png => "png",
            Self::WebP => "webp",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ResizeGeometry {
    Fit { width: u32, height: u32 },
    Fill { width: u32, height: u32 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RenderPlan {
    Original,
    EncodeOnly {
        format: RenderImageFormat,
        jpeg_quality: Option<u8>,
    },
    Resize {
        geometry: ResizeGeometry,
        format: RenderImageFormat,
        jpeg_quality: Option<u8>,
    },
}

pub(super) fn query_has_dimension_bounds(q: &ImageQuery) -> bool {
    [q.width, q.height, q.max_width, q.max_height]
        .into_iter()
        .flatten()
        .any(|value| value > 0)
}

/// Only an exact two-axis box can crop or upscale. Fit dimensions are final
/// output sizes so equivalent bounds share both a cache key and a validator.
fn resize_geometry((src_w, src_h): (u32, u32), q: &ImageQuery) -> Option<ResizeGeometry> {
    if let (Some(width), Some(height)) = (q.width, q.height) {
        return ((width, height) != (src_w, src_h))
            .then_some(ResizeGeometry::Fill { width, height });
    }

    let bound_w = q.width.or(q.max_width).unwrap_or(src_w);
    let bound_h = q.height.or(q.max_height).unwrap_or(src_h);
    if src_w <= bound_w && src_h <= bound_h {
        return None;
    }
    let ratio = (bound_w as f64 / src_w as f64).min(bound_h as f64 / src_h as f64);
    let scale = |size: u32, bound: u32| {
        ((size as f64 * ratio).round() as u64).clamp(1, bound as u64) as u32
    };
    let width = scale(src_w, bound_w);
    let height = scale(src_h, bound_h);
    ((width, height) != (src_w, src_h)).then_some(ResizeGeometry::Fit { width, height })
}

/// None asks the caller to look up dimensions before deciding whether to render.
pub(super) fn plan_render(
    source_dimensions: Option<(u32, u32)>,
    source_mime: &str,
    q: &ImageQuery,
) -> Option<RenderPlan> {
    let q = q.clone().normalized();
    let has_bounds = query_has_dimension_bounds(&q);
    let geometry = if has_bounds {
        let dimensions = source_dimensions.filter(|&(w, h)| w > 0 && h > 0)?;
        resize_geometry(dimensions, &q)
    } else {
        None
    };

    // A source such as GIF can pass through even though we cannot encode it.
    if !has_bounds && q.format.is_none() && q.quality.is_none() {
        return Some(RenderPlan::Original);
    }
    let source_format = RenderImageFormat::from_source_mime(source_mime);
    let format = RenderImageFormat::from_request(q.format.as_deref(), source_mime);
    let format_changed = source_format != Some(format);
    let (jpeg_quality, recompress) = match format {
        RenderImageFormat::Jpeg => {
            let explicit = q.quality.map(|value| value.clamp(1, 100) as u8);
            (
                Some(explicit.unwrap_or(DEFAULT_JPEG_QUALITY)),
                explicit.is_some(),
            )
        }
        RenderImageFormat::Png | RenderImageFormat::WebP => (None, false),
    };

    Some(match geometry {
        Some(geometry) => RenderPlan::Resize {
            geometry,
            format,
            jpeg_quality,
        },
        None if format_changed || recompress => RenderPlan::EncodeOnly {
            format,
            jpeg_quality,
        },
        None => RenderPlan::Original,
    })
}

fn sha256_prefix_16(input: &str) -> String {
    hex::encode(&Sha256::digest(input.as_bytes())[..8])
}

pub(super) fn canonical_v2_cache_key(source_tag: &str, plan: RenderPlan) -> Option<String> {
    let (geometry, format, jpeg_quality) = match plan {
        RenderPlan::Original => return None,
        RenderPlan::EncodeOnly {
            format,
            jpeg_quality,
        } => (None, format, jpeg_quality),
        RenderPlan::Resize {
            geometry,
            format,
            jpeg_quality,
        } => (Some(geometry), format, jpeg_quality),
    };
    let (mode, width, height) = match geometry {
        // Backfilling source dimensions must never change an encode-only key.
        None => ("enc", 0, 0),
        Some(ResizeGeometry::Fit { width, height }) => ("fit", width, height),
        Some(ResizeGeometry::Fill { width, height }) => ("fill", width, height),
    };
    let source_key = sha256_prefix_16(source_tag);
    let q = jpeg_quality.unwrap_or(0);
    let ext = format.extension();
    Some(format!(
        "v2_{source_key}_{mode}_{width}x{height}_q{q}.{ext}"
    ))
}

pub(super) fn placeholder_key(source_tag: &str, key: Option<String>) -> String {
    key.unwrap_or_else(|| format!("v2_{}_orig_0x0_q0.png", sha256_prefix_16(source_tag)))
}

#[cfg(test)]
pub(super) fn effective_etag_tag(source_tag: &str, plan: RenderPlan) -> String {
    etag_for_key(
        source_tag,
        canonical_v2_cache_key(source_tag, plan).as_deref(),
    )
}

pub(super) fn etag_for_key(source_tag: &str, key: Option<&str>) -> String {
    match key {
        None => source_tag.to_owned(),
        Some(key) => format!("{source_tag}-{}", sha256_prefix_16(key)),
    }
}

pub(super) fn image_cache_control_for_query(
    q: &ImageQuery,
    current_source_tag: &str,
) -> &'static str {
    if q.matches_current_tag(current_source_tag) {
        IMAGE_CACHE_CONTROL_IMMUTABLE
    } else {
        IMAGE_CACHE_CONTROL_REVALIDATE
    }
}

pub(crate) fn not_modified_image_response_with_cache_control(
    headers: &HeaderMap,
    etag_tag: &str,
    cache_control: &'static str,
) -> Option<Response> {
    let condition = headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .map(|value| String::from_utf8_lossy(value.as_bytes()))
        .collect::<Vec<_>>()
        .join(",");
    if condition.is_empty() {
        return None;
    }
    let expected = quoted_etag(etag_tag);
    if !if_none_match_matches(&condition, &expected) {
        return None;
    }
    Response::builder()
        .status(StatusCode::NOT_MODIFIED)
        .header(header::ETAG, expected)
        .header(header::CACHE_CONTROL, cache_control)
        .body(Body::empty())
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use RenderImageFormat::{Jpeg, Png, WebP};
    use RenderPlan::{EncodeOnly, Original, Resize};
    use ResizeGeometry::{Fill, Fit};
    use axum::{body::HttpBody, http::HeaderValue};
    use emby_metadata::images::MAX_RENDER_DIMENSION;

    fn plan(dimensions: Option<(u32, u32)>, mime: &str, params: &str) -> Option<RenderPlan> {
        let query = serde_urlencoded::from_str(params).unwrap();
        plan_render(dimensions, mime, &query)
    }

    #[test]
    fn plan_render_matrix_avoids_redundant_work_and_preserves_jpeg_quality() {
        for mime in ["image/png", "image/webp"] {
            for params in ["quality=80", "quality=90"] {
                assert_eq!(plan(None, mime, params), Some(Original));
            }
        }
        for width in [360, 500, 720] {
            let params = format!("maxWidth={width}&quality=90");
            assert_eq!(plan(Some((300, 120)), "image/png", &params), Some(Original));
        }
        assert_eq!(
            plan(None, "image/jpeg", "quality=80"),
            Some(EncodeOnly {
                format: Jpeg,
                jpeg_quality: Some(80),
            })
        );

        let source = Some((640, 360));
        for mime in ["image/jpeg", "image/gif"] {
            assert_eq!(
                plan(source, mime, "maxWidth=100"),
                Some(Resize {
                    geometry: Fit {
                        width: 100,
                        height: 56,
                    },
                    format: Jpeg,
                    jpeg_quality: Some(90),
                })
            );
        }
        for params in [
            "width=640&height=360",
            "width=1000",
            "maxWidth=800&maxHeight=600",
        ] {
            assert_eq!(plan(source, "image/jpeg", params), Some(Original));
        }
        assert_eq!(
            plan(source, "image/jpeg", "width=100&height=50"),
            Some(Resize {
                geometry: Fill {
                    width: 100,
                    height: 50,
                },
                format: Jpeg,
                jpeg_quality: Some(90),
            })
        );
        for params in ["width=1", "height=1", "maxWidth=1", "maxHeight=1"] {
            for unknown in [None, Some((0, 360)), Some((640, 0))] {
                assert_eq!(plan(unknown, "image/jpeg", params), None);
            }
        }
        assert_eq!(plan(None, "image/gif", ""), Some(Original));
    }

    #[test]
    fn planner_normalizes_bounds_formats_and_quality_before_selecting_a_transform() {
        let ignored = "maxWidth=0&width=0&maxHeight=0&height=0&quality=0&format=tiff";
        assert_eq!(plan(None, "image/gif", ignored), Some(Original));
        assert_eq!(plan(None, "image/jpeg", "format=JpG"), Some(Original));
        assert_eq!(
            plan(Some((50, 50)), "image/gif", "maxWidth=100"),
            Some(EncodeOnly {
                format: Jpeg,
                jpeg_quality: Some(90),
            })
        );
        assert_eq!(
            plan(None, "image/png", "format=JPEG&quality=150"),
            Some(EncodeOnly {
                format: Jpeg,
                jpeg_quality: Some(100),
            })
        );
        assert_eq!(
            plan(None, "image/gif", "format=WebP&quality=80"),
            Some(EncodeOnly {
                format: WebP,
                jpeg_quality: None,
            })
        );
        assert_eq!(
            plan(Some((1, 1000)), "image/png", "width=5&maxHeight=2"),
            Some(Resize {
                geometry: Fit {
                    width: 1,
                    height: 2,
                },
                format: Png,
                jpeg_quality: None,
            })
        );
        assert_eq!(
            plan(Some((50, 50)), "image/png", "width=99999&height=80"),
            Some(Resize {
                geometry: Fill {
                    width: MAX_RENDER_DIMENSION,
                    height: 80,
                },
                format: Png,
                jpeg_quality: None,
            })
        );
    }

    #[test]
    fn canonical_v2_key_and_etag_collapse_equivalents_and_separate_variants() {
        let tag = "tag1";
        let key = "75e8dafb2eb89a1d";
        assert_eq!(sha256_prefix_16(tag), key);
        let source = Some((400, 200));
        let cache_key = |plan| canonical_v2_cache_key(tag, plan).unwrap();
        let etag = |plan| effective_etag_tag(tag, plan);
        assert_eq!(canonical_v2_cache_key(tag, Original), None);
        assert_eq!(etag(Original), tag);
        assert_eq!(
            placeholder_key(tag, None),
            format!("v2_{key}_orig_0x0_q0.png")
        );
        for dimensions in [None, source] {
            let encoded = plan(dimensions, "image/jpeg", "quality=80").unwrap();
            assert_eq!(cache_key(encoded), format!("v2_{key}_enc_0x0_q80.jpg"));
            assert_ne!(etag(encoded), etag(Original));
            let higher = plan(dimensions, "image/jpeg", "quality=90").unwrap();
            assert_ne!(cache_key(encoded), cache_key(higher));
        }

        for params in ["maxWidth=200&quality=80", "maxHeight=100&quality=90"] {
            let resized = plan(source, "image/png", params).unwrap();
            let expected = format!("v2_{key}_fit_200x100_q0.png");
            assert_eq!(cache_key(resized), expected);
            assert_eq!(
                placeholder_key(tag, canonical_v2_cache_key(tag, resized)),
                expected
            );
            assert_eq!(etag(resized), "tag1-9e38d0f5a84a1329");
        }
        let fit = plan(source, "image/png", "width=100").unwrap();
        let fill = plan(source, "image/png", "width=100&height=50").unwrap();
        assert_eq!(cache_key(fit), format!("v2_{key}_fit_100x50_q0.png"));
        assert_eq!(cache_key(fill), format!("v2_{key}_fill_100x50_q0.png"));
        assert_ne!(etag(fit), etag(fill));
        assert_ne!(etag(fit), etag(Original));
        assert_ne!(etag(fill), etag(Original));
    }

    #[test]
    fn cache_control_and_rfc9110_weak_etag_304() {
        let query = |tag: Option<&str>| ImageQuery {
            tag: tag.map(str::to_owned),
            ..Default::default()
        };
        for tag in ["tag1", " tag1 "] {
            assert_eq!(
                image_cache_control_for_query(&query(Some(tag)), "tag1"),
                IMAGE_CACHE_CONTROL_IMMUTABLE
            );
        }
        for tag in [None, Some("old")] {
            assert_eq!(
                image_cache_control_for_query(&query(tag), "tag1"),
                IMAGE_CACHE_CONTROL_REVALIDATE
            );
        }
        assert_eq!(
            image_cache_control_for_query(&query(Some("")), ""),
            IMAGE_CACHE_CONTROL_REVALIDATE
        );

        let check = |headers: &HeaderMap| {
            not_modified_image_response_with_cache_control(
                headers,
                "tag1-hash",
                IMAGE_CACHE_CONTROL_IMMUTABLE,
            )
        };
        let mut headers = HeaderMap::new();
        headers.insert(header::IF_NONE_MATCH, HeaderValue::from_static(r#""tag1""#));
        assert!(check(&headers).is_none());
        headers.append(
            header::IF_NONE_MATCH,
            HeaderValue::from_static(r#"W/"tag1-hash""#),
        );
        let response = check(&headers).unwrap();
        assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(response.headers()[header::ETAG], r#""tag1-hash""#);
        assert_eq!(
            response.headers()[header::CACHE_CONTROL],
            "public, max-age=31536000, immutable"
        );
        assert_eq!(response.body().size_hint().exact(), Some(0));

        // A wildcard is valid only when it is the entire combined field.
        headers.append(header::IF_NONE_MATCH, HeaderValue::from_static("*"));
        assert!(check(&headers).is_none());
    }
}
