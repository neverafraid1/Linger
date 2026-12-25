//! Top-level router assembly for emby-api.

use axum::{
    Router,
    body::Body,
    extract::OriginalUri,
    http::{HeaderValue, Method, StatusCode, header},
    middleware,
    response::{IntoResponse, Redirect, Response},
};
use emby_core::redaction::{is_embedded_sensitive_key, is_sensitive_query_key};
use tower_http::catch_panic::CatchPanicLayer;
use tower_http::classify::ServerErrorsFailureClass;
use tower_http::compression::{CompressionLayer, Predicate};
use tower_http::services::{ServeDir, ServeFile};
use tower_http::trace::TraceLayer;
use tracing::Span;

use crate::middleware::path_normalizer::NormalizeEmbyPath;
use crate::routes;
use crate::state::ApiState;

fn redact_query(query: &str) -> String {
    if query.is_empty() {
        return String::new();
    }

    query
        .split('&')
        .map(|pair| {
            let Some((key, value)) = pair.split_once('=') else {
                let decoded_key = urlencoding::decode(pair).unwrap_or_else(|_| pair.into());
                return if is_sensitive_query_key(&decoded_key) {
                    "***".to_string()
                } else {
                    pair.to_string()
                };
            };
            let decoded_key = urlencoding::decode(key).unwrap_or_else(|_| key.into());
            let decoded_value = urlencoding::decode(value).unwrap_or_else(|_| value.into());
            if is_sensitive_query_key(&decoded_key) || contains_sensitive_assignment(&decoded_value)
            {
                format!("{key}=***")
            } else {
                pair.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("&")
}

/// Query parameters can themselves contain a copied URL or a serialized
/// authentication response (for example an invalid `UserId` value).  Redact
/// the complete parameter when it embeds a credential assignment too, instead
/// of relying only on the outer query key.
fn contains_sensitive_assignment(value: &str) -> bool {
    value.match_indices(['=', ':']).any(|(index, _)| {
        let prefix = value[..index]
            .trim_end_matches(|c: char| c.is_ascii_whitespace() || matches!(c, '\'' | '"' | '\\'));
        let key = prefix
            .rsplit(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '-' | '_'))
            .next()
            .unwrap_or_default();
        is_embedded_sensitive_key(key)
    })
}

fn redact_path(path: &str) -> String {
    let mut segments: Vec<&str> = path.split('/').collect();
    for index in 0..segments.len().saturating_sub(2) {
        if segments[index].eq_ignore_ascii_case("auth")
            && segments[index + 1].eq_ignore_ascii_case("keys")
            && !segments[index + 2].is_empty()
        {
            segments[index + 2] = "***";
        }
    }
    segments.join("/")
}

const MIN_GZIP_RESPONSE_BYTES: u64 = 512;

/// Strict allowlist for API response compression: compress structured JSON/text
/// payloads above 512 bytes, while guaranteeing video/audio streams, images,
/// BIF/binary downloads, partial ranges, and SSE streams are never compressed.
#[derive(Clone, Copy, Default)]
struct ApiCompressionPredicate;

impl Predicate for ApiCompressionPredicate {
    fn should_compress<B>(&self, response: &axum::http::Response<B>) -> bool
    where
        B: axum::body::HttpBody,
    {
        if response.status() != StatusCode::OK
            || response.headers().contains_key(header::CONTENT_ENCODING)
            || response.headers().contains_key(header::CONTENT_RANGE)
        {
            return false;
        }
        if let Some(exact) = response.body().size_hint().exact()
            && exact < MIN_GZIP_RESPONSE_BYTES
        {
            return false;
        }
        let Some(content_type) = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
        else {
            return false;
        };
        let mime = content_type.split(';').next().map(str::trim).unwrap_or("");
        if mime.eq_ignore_ascii_case("text/event-stream") {
            return false;
        }
        mime.eq_ignore_ascii_case("application/json")
            || mime.eq_ignore_ascii_case("application/javascript")
            || mime.eq_ignore_ascii_case("application/xml")
            || mime.eq_ignore_ascii_case("application/vnd.apple.mpegurl")
            || mime.eq_ignore_ascii_case("application/x-mpegurl")
            || mime.eq_ignore_ascii_case("image/svg+xml")
            || (mime.len() >= 5 && mime[..5].eq_ignore_ascii_case("text/"))
    }
}

pub(crate) async fn normalize_json_content_type(mut response: Response) -> Response {
    if response
        .headers()
        .get(header::CONTENT_TYPE)
        .is_some_and(|value| value == "application/json")
    {
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json; charset=utf-8"),
        );
    }
    response
}

fn build_api_routes() -> Router<ApiState> {
    Router::new()
        .merge(routes::users::router())
        .merge(routes::setup::router())
        .merge(routes::sessions::router())
        .merge(routes::items::router())
        .merge(routes::library::router())
        .merge(routes::virtual_libraries::router())
        .merge(routes::external_lists::router())
        .merge(routes::cover_generator::router())
        .merge(routes::browse::router())
        .merge(routes::taxonomy::router())
        .merge(routes::streaming::router())
        .merge(routes::videos::router())
        .merge(routes::images::router())
        .merge(routes::subtitles::router())
        .merge(routes::metadata::router())
        .merge(routes::system::router())
        .merge(routes::encoding::router())
        .merge(routes::enhancements::router())
        .merge(routes::clouddrive::router())
        .merge(routes::direct_link::router())
        .merge(routes::posterizarr::router())
        .merge(routes::emby_migration::router())
        .merge(routes::backup::router())
        .merge(routes::playlists::router())
        .merge(routes::collections::router())
        .merge(routes::devices::router())
        .merge(routes::display::router())
        .merge(routes::views::router())
        .merge(routes::media_info::router())
        .merge(routes::environment::router())
        .merge(routes::notifications::router())
        .merge(routes::scrobble::router())
        .merge(routes::playback_reporting::router())
        .merge(routes::misc::router())
        .merge(routes::websocket::router())
}

/// Build the full Emby HTTP service including pre-routing case-insensitive and
/// trailing-slash path canonicalization.
pub fn build_service(state: ApiState) -> NormalizeEmbyPath<Router> {
    NormalizeEmbyPath::new(build_router(state))
}

pub fn build_router(state: ApiState) -> Router {
    // ── API 路由（带认证中间件和 state）─────────────────────────────
    let api_routes = build_api_routes();

    let mut api_router: Router = Router::new()
        .merge(api_routes.clone())
        .nest("/emby", api_routes)
        // 根路径重定向到 /web/
        .route(
            "/",
            axum::routing::get(|| async { Redirect::permanent("/web/") }),
        )
        // Normalize Emby query parameters only after authentication succeeds
        // (and inside TraceLayer/CatchPanicLayer) so unauthenticated malformed
        // queries still receive 401 and every middleware stage has tracing &
        // panic protection.
        .layer(middleware::from_fn(
            crate::query::omit_empty_query_parameters,
        ))
        .layer(middleware::from_fn_with_state(
            state.inner.clone(),
            crate::middleware::auth::auth_middleware,
        ))
        .layer(
            TraceLayer::new_for_http()
                .make_span_with(|request: &axum::http::Request<_>| {
                    // Keep request identity on server failures even when production logging is
                    // restricted to warn. The span itself must be enabled at warn for the fields
                    // to reach the failure event below.
                    tracing::warn_span!(
                        "http_request",
                        method = %request.method(),
                        path = %redact_path(request.uri().path()),
                        query = %redact_query(request.uri().query().unwrap_or(""))
                    )
                })
                .on_request(|request: &axum::http::Request<_>, _span: &Span| {
                    // Per-request INFO events become a major source of disk
                    // I/O during playback because every HLS segment and image
                    // is a separate HTTP request. Detailed request timing is
                    // still available at DEBUG; failures remain WARN below.
                    tracing::debug!(
                        method = %request.method(),
                        path = %redact_path(request.uri().path()),
                        query = %redact_query(request.uri().query().unwrap_or("")),
                        "request started"
                    );
                })
                .on_response(
                    |response: &axum::http::Response<_>,
                     latency: std::time::Duration,
                     _span: &Span| {
                        tracing::debug!(
                            status = response.status().as_u16(),
                            latency_ms = latency.as_millis() as u64,
                            "request completed"
                        );
                    },
                )
                .on_failure(
                    |failure_class: ServerErrorsFailureClass,
                     latency: std::time::Duration,
                     _span: &Span| {
                        tracing::warn!(
                            ?failure_class,
                            latency_ms = latency.as_millis() as u64,
                            "request failed"
                        );
                    },
                ),
        )
        .layer(CatchPanicLayer::custom(
            crate::middleware::catch_panic::handle_panic,
        ))
        .layer(middleware::map_response(normalize_json_content_type))
        .layer(middleware::from_fn(
            crate::middleware::etag::json_etag_middleware,
        ))
        .layer(
            CompressionLayer::new()
                .gzip(true)
                .compress_when(ApiCompressionPredicate),
        )
        .layer(tower::util::MapResponseLayer::new(
            crate::middleware::etag::finish_json_response,
        ))
        .with_state(state.clone());

    // ── Web UI 静态文件（作为 fallback service）──────────────────────
    // 使用 fallback_service 而不是 nest_service，避免路由冲突
    if let Some(web_dir) = &state.config.web_dir {
        // runtime-guard: allow-blocking(boot-web-directory-check)
        if web_dir.exists() {
            let index = web_dir.join("index.html");
            let serve = ServeDir::new(web_dir).fallback(ServeFile::new(&index));
            // nest_service 只处理 /web/ 前缀，不影响其他路由
            api_router = api_router.nest_service("/web", serve);
            tracing::info!("Web UI 已启用，目录: {}", web_dir.display());
        } else {
            tracing::warn!(
                "web_dir 配置了但目录不存在: {}，Web UI 已禁用",
                web_dir.display()
            );
        }
    }

    api_router.fallback(fallback_handler)
}
pub(crate) fn emby_file_not_found_response(path: &str) -> Response {
    emby_file_not_found_response_for_method(path, false)
}

pub(crate) fn emby_file_not_found_head_response(path: &str) -> Response {
    emby_file_not_found_response_for_method(path, true)
}

fn emby_file_not_found_response_for_method(path: &str, is_head: bool) -> Response {
    let path = urlencoding::decode(path).unwrap_or_else(|_| path.into());
    let message = format!("找不到文件 “{path}” 。");
    let content_length = axum::http::HeaderValue::from_bytes(message.len().to_string().as_bytes())
        .unwrap_or_else(|_| axum::http::HeaderValue::from_static("0"));
    let response = (
        StatusCode::NOT_FOUND,
        [(header::CONTENT_TYPE, "text/plain")],
        message,
    )
        .into_response();
    if !is_head {
        return response;
    }

    let (mut parts, _) = response.into_parts();
    // Emby preserves the byte length of the corresponding textual GET
    // response while omitting the body for HEAD.
    parts.headers.insert(header::CONTENT_LENGTH, content_length);
    Response::from_parts(parts, Body::empty())
}

pub(crate) async fn fallback_handler(OriginalUri(uri): OriginalUri, method: Method) -> Response {
    if method == Method::HEAD {
        emby_file_not_found_head_response(uri.path())
    } else {
        emby_file_not_found_response(uri.path())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_routes_build_without_conflicts() {
        let _routes = build_api_routes();
    }

    #[tokio::test]
    async fn fallback_matches_emby_plain_text_not_found_shape() {
        use axum::{body::to_bytes, http::StatusCode};

        let response = fallback_handler(
            OriginalUri("/Playlists/not-a-real-id".parse().unwrap()),
            Method::GET,
        )
        .await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            response.headers().get(header::CONTENT_TYPE).unwrap(),
            "text/plain"
        );
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert_eq!(
            std::str::from_utf8(&body).unwrap(),
            "找不到文件 “/Playlists/not-a-real-id” 。"
        );
    }

    #[tokio::test]
    async fn file_not_found_message_decodes_request_paths_like_emby() {
        let response = emby_file_not_found_response("/Items/no%20such%20id");
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("response body is readable");
        assert_eq!(
            std::str::from_utf8(&body).unwrap(),
            "找不到文件 “/Items/no such id” 。"
        );
    }

    #[tokio::test]
    async fn fallback_head_keeps_the_get_response_length() {
        let get_response = emby_file_not_found_response("/NoSuchPath");
        let get_body = axum::body::to_bytes(get_response.into_body(), usize::MAX)
            .await
            .expect("response body is readable");
        let response = emby_file_not_found_head_response("/NoSuchPath");
        assert_eq!(
            response.headers().get(header::CONTENT_LENGTH),
            Some(
                &axum::http::HeaderValue::from_bytes(get_body.len().to_string().as_bytes())
                    .unwrap()
            )
        );
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("response body is readable");
        assert!(body.is_empty());
    }

    #[tokio::test]
    async fn json_responses_include_embys_utf8_charset() {
        let response = Response::builder()
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::empty())
            .unwrap();
        let response = normalize_json_content_type(response).await;
        assert_eq!(
            response.headers().get(header::CONTENT_TYPE).unwrap(),
            "application/json; charset=utf-8"
        );
    }

    #[test]
    fn query_redaction_handles_encoded_sensitive_keys() {
        assert_eq!(
            redact_query("api%5Fkey=secret&name=value&Password=hunter2&Pw=old&NewPw=new&Pin=1234"),
            "api%5Fkey=***&name=value&Password=***&Pw=***&NewPw=***&Pin=***"
        );
    }

    #[test]
    fn query_redaction_covers_all_shared_sensitive_keys() {
        assert_eq!(
            redact_query("refresh_token=s1&X-Amz-Signature=s2&client_secret=s3&limit=10"),
            "refresh_token=***&X-Amz-Signature=***&client_secret=***&limit=10"
        );
    }

    #[test]
    fn query_redaction_handles_credentials_embedded_in_another_value() {
        assert_eq!(
            redact_query(
                "UserId=%7B%27AccessToken%27%3A%27private%27%7D&SearchTerm=TokenRing&Limit=50"
            ),
            "UserId=***&SearchTerm=TokenRing&Limit=50"
        );
    }

    #[test]
    fn query_redaction_masks_embedded_tmdb_and_webhook_secrets_in_encoded_json() {
        for payload in [
            r#"{"TmdbApiKey":"tmdbSample"}"#,
            r#"{"WebhookSecret":"webhookSample"}"#,
            r#"{"nested":{"external_api_key":"example","limit":3}}"#,
            r#"{"nested":{"custom_password":"example"}}"#,
            r#"{"TmdbApiKey":"tmdbSample","WebhookSecret":"webhookSample"}"#,
        ] {
            let query = format!("options={}&limit=5", urlencoding::encode(payload));
            assert_eq!(redact_query(&query), "options=***&limit=5");
        }
    }

    #[test]
    fn api_key_path_redaction_preserves_route_shape() {
        assert_eq!(
            redact_path("/Auth/Keys/top-secret/Delete"),
            "/Auth/Keys/***/Delete"
        );
        assert_eq!(
            redact_path("/emby/Auth/Keys/top-secret"),
            "/emby/Auth/Keys/***"
        );
        assert_eq!(redact_path("/Items/not-secret"), "/Items/not-secret");
    }

    #[test]
    fn compression_predicate_allows_only_compressible_api_payloads() {
        let large = "x".repeat(1024);
        let small = "x".repeat(64);

        let json_ok = Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
            .body(Body::from(large.clone()))
            .unwrap();
        assert!(ApiCompressionPredicate.should_compress(&json_ok));

        let json_tiny = Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
            .body(Body::from(small))
            .unwrap();
        assert!(!ApiCompressionPredicate.should_compress(&json_tiny));

        let jpeg = Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "image/jpeg")
            .body(Body::from(large.clone()))
            .unwrap();
        assert!(!ApiCompressionPredicate.should_compress(&jpeg));

        let video = Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "video/x-matroska")
            .body(Body::from(large.clone()))
            .unwrap();
        assert!(!ApiCompressionPredicate.should_compress(&video));

        let sse = Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "text/event-stream")
            .body(Body::from(large.clone()))
            .unwrap();
        assert!(!ApiCompressionPredicate.should_compress(&sse));

        let partial = Response::builder()
            .status(StatusCode::PARTIAL_CONTENT)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::CONTENT_RANGE, "bytes 0-1023/2048")
            .body(Body::from(large))
            .unwrap();
        assert!(!ApiCompressionPredicate.should_compress(&partial));
    }
}
