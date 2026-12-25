//! Shared public GET responses. No request headers or authentication parameters
//! are stored. A short synchronous lock protects bookkeeping only.
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use emby_core::concurrency::lock_unpoisoned;
use emby_core::error::{AppError, AppResult};
use reqwest::{StatusCode, Url};
use serde::de::DeserializeOwned;
use tokio::sync::Notify;
use tokio::time::Instant;

use super::{
    ProviderHttp, ProviderResponse, classify_upstream_http_status, classify_upstream_request_error,
};

const BUDGET: usize = 16 * 1024 * 1024;
const NOT_FOUND_TTL: Duration = Duration::from_secs(10 * 60);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CacheKind {
    Search,
    Details,
    ExternalIds,
}

impl CacheKind {
    fn for_path(path: &str) -> Self {
        let path = path.split('?').next().unwrap_or_default().trim_matches('/');
        if path.starts_with("find/") || path.ends_with("/external_ids") {
            Self::ExternalIds
        } else if path == "search" || path.starts_with("search/") {
            Self::Search
        } else {
            Self::Details
        }
    }

    fn ttl(self) -> Duration {
        match self {
            Self::Search => Duration::from_secs(5 * 60),
            Self::Details => Duration::from_secs(24 * 3600),
            Self::ExternalIds => Duration::from_secs(7 * 24 * 3600),
        }
    }
}

fn cache_key(http: &ProviderHttp, path: &str, params: &[(&str, &str)]) -> AppResult<Arc<str>> {
    let mut url = Url::parse(&format!("{}{path}", http.base_url))
        .map_err(|_| AppError::ValidationError("Invalid provider URL".into()))?;
    url.query_pairs_mut().extend_pairs(params.iter().copied());
    Ok(normalized_key(http.name, url))
}

fn normalized_key(provider: &str, mut url: Url) -> Arc<str> {
    let mut pairs: Vec<_> = url
        .query_pairs()
        .filter(|(name, _)| {
            matches!(
                name.as_ref(),
                "language"
                    | "query"
                    | "year"
                    | "first_air_date_year"
                    | "include_adult"
                    | "type"
                    | "meta"
                    | "page"
                    | "short"
                    | "season"
                    | "episodeNumber"
                    | "append_to_response"
                    | "external_source"
                    | "remote_id"
                    | "id"
                    | "size"
                    | "width"
                    | "height"
            )
        })
        .map(|(name, value)| (name.into_owned(), value.into_owned()))
        .collect();
    pairs.sort();
    url.set_query(None);
    if !pairs.is_empty() {
        url.query_pairs_mut().extend_pairs(pairs);
    }
    let query = url.query().unwrap_or_default();
    format!(
        "{}:{}{}?{}",
        provider,
        url.origin().ascii_serialization(),
        url.path().trim_end_matches('/'),
        query
    )
    .into()
}

fn is_secret_artwork_query_param(name: &str) -> bool {
    matches!(
        name.trim().to_ascii_lowercase().as_str(),
        "api_key"
            | "apikey"
            | "api-key"
            | "token"
            | "access_token"
            | "refresh_token"
            | "auth"
            | "auth_token"
            | "authorization"
            | "secret"
            | "client_secret"
            | "password"
            | "passwd"
            | "x-emby-token"
    )
}

fn artwork_cache_key(mut url: Url) -> Arc<str> {
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.set_fragment(None);
    let mut pairs: Vec<_> = url
        .query_pairs()
        .filter(|(name, _)| !is_secret_artwork_query_param(name))
        .map(|(name, value)| (name.into_owned(), value.into_owned()))
        .collect();
    pairs.sort();
    url.set_query(None);
    if !pairs.is_empty() {
        url.query_pairs_mut().extend_pairs(pairs);
    }
    let query = url.query().unwrap_or_default();
    format!(
        "artwork:{}{}?{}",
        url.origin().ascii_serialization(),
        url.path().trim_end_matches('/'),
        query
    )
    .into()
}

/// Successful image bodies stream to the blob store. Only negative responses
/// occupy the shared JSON cache, even for simultaneous requests to a dead URL.
pub(crate) async fn get_artwork_response(
    client: &reqwest::Client,
    url: &str,
) -> AppResult<reqwest::Response> {
    let url =
        Url::parse(url).map_err(|_| AppError::ValidationError("Invalid artwork URL".into()))?;
    let key = artwork_cache_key(url.clone());
    let missing = || AppError::NotFound("Artwork HTTP 404 Not Found".into());
    let flight = match super::RESPONSE_CACHE.acquire(key).await {
        Lookup::Hit(_) => return Err(missing()),
        Lookup::Leader(flight) => flight,
    };
    let response = client
        .get(url)
        .send()
        .await
        .map_err(|error| classify_upstream_request_error("Artwork", error))?;
    if response.status() == StatusCode::NOT_FOUND {
        flight.store(None, NOT_FOUND_TTL);
        return Err(missing());
    }
    Ok(response)
}

// None is a cached 404. Charge even empty responses for their keys and metadata.
type Body = Option<Arc<[u8]>>;

struct Entry {
    body: Body,
    expires: Instant,
    cost: usize,
}

#[derive(Default)]
struct State {
    entries: HashMap<Arc<str>, Entry>,
    oldest: VecDeque<Arc<str>>,
    bytes: usize,
    flights: HashMap<Arc<str>, Arc<Notify>>,
}

impl State {
    fn remove(&mut self, key: &str) {
        if let Some(entry) = self.entries.remove(key) {
            self.bytes -= entry.cost;
        }
    }

    fn lookup(&mut self, key: &str) -> Option<Body> {
        let entry = self.entries.get(key)?;
        if entry.expires > Instant::now() {
            return Some(entry.body.clone());
        }
        self.remove(key);
        self.oldest.retain(|old| old.as_ref() != key);
        None
    }

    fn insert(&mut self, key: Arc<str>, body: Body, ttl: Duration) {
        self.remove(&key);
        self.oldest.retain(|old| old.as_ref() != key.as_ref());
        let cost = key.len()
            + body.as_ref().map_or(0, |bytes| bytes.len())
            + size_of::<Entry>()
            + 2 * size_of::<Arc<str>>()
            + 64;
        if cost > BUDGET {
            return;
        }
        while self.bytes + cost > BUDGET {
            let Some(old) = self.oldest.pop_front() else {
                return;
            };
            self.remove(&old);
        }
        self.oldest.push_back(key.clone());
        self.bytes += cost;
        self.entries.insert(
            key,
            Entry {
                body,
                expires: Instant::now() + ttl,
                cost,
            },
        );
    }
}

#[derive(Default)]
pub(super) struct ProviderResponseCache(Mutex<State>);

enum Lookup<'a> {
    Hit(Body),
    Leader(Inflight<'a>),
}

struct Inflight<'a> {
    cache: &'a ProviderResponseCache,
    key: Arc<str>,
}

impl Drop for Inflight<'_> {
    fn drop(&mut self) {
        let notify = lock_unpoisoned(&self.cache.0).flights.remove(&self.key);
        if let Some(notify) = notify {
            notify.notify_waiters();
        }
    }
}

impl ProviderResponseCache {
    async fn acquire(&self, key: Arc<str>) -> Lookup<'_> {
        loop {
            let waiting = {
                let mut state = lock_unpoisoned(&self.0);
                if let Some(body) = state.lookup(&key) {
                    return Lookup::Hit(body);
                }
                let Some(notify) = state.flights.get(&key) else {
                    state.flights.insert(key.clone(), Arc::new(Notify::new()));
                    return Lookup::Leader(Inflight { cache: self, key });
                };
                // Register before releasing the lock so even a completion
                // before the first poll of this future cannot be lost.
                notify.clone().notified_owned()
            };
            waiting.await;
        }
    }
}

impl Inflight<'_> {
    fn store(&self, body: Body, ttl: Duration) {
        lock_unpoisoned(&self.cache.0).insert(self.key.clone(), body, ttl);
    }
}

impl ProviderHttp {
    /// The request future is lazy, so only the leader acquires a rate-limit
    /// permit or authenticates. Followers can independently cancel their wait.
    pub(crate) async fn cached_get<'a, T: DeserializeOwned>(
        &'a self,
        path: &str,
        params: &[(&str, &str)],
        fetch: impl Future<Output = AppResult<ProviderResponse<'a>>>,
    ) -> AppResult<T> {
        let key = cache_key(self, path, params)?;
        let _flight = if self.bypass_cache {
            None
        } else {
            match self.cancellable(self.cache.acquire(key.clone())).await? {
                Lookup::Hit(Some(bytes)) => return self.parse_bytes(&bytes),
                Lookup::Hit(None) => return Err(self.missing()),
                Lookup::Leader(flight) => Some(flight),
            }
        };
        let response = fetch.await?;
        let status = response.status();
        if status == StatusCode::NOT_FOUND {
            lock_unpoisoned(&self.cache.0).insert(key, None, NOT_FOUND_TTL);
            return Err(self.missing());
        }
        if !status.is_success() {
            return Err(classify_upstream_http_status(self.name, status));
        }
        let bytes = self
            .cancellable(response.response.bytes())
            .await?
            .map_err(|error| classify_upstream_request_error(self.name, error))?;
        let parsed = self.parse_bytes(&bytes)?;
        if bytes.len() <= BUDGET {
            lock_unpoisoned(&self.cache.0).insert(
                key,
                Some(Arc::from(bytes.as_ref())),
                CacheKind::for_path(path).ttl(),
            );
        }
        Ok(parsed)
    }

    fn parse_bytes<T: DeserializeOwned>(&self, bytes: &[u8]) -> AppResult<T> {
        serde_json::from_slice(bytes)
            .map_err(|_| AppError::BadGateway(format!("{} 返回了无效的响应数据", self.name)))
    }

    fn missing(&self) -> AppError {
        AppError::NotFound(format!("{} HTTP 404 Not Found", self.name))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_normalized_and_exclude_credentials() -> AppResult<()> {
        let http = ProviderHttp::new("test", "https://example.test/v3", None, 1, Duration::ZERO);
        let a = cache_key(
            &http,
            "/search/movie?query=A%20B&api_key=private",
            &[("year", "2020"), ("token", "private"), ("language", "en")],
        )?;
        let b = cache_key(&http, "/search/movie/?language=en&year=2020&query=A+B", &[])?;
        assert_eq!(a, b);
        assert!(!a.contains("private"));
        assert_ne!(
            a,
            cache_key(&http, "/search/movie?language=zh&year=2020&query=A+B", &[])?
        );
        Ok(())
    }

    #[test]
    fn cache_tiers_and_expiration() {
        for (path, seconds) in [
            ("/search?query=test", 300),
            ("/search/tv", 300),
            ("/tv/12/season/3", 86400),
            ("/movie/42/images", 86400),
            ("/find/tt123", 604800),
            ("/tv/1/external_ids", 604800),
        ] {
            assert_eq!(CacheKind::for_path(path).ttl().as_secs(), seconds);
        }
        assert_eq!(NOT_FOUND_TTL.as_secs(), 600);
        let mut state = State::default();
        for body in [Some(Arc::<[u8]>::from(&b"{}"[..])), None] {
            state.insert("key".into(), body, Duration::ZERO);
            assert!(state.lookup("key").is_none());
            assert_eq!(state.bytes, 0);
            assert!(state.oldest.is_empty());
        }
    }

    #[test]
    fn evicts_oldest_and_bounds_negative_entries_too() {
        let mut state = State::default();
        let body: Arc<[u8]> = vec![0; BUDGET / 2].into();
        state.insert("missing".into(), None, NOT_FOUND_TTL);
        state.insert("one".into(), Some(body.clone()), NOT_FOUND_TTL);
        state.insert("two".into(), Some(body), NOT_FOUND_TTL);
        assert!(state.lookup("missing").is_none());
        assert!(state.lookup("one").is_none());
        assert!(state.lookup("two").is_some());
        assert!(state.bytes <= BUDGET);
    }

    #[test]
    fn overwriting_existing_key_keeps_byte_accounting_exact() {
        let mut state = State::default();
        let small: Arc<[u8]> = vec![1; 128].into();
        let large: Arc<[u8]> = vec![2; 1024].into();
        state.insert("same".into(), Some(small), NOT_FOUND_TTL);
        let first_bytes = state.bytes;
        state.insert("same".into(), Some(large.clone()), NOT_FOUND_TTL);
        assert_eq!(state.entries.len(), 1);
        assert_eq!(state.oldest.len(), 1);
        assert_eq!(state.bytes - first_bytes, large.len() - 128);
        state.remove("same");
        assert_eq!(state.bytes, 0);
    }

    #[tokio::test]
    async fn dropping_leader_releases_waiter_even_without_a_result() {
        let cache = ProviderResponseCache::default();
        let leader = cache.acquire("test".into()).await;
        let waiter = cache.acquire("test".into());
        tokio::pin!(waiter);
        assert!(futures_util::poll!(&mut waiter).is_pending());
        drop(leader);
        let result = tokio::time::timeout(Duration::from_secs(1), waiter).await;
        assert!(matches!(result, Ok(Lookup::Leader(_))));
    }

    #[test]
    fn artwork_keys_preserve_distinct_query_params_while_redacting_secrets() {
        let img_a = Url::parse(
            "https://user:pass@images.example.test/proxy?file=poster_a.jpg&api_key=secret1&token=tok1#frag",
        )
        .unwrap();
        let img_b = Url::parse(
            "https://images.example.test/proxy?file=poster_b.jpg&APIKEY=secret2&X-Emby-Token=tok2",
        )
        .unwrap();
        let img_a_same =
            Url::parse("https://images.example.test/proxy/?access_token=other&file=poster_a.jpg")
                .unwrap();

        let key_a = artwork_cache_key(img_a);
        let key_b = artwork_cache_key(img_b);
        let key_a_same = artwork_cache_key(img_a_same);

        assert_ne!(
            key_a, key_b,
            "distinct query-addressed artwork URLs must never share a 404 negative-cache key"
        );
        assert_eq!(key_a, key_a_same);
        for leaked in [
            "secret1", "secret2", "tok1", "tok2", "other", "user", "pass", "frag",
        ] {
            assert!(!key_a.contains(leaked), "leaked {leaked} in {key_a}");
            assert!(!key_b.contains(leaked), "leaked {leaked} in {key_b}");
        }
        assert!(key_a.contains("file=poster_a.jpg"));
        assert!(key_b.contains("file=poster_b.jpg"));
    }
}
