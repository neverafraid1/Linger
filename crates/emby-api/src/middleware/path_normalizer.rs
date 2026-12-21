//! Pre-routing Emby HTTP path canonicalization.
//!
//! ASP.NET-based Emby servers match API routes case-insensitively and tolerate
//! trailing slashes and `/Emby` or `/mediabrowser` prefixes (for example
//! `POST /Users/authenticatebyname` or `GET /emby/items/{id}/images/Primary/`).
//! Axum matches routes strictly, so this outermost Tower layer canonicalizes
//! only static route segments against the compile-time table of registered API
//! routes while preserving dynamic path parameters, query strings, `/web/*`
//! static assets, and unmatched 404 paths verbatim.

use std::{
    borrow::Cow,
    collections::HashMap,
    sync::LazyLock,
    task::{Context, Poll},
};

use axum::{
    ServiceExt,
    body::Body,
    extract::connect_info::IntoMakeServiceWithConnectInfo,
    http::{Request, Uri},
    routing::IntoMakeService,
};
use tower::{Layer, Service};

include!(concat!(env!("OUT_DIR"), "/registered_api_routes.rs"));

#[derive(Debug, Default)]
struct RouteTrieNode {
    literals: HashMap<String, (&'static str, RouteTrieNode)>,
    affixes: Vec<AffixEdge>,
    param: Option<Box<RouteTrieNode>>,
    wildcard: bool,
    is_terminal: bool,
}

#[derive(Debug)]
struct AffixEdge {
    prefix: &'static str,
    suffix: &'static str,
    child: RouteTrieNode,
}

enum SegmentPattern<'a> {
    Literal(&'a str),
    Param,
    Wildcard,
    Affix { prefix: &'a str, suffix: &'a str },
}

fn parse_segment_pattern(segment: &str) -> SegmentPattern<'_> {
    if segment.starts_with("{*") && segment.ends_with('}') && segment.len() > 3 {
        return SegmentPattern::Wildcard;
    }
    if segment.starts_with('{')
        && segment.ends_with('}')
        && !segment[1..segment.len() - 1].contains('{')
    {
        return SegmentPattern::Param;
    }
    if let (Some(open), Some(close)) = (segment.find('{'), segment.rfind('}'))
        && open < close
    {
        return SegmentPattern::Affix {
            prefix: &segment[..open],
            suffix: &segment[close + 1..],
        };
    }
    SegmentPattern::Literal(segment)
}

impl RouteTrieNode {
    fn insert(&mut self, template: &'static str) {
        let trimmed = template.trim_start_matches('/');
        if trimmed.is_empty() {
            self.is_terminal = true;
            return;
        }
        let segments: Vec<&'static str> = trimmed.split('/').collect();
        self.insert_segments(&segments);
    }

    fn insert_segments(&mut self, segments: &[&'static str]) {
        let Some((&first, rest)) = segments.split_first() else {
            self.is_terminal = true;
            return;
        };
        match parse_segment_pattern(first) {
            SegmentPattern::Literal(literal) => {
                let key = literal.to_ascii_lowercase();
                let entry = self
                    .literals
                    .entry(key)
                    .or_insert_with(|| (literal, RouteTrieNode::default()));
                entry.1.insert_segments(rest);
            }
            SegmentPattern::Affix { prefix, suffix } => {
                if let Some(existing) = self.affixes.iter_mut().find(|edge| {
                    edge.prefix.eq_ignore_ascii_case(prefix)
                        && edge.suffix.eq_ignore_ascii_case(suffix)
                }) {
                    existing.child.insert_segments(rest);
                } else {
                    let mut child = RouteTrieNode::default();
                    child.insert_segments(rest);
                    self.affixes.push(AffixEdge {
                        prefix,
                        suffix,
                        child,
                    });
                }
            }
            SegmentPattern::Param => {
                self.param
                    .get_or_insert_with(|| Box::new(RouteTrieNode::default()))
                    .insert_segments(rest);
            }
            SegmentPattern::Wildcard => {
                self.wildcard = true;
            }
        }
    }

    fn canonicalize<'a>(
        &self,
        segments: &[&'a str],
        out: &mut Vec<Cow<'a, str>>,
        changed: &mut bool,
    ) -> bool {
        let Some((&first, rest)) = segments.split_first() else {
            return self.is_terminal;
        };

        // 1. Exact case-insensitive static literal match takes highest priority
        //    (e.g. `/Users/authenticatebyname` beats `/Users/{user_id}`).
        let lower = first.to_ascii_lowercase();
        if let Some((canonical, child)) = self.literals.get(&lower) {
            let prev_len = out.len();
            let prev_changed = *changed;
            if *canonical != first {
                *changed = true;
            }
            out.push(Cow::Borrowed(canonical));
            if child.canonicalize(rest, out, changed) {
                return true;
            }
            out.truncate(prev_len);
            *changed = prev_changed;
        }

        // 2. Affix match (e.g. `stream.{container}`, `Stream.{format}`).
        for edge in &self.affixes {
            if let Some((canonical_seg, seg_changed)) = match_affix(first, edge.prefix, edge.suffix)
            {
                let prev_len = out.len();
                let prev_changed = *changed;
                if seg_changed {
                    *changed = true;
                }
                out.push(canonical_seg);
                if edge.child.canonicalize(rest, out, changed) {
                    return true;
                }
                out.truncate(prev_len);
                *changed = prev_changed;
            }
        }

        // 3. Dynamic path parameter (`{id}`, `{user_id}`, `{name}`, ...):
        //    preserve client casing verbatim.
        if let Some(child) = &self.param {
            let prev_len = out.len();
            let prev_changed = *changed;
            out.push(Cow::Borrowed(first));
            if child.canonicalize(rest, out, changed) {
                return true;
            }
            out.truncate(prev_len);
            *changed = prev_changed;
        }

        // 4. Catch-all wildcard (`{*segment_file}`): preserve remaining path.
        if self.wildcard {
            for &seg in segments {
                out.push(Cow::Borrowed(seg));
            }
            return true;
        }

        false
    }
}

fn match_affix<'a>(
    segment: &'a str,
    prefix: &'static str,
    suffix: &'static str,
) -> Option<(Cow<'a, str>, bool)> {
    let min_len = prefix.len() + suffix.len();
    if segment.len() <= min_len {
        return None;
    }
    let suffix_start = segment.len() - suffix.len();
    if !segment.is_char_boundary(prefix.len()) || !segment.is_char_boundary(suffix_start) {
        return None;
    }
    let actual_prefix = &segment[..prefix.len()];
    let actual_suffix = &segment[suffix_start..];
    if !actual_prefix.eq_ignore_ascii_case(prefix) || !actual_suffix.eq_ignore_ascii_case(suffix) {
        return None;
    }
    if actual_prefix == prefix && actual_suffix == suffix {
        return Some((Cow::Borrowed(segment), false));
    }
    let middle = &segment[prefix.len()..suffix_start];
    Some((Cow::Owned(format!("{prefix}{middle}{suffix}")), true))
}

static ROUTE_TRIE: LazyLock<RouteTrieNode> = LazyLock::new(|| {
    let mut root = RouteTrieNode::default();
    for &template in REGISTERED_API_ROUTES {
        root.insert(template);
    }
    root
});

/// Canonicalize an Emby request path before Axum route matching.
///
/// Returns `Cow::Borrowed(path)` without allocating whenever the path is
/// already canonical or does not match any registered API route.
pub(crate) fn canonicalize_emby_path(path: &str) -> Cow<'_, str> {
    if path.is_empty() || path == "/" {
        return Cow::Borrowed(path);
    }

    let (has_emby_prefix, prefix_changed, rest) = strip_emby_prefix(path);
    let trimmed = rest.trim_end_matches('/');
    if trimmed.is_empty() {
        return Cow::Borrowed(path);
    }
    let had_trailing_slash = trimmed.len() != rest.len();

    let inner = trimmed.strip_prefix('/').unwrap_or(trimmed);
    let segments: Vec<&str> = inner.split('/').collect();
    if segments.iter().any(|segment| segment.is_empty()) {
        return Cow::Borrowed(path);
    }

    let mut out = Vec::with_capacity(segments.len());
    let mut changed = prefix_changed || had_trailing_slash;
    if !ROUTE_TRIE.canonicalize(&segments, &mut out, &mut changed) {
        return Cow::Borrowed(path);
    }

    if !changed {
        return Cow::Borrowed(path);
    }

    let mut rebuilt = String::with_capacity(path.len());
    if has_emby_prefix {
        rebuilt.push_str("/emby");
    }
    for segment in out {
        rebuilt.push('/');
        rebuilt.push_str(&segment);
    }
    Cow::Owned(rebuilt)
}

fn strip_emby_prefix(path: &str) -> (bool, bool, &str) {
    let Some(without_slash) = path.strip_prefix('/') else {
        return (false, false, path);
    };
    let Some((first, tail)) = without_slash.split_once('/') else {
        return (false, false, path);
    };
    if first.eq_ignore_ascii_case("emby") {
        (true, first != "emby", &path[1 + first.len()..])
    } else if first.eq_ignore_ascii_case("mediabrowser") && !tail.is_empty() {
        (true, true, &path[1 + first.len()..])
    } else {
        (false, false, path)
    }
}

fn rewrite_request_uri(uri: &mut Uri) {
    let path = uri.path();
    let Cow::Owned(canonical_path) = canonicalize_emby_path(path) else {
        return;
    };
    let mut parts = uri.clone().into_parts();
    let path_and_query = match uri.query() {
        Some(query) => format!("{canonical_path}?{query}"),
        None => canonical_path,
    };
    if let Ok(pq) = path_and_query.parse() {
        parts.path_and_query = Some(pq);
        if let Ok(rebuilt) = Uri::from_parts(parts) {
            *uri = rebuilt;
        }
    }
}

/// Outermost Tower layer that canonicalizes Emby paths before Axum routing.
#[derive(Debug, Clone, Copy, Default)]
pub struct NormalizeEmbyPathLayer;

impl<S> Layer<S> for NormalizeEmbyPathLayer {
    type Service = NormalizeEmbyPath<S>;

    fn layer(&self, inner: S) -> Self::Service {
        NormalizeEmbyPath::new(inner)
    }
}

/// Outermost Tower service wrapper around an Axum `Router`.
#[derive(Debug, Clone)]
pub struct NormalizeEmbyPath<S> {
    inner: S,
}

impl<S> NormalizeEmbyPath<S> {
    pub fn new(inner: S) -> Self {
        Self { inner }
    }
}

impl<S> NormalizeEmbyPath<S>
where
    S: Service<Request<Body>>,
{
    pub fn into_make_service(self) -> IntoMakeService<Self> {
        ServiceExt::into_make_service(self)
    }

    pub fn into_make_service_with_connect_info<C>(self) -> IntoMakeServiceWithConnectInfo<Self, C> {
        ServiceExt::into_make_service_with_connect_info(self)
    }
}

impl<S, B> Service<Request<B>> for NormalizeEmbyPath<S>
where
    S: Service<Request<B>>,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = S::Future;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, mut req: Request<B>) -> Self::Future {
        rewrite_request_uri(req.uri_mut());
        self.inner.call(req)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_route_table_covers_all_api_modules() {
        assert!(
            REGISTERED_API_ROUTES.len() >= 295,
            "expected all API routes in generated table, found only {}",
            REGISTERED_API_ROUTES.len()
        );
        assert!(REGISTERED_API_ROUTES.contains(&"/Users/AuthenticateByName"));
        assert!(REGISTERED_API_ROUTES.contains(&"/Items/{id}/Images/{image_type}"));
        assert!(REGISTERED_API_ROUTES.contains(&"/embywebsocket"));
    }

    #[test]
    fn canonicalizes_case_insensitive_routes_and_trailing_slashes() {
        assert_eq!(
            canonicalize_emby_path("/Users/authenticatebyname"),
            "/Users/AuthenticateByName"
        );
        assert_eq!(
            canonicalize_emby_path("/emby/items/12345/images/Primary/"),
            "/emby/Items/12345/Images/Primary"
        );
        assert_eq!(
            canonicalize_emby_path("/EMBY/users/AbCdEf/items/latest/"),
            "/emby/Users/AbCdEf/Items/Latest"
        );
        assert_eq!(
            canonicalize_emby_path("/mediabrowser/system/info/public"),
            "/emby/System/Info/Public"
        );
        assert_eq!(canonicalize_emby_path("/EmbyWebSocket"), "/embywebsocket");
        assert_eq!(
            canonicalize_emby_path("/emby/EmbyWebSocket/"),
            "/emby/embywebsocket"
        );
    }

    #[test]
    fn canonicalizes_affix_segments_while_preserving_dynamic_values() {
        assert_eq!(
            canonicalize_emby_path("/Videos/42/STREAM.mkv"),
            "/Videos/42/stream.mkv"
        );
        assert_eq!(
            canonicalize_emby_path("/items/42/srcABC/subtitles/1/stream.VTT"),
            "/Items/42/srcABC/Subtitles/1/Stream.VTT"
        );
        assert_eq!(
            canonicalize_emby_path("/videos/42/hls/Pl1/Seg_001.TS"),
            "/Videos/42/hls/Pl1/Seg_001.TS"
        );
    }

    #[test]
    fn preserves_static_web_assets_and_unknown_paths() {
        assert!(matches!(canonicalize_emby_path("/"), Cow::Borrowed("/")));
        assert!(matches!(
            canonicalize_emby_path("/web/"),
            Cow::Borrowed("/web/")
        ));
        assert!(matches!(
            canonicalize_emby_path("/web/assets/App-AbCd.js"),
            Cow::Borrowed("/web/assets/App-AbCd.js")
        ));
        assert_eq!(
            canonicalize_emby_path("/web/configurationpages/"),
            "/web/ConfigurationPages"
        );
        assert!(matches!(
            canonicalize_emby_path("/NoSuchPath/"),
            Cow::Borrowed("/NoSuchPath/")
        ));
    }

    #[test]
    fn fast_path_does_not_allocate_for_canonical_paths() {
        assert!(matches!(
            canonicalize_emby_path("/Users/12345/Items"),
            Cow::Borrowed("/Users/12345/Items")
        ));
        assert!(matches!(
            canonicalize_emby_path("/emby/Items/42/Images/Primary"),
            Cow::Borrowed("/emby/Items/42/Images/Primary")
        ));
    }

    #[test]
    fn rewrite_request_uri_preserves_query_string() {
        let mut uri: Uri = "/emby/items/42/images/Primary/?tag=abc&maxWidth=400"
            .parse()
            .unwrap();
        rewrite_request_uri(&mut uri);
        assert_eq!(
            uri.to_string(),
            "/emby/Items/42/Images/Primary?tag=abc&maxWidth=400"
        );
    }
}
