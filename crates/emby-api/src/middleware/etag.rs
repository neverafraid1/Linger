//! Conditional GETs for JSON representations, before content encoding.

use axum::{
    body::{Body, HttpBody},
    extract::Request,
    http::{HeaderMap, HeaderValue, Method, StatusCode, header, response::Parts},
    middleware::Next,
    response::Response,
};
use bytes::Bytes;
use futures_util::{StreamExt, stream};
use sha2::{Digest, Sha256};

pub const MAX_JSON_ETAG_BYTES: usize = 4 * 1024 * 1024;

pub async fn json_etag_middleware(req: Request, next: Next) -> Response {
    if req.method() != Method::GET {
        return next.run(req).await;
    }

    let condition = req
        .headers()
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .map(|value| String::from_utf8_lossy(value.as_bytes()))
        .collect::<Vec<_>>()
        .join(",");
    let response = next.run(req).await;
    if !is_eligible_response(&response) {
        return response;
    }

    let (mut parts, body) = response.into_parts();
    let bytes = match collect_bounded_json_body(body).await {
        Ok(bytes) => bytes,
        Err(body) => return Response::from_parts(parts, body),
    };
    let etag = compute_weak_json_etag(&bytes);
    if etag.is_empty() {
        return Response::from_parts(parts, Body::from(bytes));
    }
    let matched = !condition.is_empty()
        && etag
            .to_str()
            .is_ok_and(|tag| if_none_match_matches(&condition, tag));
    parts.headers.insert(header::ETAG, etag);
    parts
        .headers
        .entry(header::CACHE_CONTROL)
        .or_insert(HeaderValue::from_static("private, no-cache"));
    let vary = merged_vary_header(&parts.headers);
    let vary_all = vary == "*";
    parts.headers.insert(header::VARY, vary);
    if matched {
        return build_not_modified_response(parts);
    }

    if vary_all {
        parts.extensions.insert(AfterCompression::VaryAll);
    }
    // The buffered representation has a known length even if it arrived chunked.
    parts.headers.remove(header::TRANSFER_ENCODING);
    parts
        .headers
        .insert(header::CONTENT_LENGTH, HeaderValue::from(bytes.len()));
    Response::from_parts(parts, Body::from(bytes))
}

fn is_eligible_response(response: &Response) -> bool {
    let headers = response.headers();
    response.status() == StatusCode::OK
        && !headers.contains_key(header::ETAG)
        && !headers.contains_key(header::CONTENT_ENCODING)
        && response.body().size_hint().lower() <= MAX_JSON_ETAG_BYTES as u64
        && headers
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(';').next())
            .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("application/json"))
        && !headers.get_all(header::CACHE_CONTROL).iter().any(|value| {
            value
                .as_bytes()
                .split(|&byte| byte == b',')
                .any(|token| token.trim_ascii().eq_ignore_ascii_case(b"no-store"))
        })
}

/// On overflow or error, replay the consumed data and leave the rest unpolled.
async fn collect_bounded_json_body(body: Body) -> Result<Bytes, Body> {
    let mut chunks = body.into_data_stream();
    let mut prefix = Vec::new();
    while let Some(item) = chunks.next().await {
        let chunk = match item {
            Ok(chunk) if chunk.len() <= MAX_JSON_ETAG_BYTES - prefix.len() => chunk,
            item => {
                let prefix = (!prefix.is_empty()).then(|| Ok(Bytes::from(prefix)));
                let replay = stream::iter(prefix.into_iter().chain([item]));
                return Err(Body::from_stream(replay.chain(chunks)));
            }
        };
        // Axum's usual single-frame JSON response needs no copy.
        if prefix.is_empty() && chunks.is_end_stream() {
            return Ok(chunk);
        }
        // Keep capacity within the power-of-two limit even for irregular chunks.
        let needed = prefix.len() + chunk.len();
        if needed > prefix.capacity() {
            prefix.reserve_exact(needed.next_power_of_two() - prefix.len());
        }
        prefix.extend_from_slice(&chunk);
    }
    Ok(Bytes::from(prefix))
}

pub(crate) fn compute_weak_json_etag(bytes: &[u8]) -> HeaderValue {
    let digest = Sha256::digest(bytes);
    let tag = format!("W/\"{}\"", hex::encode(&digest[..16]));
    HeaderValue::from_str(&tag).unwrap_or_else(|_| HeaderValue::from_static(""))
}

fn opaque_tag(tag: &str) -> Option<&str> {
    let tag = tag.strip_prefix("W/").unwrap_or(tag);
    let opaque = tag.strip_prefix('"')?.strip_suffix('"')?;
    opaque
        .bytes()
        .all(|byte| matches!(byte, b'!' | b'#'..=b'~' | 0x80..=0xff))
        .then_some(opaque)
}

pub(crate) fn if_none_match_matches(header_value: &str, etag: &str) -> bool {
    let value = header_value.trim_matches([' ', '\t']);
    if value == "*" {
        return true;
    }
    let Some(expected) = opaque_tag(etag) else {
        return false;
    };
    // RFC 9110 §8.8.3 permits commas but no escaped quotes inside opaque tags.
    let mut quoted = false;
    let tokens = value.split(|ch| {
        if ch == '"' {
            quoted = !quoted;
        }
        ch == ',' && !quoted
    });
    let mut matched = false;
    for token in tokens {
        let token = token.trim_matches([' ', '\t']);
        if token == "*" {
            return false; // The wildcard is only valid as the entire field value.
        }
        matched |= opaque_tag(token) == Some(expected);
    }
    matched
}

fn merged_vary_header(headers: &HeaderMap) -> HeaderValue {
    // Include Accept-Encoding on the 304 too, where compression won't add it.
    const VARY: &str =
        "X-Emby-Authorization, X-Emby-Token, X-MediaBrowser-Token, Authorization, Accept-Encoding";
    if !headers.contains_key(header::VARY) {
        return HeaderValue::from_static(VARY);
    }
    let values = headers
        .get_all(header::VARY)
        .into_iter()
        .map(|value| value.to_str().unwrap_or("*"))
        .chain([VARY]);
    let mut names: Vec<&str> = Vec::new();
    for name in values.flat_map(|value| value.split(',')).map(str::trim) {
        if name == "*" {
            return HeaderValue::from_static("*");
        }
        if !name.is_empty() && !names.iter().any(|s| s.eq_ignore_ascii_case(name)) {
            names.push(name);
        }
    }
    HeaderValue::from_str(&names.join(", ")).unwrap_or_else(|_| HeaderValue::from_static("*"))
}

fn build_not_modified_response(mut parts: Parts) -> Response {
    parts.status = StatusCode::NOT_MODIFIED;
    let mut metadata = HeaderMap::new();
    for (name, value) in &parts.headers {
        if matches!(
            name.as_str(),
            "etag"
                | "cache-control"
                | "vary"
                | "expires"
                | "date"
                | "content-location"
                | "last-modified"
        ) || name.as_str().starts_with("access-control-")
        {
            metadata.append(name.clone(), value.clone());
        }
    }
    parts.headers = metadata;
    parts.extensions.insert(AfterCompression::NotModified);
    Response::from_parts(parts, Body::empty())
}

#[derive(Clone, Copy)]
enum AfterCompression {
    NotModified,
    VaryAll,
}

/// Compression needs the exact zero size to skip gzip. Hide that hint afterwards
/// so Axum 0.8 doesn't synthesize a misleading Content-Length of zero on a 304.
pub(crate) fn finish_json_response(mut response: Response) -> Response {
    match response.extensions_mut().remove::<AfterCompression>() {
        Some(AfterCompression::NotModified) => {
            response.map(|body| Body::from_stream(body.into_data_stream()))
        }
        Some(AfterCompression::VaryAll) => {
            // Compression may append Accept-Encoding even when '*' already covers it.
            response
                .headers_mut()
                .insert(header::VARY, HeaderValue::from_static("*"));
            response
        }
        None => response,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::router::normalize_json_content_type;
    use axum::{
        Router,
        body::to_bytes,
        http::{Request, request::Builder},
        middleware,
        routing::{any, get},
    };
    use std::{convert::Infallible, io};
    use tower::{ServiceExt, util::MapResponseLayer};
    use tower_http::compression::CompressionLayer;

    const JSON: &str = r#"{"ok":true}"#;
    const TAG: &str = r#"W/"4062edaf750fb8074e7e83e0c9028c94""#;

    fn json_response(body: Body) -> Response {
        Response::builder()
            .header(header::CONTENT_TYPE, "application/json")
            .body(body)
            .unwrap()
    }

    async fn send(app: &Router, builder: Builder) -> Response {
        let request = builder.body(Body::empty()).unwrap();
        app.clone().oneshot(request).await.unwrap()
    }

    async fn body_bytes(response: Response) -> Bytes {
        to_bytes(response.into_body(), usize::MAX).await.unwrap()
    }

    fn assert_cache_headers(headers: &HeaderMap) {
        assert_eq!(headers[header::CACHE_CONTROL], "private, no-cache");
        let vary: Vec<_> = headers
            .get_all(header::VARY)
            .iter()
            .flat_map(|value| value.to_str().unwrap().split(','))
            .map(|token| token.trim().to_ascii_lowercase())
            .collect();
        for name in [
            "x-emby-authorization",
            "x-emby-token",
            "x-mediabrowser-token",
            "authorization",
            "accept-encoding",
        ] {
            let count = vary.iter().filter(|v| v.as_str() == name).count();
            assert_eq!(count, 1, "{vary:?}");
        }
    }

    async fn assert_not_modified(response: Response, etag: &HeaderValue) {
        assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
        let headers = response.headers();
        assert_eq!(&headers[header::ETAG], etag);
        assert_cache_headers(headers);
        for name in [
            header::CONTENT_LENGTH,
            header::CONTENT_TYPE,
            header::CONTENT_ENCODING,
        ] {
            assert!(!headers.contains_key(&name), "{name}");
        }
        assert!(body_bytes(response).await.is_empty());
    }

    #[tokio::test]
    async fn etag_middleware_returns_weak_etag_and_304_on_matching_if_none_match() {
        const DATE: &str = "Wed, 23 Dec 2026 12:00:00 GMT";
        let app = Router::new()
            .route(
                "/",
                get(|| async {
                    Response::builder()
                        .header(header::CONTENT_TYPE, "Application/JSON ; charset=utf-8")
                        .header(header::CONTENT_LENGTH, JSON.len())
                        .header(header::DATE, DATE)
                        .header(header::EXPIRES, DATE)
                        .header(header::CONTENT_LOCATION, "/catalog")
                        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
                        .header(header::VARY, "Accept-Encoding, x-emby-token")
                        .header(header::VARY, "X-Emby-Token, Origin")
                        .body(Body::from(JSON))
                        .unwrap()
                }),
            )
            .layer(middleware::from_fn(json_etag_middleware))
            .layer(MapResponseLayer::new(finish_json_response));

        let response = send(&app, Request::get("/")).await;
        assert_eq!(response.status(), StatusCode::OK);
        let headers = response.headers();
        let etag = headers[header::ETAG].clone();
        assert_eq!(etag, TAG);
        assert_eq!(headers[header::CONTENT_LENGTH], JSON.len().to_string());
        assert_cache_headers(headers);
        let vary = headers[header::VARY].clone();
        assert!(vary.to_str().unwrap().contains("Accept-Encoding"));
        assert!(vary.to_str().unwrap().contains("Origin"));
        assert_eq!(body_bytes(response).await, JSON);

        let list = format!("\"a,b\",\t{TAG} ");
        for value in [TAG, &TAG[2..], &list, "*"] {
            let request = Request::get("/").header(header::IF_NONE_MATCH, value);
            let response = send(&app, request).await;
            let headers = response.headers();
            assert_eq!(headers[header::VARY], vary);
            assert_eq!(headers[header::EXPIRES], DATE);
            assert_eq!(headers[header::DATE], DATE);
            assert_eq!(headers[header::CONTENT_LOCATION], "/catalog");
            assert_eq!(headers[header::ACCESS_CONTROL_ALLOW_ORIGIN], "*");
            assert_not_modified(response, &etag).await;
        }

        let request = Request::get("/")
            .header(header::IF_NONE_MATCH, r#""other""#)
            .header(header::IF_NONE_MATCH, TAG);
        assert_not_modified(send(&app, request).await, &etag).await;

        let request = Request::get("/").header(header::IF_NONE_MATCH, r#""other""#);
        let response = send(&app, request).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::ETAG], etag);
        assert_eq!(body_bytes(response).await, JSON);
    }

    #[test]
    fn if_none_match_compares_only_complete_quoted_tags_or_a_wildcard() {
        let etag = r#"W/"abc""#;
        assert!(if_none_match_matches(" \t* ", etag));
        assert!(if_none_match_matches(" bad, \"a,b\", \t\"abc\" ", etag));
        assert!(if_none_match_matches(r#"W/"a,b""#, r#""a,b""#));
        for invalid in [
            "abc",
            "W/abc",
            "w/\"abc\"",
            "W/ \"abc\"",
            "\"abc",
            "\"abc\"x",
            "\"ABC\"",
            "\"a,*,b\"",
            "\"*\"",
            "*, \"other\"",
            "*, \"abc\"",
        ] {
            assert!(!if_none_match_matches(invalid, etag), "{invalid}");
        }
    }

    #[tokio::test]
    async fn etag_middleware_handles_gzip_vary_head_and_weak_if_none_match() {
        let json = format!(r#"{{"name":"{}"}}"#, "x".repeat(2048));
        let expected = compute_weak_json_etag(json.as_bytes());
        let app = Router::new()
            .route(
                "/",
                get(move || async move { json_response(Body::from(json)) }),
            )
            .layer(middleware::map_response(normalize_json_content_type))
            .layer(middleware::from_fn(json_etag_middleware))
            .layer(CompressionLayer::new().gzip(true))
            .layer(MapResponseLayer::new(finish_json_response));

        let gzip = || Request::get("/").header(header::ACCEPT_ENCODING, "gzip");
        let response = send(&app, gzip()).await;
        assert_eq!(response.status(), StatusCode::OK);
        let headers = response.headers();
        assert_eq!(
            headers[header::CONTENT_TYPE],
            "application/json; charset=utf-8"
        );
        assert_eq!(headers[header::CONTENT_ENCODING], "gzip");
        assert_eq!(headers[header::ETAG], expected);
        assert_cache_headers(headers);
        assert!(body_bytes(response).await.starts_with(&[0x1f, 0x8b]));

        let response = send(&app, gzip().header(header::IF_NONE_MATCH, &expected)).await;
        assert_not_modified(response, &expected).await;

        let head = Request::head("/").header(header::IF_NONE_MATCH, "*");
        let response = send(&app, head).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(!response.headers().contains_key(header::ETAG));
        assert!(body_bytes(response).await.is_empty());
    }

    #[tokio::test]
    async fn etag_middleware_passes_through_pre_encoded_json() {
        let json = format!(r#"{{"name":"{}"}}"#, "x".repeat(2048));
        let encoded = Router::new()
            .route(
                "/",
                get(move || async move { json_response(Body::from(json)) }),
            )
            .layer(CompressionLayer::new().gzip(true));
        let app = encoded
            .clone()
            .layer(middleware::from_fn(json_etag_middleware));
        let gzip = || Request::get("/").header(header::ACCEPT_ENCODING, "gzip");
        let original = body_bytes(send(&encoded, gzip()).await).await;
        assert!(original.starts_with(&[0x1f, 0x8b]));

        for request in [gzip(), gzip().header(header::IF_NONE_MATCH, "*")] {
            let response = send(&app, request).await;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.headers()[header::CONTENT_ENCODING], "gzip");
            assert!(!response.headers().contains_key(header::ETAG));
            assert_eq!(body_bytes(response).await, original);
        }
    }

    #[tokio::test]
    async fn etag_middleware_skips_non_get_non_200_non_json_no_store_and_existing_etag() {
        async fn fixture(request: Request<Body>) -> Response {
            let path = request.uri().path();
            let mime = match path {
                "/text" => "text/plain",
                "/sse" => "text/event-stream",
                _ => "application/json",
            };
            let builder = Response::builder().header(header::CONTENT_TYPE, mime);
            let builder = match path {
                "/error" => builder.status(StatusCode::NOT_FOUND),
                "/no-store" => builder.header(header::CACHE_CONTROL, "no-store"),
                "/private" => builder
                    .header(header::CACHE_CONTROL, "max-age=5")
                    .header(header::CACHE_CONTROL, "private, NO-Store"),
                "/custom" => builder.header(header::ETAG, r#""custom""#),
                _ => builder,
            };
            builder.body(Body::from(JSON)).unwrap()
        }

        let plain = Router::new().route("/{case}", any(fixture));
        let app = plain
            .clone()
            .layer(middleware::from_fn(json_etag_middleware));
        for (method, path) in [
            (Method::HEAD, "/json"),
            (Method::POST, "/json"),
            (Method::PUT, "/json"),
            (Method::DELETE, "/json"),
            (Method::GET, "/error"),
            (Method::GET, "/text"),
            (Method::GET, "/sse"),
            (Method::GET, "/no-store"),
            (Method::GET, "/private"),
            (Method::GET, "/custom"),
        ] {
            let request = || {
                Request::builder()
                    .method(method.clone())
                    .uri(path)
                    .header(header::IF_NONE_MATCH, "*")
            };
            let original = send(&plain, request()).await;
            let response = send(&app, request()).await;
            assert_eq!(response.status(), original.status(), "{method} {path}");
            assert_eq!(response.headers(), original.headers(), "{method} {path}");
            assert_eq!(body_bytes(response).await, body_bytes(original).await);
        }
    }

    #[tokio::test]
    async fn etag_middleware_respects_known_sizes_cache_policy_and_vary_star() {
        let too_large = Body::from(vec![b' '; MAX_JSON_ETAG_BYTES + 1]);
        assert!(!is_eligible_response(&json_response(too_large)));

        let app = Router::new()
            .route(
                "/",
                get(|| async {
                    let json = format!("\"{}\"", "x".repeat(MAX_JSON_ETAG_BYTES - 2));
                    Response::builder()
                        .header(header::CONTENT_TYPE, "application/json")
                        .header(header::CACHE_CONTROL, "private, max-age=60")
                        .header(header::VARY, "*")
                        .body(Body::from(json))
                        .unwrap()
                }),
            )
            .layer(middleware::from_fn(json_etag_middleware))
            .layer(CompressionLayer::new().gzip(true))
            .layer(MapResponseLayer::new(finish_json_response));

        let gzip = || Request::get("/").header(header::ACCEPT_ENCODING, "gzip");
        let hit = gzip().header(header::IF_NONE_MATCH, "*");
        for (request, status) in [(gzip(), StatusCode::OK), (hit, StatusCode::NOT_MODIFIED)] {
            let response = send(&app, request).await;
            assert_eq!(response.status(), status);
            let headers = response.headers();
            assert!(headers.contains_key(header::ETAG));
            assert_eq!(headers[header::CACHE_CONTROL], "private, max-age=60");
            assert_eq!(headers[header::VARY], "*");
            assert_eq!(headers.get_all(header::VARY).iter().count(), 1);
        }
    }

    #[tokio::test]
    async fn etag_middleware_streams_json_above_4mib_without_etag_or_data_loss() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };

        let prefix = Bytes::from(format!("\"{}", "a".repeat(MAX_JSON_ETAG_BYTES - 1)));
        let overflow = Bytes::from(vec![b'b'; 64 * 1024]);
        let tail = Bytes::from(format!("{}\"", "c".repeat(64 * 1024 - 1)));
        let expected = [prefix.clone(), overflow.clone(), tail.clone()].concat();
        let tail_read = Arc::new(AtomicBool::new(false));
        let polled = tail_read.clone();
        let app = Router::new()
            .route(
                "/",
                get(move || async move {
                    let chunks = stream::iter([Ok::<_, Infallible>(prefix), Ok(overflow)]);
                    let rest = stream::once(async move {
                        polled.store(true, Ordering::Relaxed);
                        Ok(tail)
                    });
                    let body = Body::from_stream(chunks.chain(rest));
                    assert_eq!(body.size_hint().lower(), 0);
                    json_response(body)
                }),
            )
            .layer(middleware::from_fn(json_etag_middleware));

        let request = Request::get("/").header(header::IF_NONE_MATCH, "*");
        let response = send(&app, request).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(!response.headers().contains_key(header::ETAG));
        assert!(!tail_read.load(Ordering::Relaxed));
        assert_eq!(body_bytes(response).await, expected);
        assert!(tail_read.load(Ordering::Relaxed));
    }

    #[tokio::test]
    async fn etag_middleware_preserves_the_prefix_and_error_of_a_failed_stream() {
        let app = Router::new()
            .route(
                "/",
                get(|| async {
                    let chunks = [
                        Ok(Bytes::from_static(b"[")),
                        Err(io::Error::other("read failed")),
                    ];
                    json_response(Body::from_stream(stream::iter(chunks)))
                }),
            )
            .layer(middleware::from_fn(json_etag_middleware));

        let response = send(&app, Request::get("/")).await;
        assert!(!response.headers().contains_key(header::ETAG));
        let mut stream = response.into_body().into_data_stream();
        assert_eq!(stream.next().await.unwrap().unwrap(), "[");
        let error = stream.next().await.unwrap().unwrap_err();
        assert_eq!(error.to_string(), "read failed");
    }
}
