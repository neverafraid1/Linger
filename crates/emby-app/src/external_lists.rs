//! External list (MDBList public JSON & TMDB List) normalization, parsing,
//! Chinese metadata enrichment, and synchronization engine.

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use chrono::Utc;
use emby_core::concurrency::KeyedAsyncLocks;
use emby_core::error::{AppError, AppResult};
use emby_core::state::{AppState, non_empty_config_value};
use emby_db::models::{ExternalListItemRow, ExternalListRow};
use emby_db::repo::VisibilityPolicy;
use emby_db::repo::external_lists::{self, UpsertExternalListItem};
use futures_util::{StreamExt, stream};
use serde::Serialize;
use serde_json::{Map, Value};
use tokio::sync::{Mutex as AsyncMutex, watch};
use tracing::{debug, info, warn};

use crate::http_client::ProxyHttpClientCache;

const DEFAULT_TMDB_API_BASE: &str = "https://api.themoviedb.org";
const OFFICIAL_TMDB_API_HOST: &str = "api.themoviedb.org";
const TMDB_POSTER_BASE: &str = "https://image.tmdb.org/t/p/w500";
const TMDB_BACKDROP_BASE: &str = "https://image.tmdb.org/t/p/w1280";
const MAX_EXTERNAL_LIST_ITEMS: usize = 500;
const MAX_TMDB_LIST_PAGES: i32 = 25;
const MAX_TMDB_ENRICH_PER_SYNC: usize = 60;
const TMDB_ENRICH_CONCURRENCY: usize = 4;
const HTTP_TIMEOUT_SECS: u64 = 30;
const MAX_EXTERNAL_LIST_REDIRECTS: usize = 5;
const MAX_RESPONSE_BODY_BYTES: usize = 16 * 1024 * 1024;
const MAX_ERROR_MESSAGE_CHARS: usize = 1_000;
const MIN_VALID_YEAR: i32 = 1870;
const MAX_VALID_YEAR: i32 = 2150;

static EXTERNAL_LIST_HTTP_CLIENT: OnceLock<ProxyHttpClientCache> = OnceLock::new();
static EXTERNAL_LIST_SYNC_LOCKS: OnceLock<KeyedAsyncLocks<i64>> = OnceLock::new();

fn sync_lock_for_list(list_id: i64) -> Arc<AsyncMutex<()>> {
    EXTERNAL_LIST_SYNC_LOCKS
        .get_or_init(KeyedAsyncLocks::default)
        .lock_for(list_id)
}

/// Acquire the per-list mutex serializing CRUD updates/deletions against
/// in-flight background or manual external-list synchronizations.
pub async fn lock_external_list_sync(list_id: i64) -> tokio::sync::OwnedMutexGuard<()> {
    sync_lock_for_list(list_id).lock_owned().await
}

fn is_cancelled(cancel_rx: Option<&watch::Receiver<bool>>) -> bool {
    cancel_rx.is_some_and(|rx| *rx.borrow())
}

// ── Outbound SSRF Guard & Secret Redaction ────────────────────────────────────

pub fn is_public_ipv4(address: Ipv4Addr) -> bool {
    let [a, b, c, _] = address.octets();
    // Note: 198.18.0.0/15 is intentionally permitted because transparent proxy
    // tools (Clash / Mihomo / Surge Fake-IP) map public domains into that range.
    !(a == 0
        || a == 10
        || a == 127
        || (a == 100 && (64..=127).contains(&b))
        || (a == 169 && b == 254)
        || (a == 172 && (16..=31).contains(&b))
        || (a == 192 && b == 0 && c == 0)
        || (a == 192 && b == 0 && c == 2)
        || (a == 192 && b == 168)
        || (a == 198 && b == 51 && c == 100)
        || (a == 203 && b == 0 && c == 113)
        || a >= 224)
}

pub fn is_public_ipv6(address: Ipv6Addr) -> bool {
    if let Some(mapped) = address.to_ipv4_mapped() {
        return is_public_ipv4(mapped);
    }
    let segments = address.segments();
    // Reject deprecated IPv4-compatible IPv6 (`::/96`) and NAT64 (`64:ff9b::/96`)
    // ranges whose embedded IPv4 address could target internal networks.
    if segments[..6] == [0; 6] || (segments[0] == 0x0064 && segments[1] == 0xff9b) {
        return false;
    }
    !(address.is_unspecified()
        || address.is_loopback()
        || (segments[0] & 0xfe00) == 0xfc00
        || (segments[0] & 0xffc0) == 0xfe80
        || (segments[0] & 0xffc0) == 0xfec0
        || (segments[0] & 0xff00) == 0xff00
        || (segments[0] == 0x2001 && segments[1] == 0x0db8))
}

fn validate_outbound_ip(address: IpAddr) -> AppResult<()> {
    let public = match address {
        IpAddr::V4(ip) => is_public_ipv4(ip),
        IpAddr::V6(ip) => is_public_ipv6(ip),
    };
    if public {
        Ok(())
    } else {
        Err(AppError::ValidationError(
            "外部榜单地址解析为私有或保留网段，已拒绝访问".into(),
        ))
    }
}

fn validate_outbound_url_syntax(url: &reqwest::Url) -> Result<(String, u16, bool), String> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err("外部榜单地址仅支持 http 或 https 协议".into());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("外部榜单地址不允许包含认证凭据".into());
    }
    let port = url
        .port_or_known_default()
        .ok_or_else(|| "外部榜单地址缺少有效端口".to_string())?;
    let host = url
        .host_str()
        .ok_or_else(|| "外部榜单地址缺少主机名".to_string())?;
    // `reqwest::Url::host_str()` wraps IPv6 literals in square brackets (`[::1]`),
    // so strip brackets before `IpAddr` parsing to avoid bypassing IP validation.
    let bare_host = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host);
    let lower_host = bare_host.trim_end_matches('.').to_ascii_lowercase();
    if lower_host == "localhost"
        || lower_host.ends_with(".localhost")
        || lower_host.ends_with(".local")
        || lower_host.ends_with(".internal")
    {
        return Err("外部榜单地址指向本机或内网保留域名，已拒绝访问".into());
    }
    if let Ok(address) = bare_host.parse::<IpAddr>() {
        validate_outbound_ip(address).map_err(|err| err.to_string())?;
        return Ok((bare_host.to_owned(), port, true));
    }
    Ok((bare_host.to_owned(), port, false))
}

/// Validate an outbound external-list URL against SSRF (loopback, RFC 1918,
/// link-local / cloud metadata `169.254.169.254`, ULA IPv6, unspecified IPs,
/// non-http/https schemes), matching `emby-api/src/routes/images/remote.rs`.
pub async fn validate_outbound_url(url: &reqwest::Url, has_proxy: bool) -> AppResult<()> {
    let (bare_host, port, is_literal_ip) =
        validate_outbound_url_syntax(url).map_err(AppError::ValidationError)?;
    if is_literal_ip || has_proxy {
        // When an explicit HTTP proxy is configured, domain DNS resolution
        // happens on the proxy side; literal private IPs and local hostnames
        // are still blocked above.
        return Ok(());
    }
    let addresses: Vec<_> = tokio::net::lookup_host((bare_host.as_str(), port))
        .await
        .map_err(|error| AppError::ValidationError(format!("无法解析外部榜单主机地址: {error}")))?
        .collect();
    if addresses.is_empty() {
        return Err(AppError::ValidationError(
            "外部榜单主机未解析出任何可用地址".into(),
        ));
    }
    for address in addresses {
        validate_outbound_ip(address.ip())?;
    }
    Ok(())
}

#[cfg(test)]
fn is_official_tmdb_api_host(url: &reqwest::Url) -> bool {
    url.host_str()
        .map(|h| h.trim_end_matches('.'))
        .is_some_and(|h| h.eq_ignore_ascii_case(OFFICIAL_TMDB_API_HOST))
}

fn normalized_url_host(url: &reqwest::Url) -> Option<String> {
    url.host_str()
        .map(|host| host.trim_end_matches('.').to_ascii_lowercase())
}

fn url_matches_pinned_origin(url: &reqwest::Url, pinned: &reqwest::Url) -> bool {
    url.scheme() == pinned.scheme()
        && url.port_or_known_default() == pinned.port_or_known_default()
        && match (normalized_url_host(url), normalized_url_host(pinned)) {
            (Some(actual), Some(expected)) => actual == expected,
            _ => false,
        }
}

async fn resolve_pinned_tmdb_base_url(
    tmdb_api_base_override: Option<&str>,
    has_proxy: bool,
) -> AppResult<reqwest::Url> {
    let raw_base = resolve_tmdb_api_base(tmdb_api_base_override);
    let parsed = reqwest::Url::parse(&raw_base)
        .map_err(|_| AppError::ValidationError("TMDB API 地址格式无效".into()))?;
    validate_outbound_url(&parsed, has_proxy).await?;
    Ok(parsed)
}

fn redact_query_param_case_insensitive(input: &str, param_name: &str) -> String {
    let lower_param = param_name.to_ascii_lowercase();
    let needle = format!("{lower_param}=");
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while !rest.is_empty() {
        let lower_rest = rest.to_ascii_lowercase();
        let Some(pos) = lower_rest.find(&needle) else {
            out.push_str(rest);
            break;
        };
        let boundary_ok = pos == 0
            || matches!(
                rest.as_bytes()[pos - 1],
                b'?' | b'&' | b' ' | b';' | b'"' | b'\'' | b'(' | b'['
            );
        out.push_str(&rest[..pos]);
        if !boundary_ok {
            out.push_str(&rest[pos..pos + needle.len()]);
            rest = &rest[pos + needle.len()..];
            continue;
        }
        out.push_str(&rest[pos..pos + needle.len()]);
        out.push_str("[REDACTED]");
        let after_eq = &rest[pos + needle.len()..];
        let end = after_eq
            .find(['&', ' ', '\t', '\r', '\n', '"', '\'', ')', ']'])
            .unwrap_or(after_eq.len());
        rest = &after_eq[end..];
    }
    out
}

pub fn redact_error_secrets(message: &str, secrets: &[&str]) -> String {
    let mut sanitized = message.to_owned();
    for secret in secrets {
        let trimmed = secret.trim();
        if trimmed.is_empty() {
            continue;
        }
        sanitized = sanitized.replace(trimmed, "[REDACTED]");
        let encoded = urlencoding::encode(trimmed);
        if encoded.as_ref() != trimmed {
            sanitized = sanitized.replace(encoded.as_ref(), "[REDACTED]");
        }
    }
    for param in ["api_key", "apikey", "access_token", "token", "password"] {
        sanitized = redact_query_param_case_insensitive(&sanitized, param);
    }
    sanitized
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExternalListPreset {
    pub id: &'static str,
    pub name: &'static str,
    pub description: &'static str,
    pub provider: &'static str,
    pub source_url: &'static str,
    pub source_list_id: &'static str,
    pub collection_type: &'static str,
    pub show_missing_items: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyncExternalListOutcome {
    pub total_entries: usize,
    pub matched_entries: usize,
    pub synced_collection_items: Option<usize>,
}

pub fn builtin_presets() -> Vec<ExternalListPreset> {
    vec![
        ExternalListPreset {
            id: "imdb_top_250",
            name: "IMDb Top 250",
            description: "IMDb 历史高分电影 Top 250（通过 MDBList 公开 JSON，免 API Key）",
            provider: "mdblist",
            source_url: "https://mdblist.com/lists/seannaber/imdb-top-250/json",
            source_list_id: "",
            collection_type: "movies",
            show_missing_items: true,
        },
        ExternalListPreset {
            id: "mcu_movies",
            name: "漫威电影宇宙 (MCU)",
            description: "按上映顺序整理的漫威系列电影榜单",
            provider: "mdblist",
            source_url: "https://mdblist.com/lists/seannaber/mcu/json",
            source_list_id: "",
            collection_type: "movies",
            show_missing_items: true,
        },
        ExternalListPreset {
            id: "dc_movies",
            name: "DC 电影宇宙",
            description: "DC 超级英雄系列电影榜单",
            provider: "mdblist",
            source_url: "https://mdblist.com/lists/seannaber/dc/json",
            source_list_id: "",
            collection_type: "movies",
            show_missing_items: true,
        },
    ]
}

fn is_valid_mdblist_slug_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment != "."
        && segment != ".."
        && segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

pub fn normalize_mdblist_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("MDBList 榜单地址不能为空".into());
    }

    let candidate = if !trimmed.contains("://") {
        let cleaned = trimmed.trim_matches('/');
        let parts: Vec<&str> = cleaned.split('/').collect();
        match parts.as_slice() {
            [user, slug] | [user, slug, "json"]
                if is_valid_mdblist_slug_segment(user) && is_valid_mdblist_slug_segment(slug) =>
            {
                format!("https://mdblist.com/lists/{user}/{slug}/json")
            }
            _ => {
                return Err("请输入有效的 MDBList URL（http/https）或 user/slug 快捷格式".into());
            }
        }
    } else {
        trimmed.to_owned()
    };

    let mut url = reqwest::Url::parse(&candidate)
        .map_err(|_| "MDBList 榜单地址不是合法的 URL".to_string())?;
    let _ = validate_outbound_url_syntax(&url)?;
    let Some(host) = url.host_str().map(str::to_ascii_lowercase) else {
        return Err("MDBList 榜单地址缺少主机名".into());
    };
    if host == "mdblist.com" || host == "www.mdblist.com" {
        let path = url.path().trim_end_matches('/');
        if path.is_empty() {
            return Err("MDBList URL 缺少榜单路径".into());
        }
        let normalized_path = if path.ends_with("/json") {
            path.to_owned()
        } else {
            format!("{path}/json")
        };
        url.set_path(&normalized_path);
    }
    Ok(url.into())
}

fn extract_positive_numeric_prefix(segment: &str) -> Option<String> {
    let head = segment.split('-').next()?;
    if head.is_empty() || !head.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    head.parse::<u64>()
        .ok()
        .filter(|&id| id > 0)
        .map(|id| id.to_string())
}

pub fn normalize_tmdb_list_id(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("TMDB 榜单 ID 不能为空".into());
    }

    if trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return trimmed
            .parse::<u64>()
            .ok()
            .filter(|&id| id > 0)
            .map(|id| id.to_string())
            .ok_or_else(|| "TMDB 榜单 ID 必须为正整数".into());
    }

    if let Ok(url) = reqwest::Url::parse(trimmed) {
        if !matches!(url.scheme(), "http" | "https") {
            return Err("TMDB 榜单 URL 仅支持 http 或 https 协议".into());
        }
        let host_ok = url
            .host_str()
            .map(str::to_ascii_lowercase)
            .is_some_and(|host| host == "themoviedb.org" || host == "www.themoviedb.org");
        if !host_ok {
            return Err("TMDB 榜单 URL 仅支持 themoviedb.org 官方域名".into());
        }
        if let Some(mut segments) = url.path_segments() {
            while let Some(seg) = segments.next() {
                if seg.eq_ignore_ascii_case("list") {
                    return segments
                        .next()
                        .and_then(extract_positive_numeric_prefix)
                        .ok_or_else(|| "无法从 TMDB 榜单 URL 中提取数字榜单 ID".into());
                }
            }
        }
        return Err("TMDB URL 中未找到 /list/{id} 路径".into());
    }

    let stripped = trimmed.trim_start_matches('/');
    if let Some(rest) = stripped
        .strip_prefix("list/")
        .or_else(|| stripped.strip_prefix("LIST/"))
    {
        let first_seg = rest.split('/').next().unwrap_or("");
        if let Some(id) = extract_positive_numeric_prefix(first_seg) {
            return Ok(id);
        }
    }

    Err("请输入有效的 TMDB 数字榜单 ID 或 themoviedb.org/list/{id} 链接".into())
}

fn resolve_max_items(max_items: Option<i32>) -> usize {
    max_items
        .filter(|&n| n > 0)
        .map(|n| (n as usize).min(MAX_EXTERNAL_LIST_ITEMS))
        .unwrap_or(MAX_EXTERNAL_LIST_ITEMS)
}

fn normalize_media_type(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "movie" | "movies" => Some("Movie"),
        "show" | "tv" | "series" | "tvshow" | "tvshows" => Some("Series"),
        _ => None,
    }
}

fn matches_collection_type(media_type: &str, collection_type: &str) -> bool {
    match collection_type.trim().to_ascii_lowercase().as_str() {
        "movies" => media_type == "Movie",
        "tvshows" => media_type == "Series",
        _ => matches!(media_type, "Movie" | "Series"),
    }
}

fn non_empty_str(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn value_as_f64(value: Option<&Value>) -> Option<f64> {
    match value? {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
    .filter(|v| v.is_finite())
}

fn parse_positive_numeric_id(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::Number(n) => n.as_u64().filter(|&id| id > 0).map(|id| id.to_string()),
        Value::String(s) => {
            let trimmed = s.trim();
            if !trimmed.is_empty() && trimmed.bytes().all(|b| b.is_ascii_digit()) {
                trimmed
                    .parse::<u64>()
                    .ok()
                    .filter(|&id| id > 0)
                    .map(|id| id.to_string())
            } else {
                None
            }
        }
        _ => None,
    }
}

fn parse_imdb_id(value: Option<&Value>) -> Option<String> {
    non_empty_str(value).map(|s| s.to_ascii_lowercase())
}

fn parse_year_value(value: Option<&Value>) -> Option<i32> {
    let year = match value? {
        Value::Number(n) => n.as_i64().and_then(|y| i32::try_from(y).ok()),
        Value::String(s) => {
            let trimmed = s.trim();
            let prefix = trimmed.get(..4).unwrap_or(trimmed);
            prefix.parse::<i32>().ok()
        }
        _ => None,
    }?;
    (MIN_VALID_YEAR..=MAX_VALID_YEAR)
        .contains(&year)
        .then_some(year)
}

fn parse_year_from_object(obj: &Map<String, Value>) -> Option<i32> {
    parse_year_value(obj.get("release_year"))
        .or_else(|| parse_year_value(obj.get("year")))
        .or_else(|| parse_year_value(obj.get("release_date")))
        .or_else(|| parse_year_value(obj.get("first_air_date")))
}

fn parse_mdblist_rating(obj: &Map<String, Value>) -> Option<f32> {
    for key in ["score_average", "rating", "vote_average"] {
        if let Some(val) = value_as_f64(obj.get(key))
            && (0.0..=100.0).contains(&val)
        {
            let normalized = if val > 10.0 { val / 10.0 } else { val };
            return Some(normalized as f32);
        }
    }
    if let Some(score) = value_as_f64(obj.get("score"))
        && (0.0..=100.0).contains(&score)
    {
        return Some((score / 10.0) as f32);
    }
    None
}

fn normalize_image_url(value: Option<&Value>, tmdb_base: &str) -> Option<String> {
    let raw = non_empty_str(value)?;
    if raw.starts_with("http://") || raw.starts_with("https://") {
        Some(raw)
    } else if raw.starts_with('/') {
        Some(format!("{tmdb_base}{raw}"))
    } else {
        None
    }
}

fn tmdb_genre_name_zh(id: i64) -> Option<&'static str> {
    match id {
        12 => Some("冒险"),
        14 => Some("奇幻"),
        16 => Some("动画"),
        18 => Some("剧情"),
        27 => Some("恐怖"),
        28 => Some("动作"),
        35 => Some("喜剧"),
        36 => Some("历史"),
        37 => Some("西部"),
        53 => Some("惊悚"),
        80 => Some("犯罪"),
        99 => Some("纪录"),
        878 => Some("科幻"),
        9648 => Some("悬疑"),
        10402 => Some("音乐"),
        10749 => Some("爱情"),
        10751 => Some("家庭"),
        10752 => Some("战争"),
        10759 => Some("动作冒险"),
        10762 => Some("儿童"),
        10763 => Some("新闻"),
        10764 => Some("真人秀"),
        10765 => Some("科幻奇幻"),
        10766 => Some("肥皂剧"),
        10767 => Some("脱口秀"),
        10768 => Some("战争政治"),
        10770 => Some("电视电影"),
        _ => None,
    }
}

fn parse_genres_from_object(obj: &Map<String, Value>) -> Value {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    if let Some(arr) = obj.get("genres").and_then(Value::as_array) {
        for entry in arr {
            let name = match entry {
                Value::String(s) => Some(s.trim()),
                Value::Object(map) => map.get("name").and_then(Value::as_str).map(str::trim),
                _ => None,
            };
            if let Some(name) = name.filter(|s| !s.is_empty())
                && seen.insert(name.to_lowercase())
            {
                out.push(Value::String(name.to_owned()));
            }
        }
    } else if let Some(arr) = obj.get("genre_ids").and_then(Value::as_array) {
        for entry in arr {
            if let Some(name) = entry.as_i64().and_then(tmdb_genre_name_zh)
                && seen.insert(name.to_lowercase())
            {
                out.push(Value::String(name.to_owned()));
            }
        }
    }
    Value::Array(out)
}

fn deduplicate_and_cap_items(
    items: Vec<UpsertExternalListItem>,
    max_items: Option<i32>,
) -> Vec<UpsertExternalListItem> {
    let cap = resolve_max_items(max_items);
    let mut seen_tmdb: HashSet<(String, String)> = HashSet::new();
    let mut seen_imdb: HashSet<(String, String)> = HashSet::new();
    let mut seen_title: HashSet<(String, String)> = HashSet::new();
    let mut out = Vec::with_capacity(items.len().min(cap));

    for mut item in items {
        if out.len() >= cap {
            break;
        }
        let is_dup_tmdb = item
            .tmdb_id
            .as_deref()
            .is_some_and(|id| seen_tmdb.contains(&(item.media_type.clone(), id.to_owned())));
        let is_dup_imdb = item.imdb_id.as_deref().is_some_and(|id| {
            seen_imdb.contains(&(item.media_type.clone(), id.to_ascii_lowercase()))
        });
        let is_dup_title = item.tmdb_id.is_none()
            && item.imdb_id.is_none()
            && seen_title.contains(&(item.media_type.clone(), item.title.to_lowercase()));
        if is_dup_tmdb || is_dup_imdb || is_dup_title {
            continue;
        }
        if let Some(tmdb) = item.tmdb_id.as_ref() {
            seen_tmdb.insert((item.media_type.clone(), tmdb.clone()));
        }
        if let Some(imdb) = item.imdb_id.as_ref() {
            seen_imdb.insert((item.media_type.clone(), imdb.to_ascii_lowercase()));
        }
        if item.tmdb_id.is_none() && item.imdb_id.is_none() {
            seen_title.insert((item.media_type.clone(), item.title.to_lowercase()));
        }
        item.position = (out.len() + 1) as i32;
        out.push(item);
    }

    out
}

fn parse_mdblist_entry(entry: &Value, collection_type: &str) -> Option<UpsertExternalListItem> {
    let obj = entry.as_object()?;
    let raw_type = obj
        .get("mediatype")
        .or_else(|| obj.get("media_type"))
        .or_else(|| obj.get("type"))
        .and_then(Value::as_str);
    let media_type = match raw_type {
        Some(raw) => normalize_media_type(raw)?,
        None => match collection_type.trim().to_ascii_lowercase().as_str() {
            "movies" => "Movie",
            "tvshows" => "Series",
            _ => return None,
        },
    };
    if !matches_collection_type(media_type, collection_type) {
        return None;
    }

    let title = non_empty_str(obj.get("title")).or_else(|| non_empty_str(obj.get("name")))?;
    let original_title = non_empty_str(obj.get("original_title"))
        .or_else(|| non_empty_str(obj.get("original_name")));
    let tmdb_id = parse_positive_numeric_id(obj.get("tmdb_id"))
        .or_else(|| parse_positive_numeric_id(obj.get("id")));
    let imdb_id = parse_imdb_id(obj.get("imdb_id")).or_else(|| parse_imdb_id(obj.get("imdb")));
    let poster_url = normalize_image_url(
        obj.get("poster_url")
            .or_else(|| obj.get("poster"))
            .or_else(|| obj.get("poster_path")),
        TMDB_POSTER_BASE,
    );
    let backdrop_url = normalize_image_url(
        obj.get("backdrop_url")
            .or_else(|| obj.get("backdrop"))
            .or_else(|| obj.get("backdrop_path")),
        TMDB_BACKDROP_BASE,
    );
    let overview =
        non_empty_str(obj.get("overview")).or_else(|| non_empty_str(obj.get("description")));

    Some(UpsertExternalListItem {
        position: 0,
        media_type: media_type.to_owned(),
        title,
        original_title,
        production_year: parse_year_from_object(obj),
        overview,
        community_rating: parse_mdblist_rating(obj),
        tmdb_id,
        imdb_id,
        poster_url,
        backdrop_url,
        genres: parse_genres_from_object(obj),
    })
}

pub fn parse_mdblist_json(
    body: &str,
    collection_type: &str,
    max_items: Option<i32>,
) -> Result<Vec<UpsertExternalListItem>, String> {
    let root: Value =
        serde_json::from_str(body).map_err(|err| format!("MDBList JSON 解析失败: {err}"))?;
    let raw_items: &[Value] = match &root {
        Value::Array(arr) => arr.as_slice(),
        Value::Object(map) => {
            if let Some(arr) = map.get("items").and_then(Value::as_array) {
                arr.as_slice()
            } else if let Some(arr) = map.get("results").and_then(Value::as_array) {
                arr.as_slice()
            } else if let Some(err) = map.get("error").and_then(Value::as_str) {
                return Err(format!("MDBList 返回错误: {err}"));
            } else {
                return Err("MDBList JSON 缺少榜单条目数组".into());
            }
        }
        _ => return Err("MDBList JSON 顶层结构不是数组或对象".into()),
    };

    let parsed: Vec<UpsertExternalListItem> = raw_items
        .iter()
        .filter_map(|entry| parse_mdblist_entry(entry, collection_type))
        .collect();
    Ok(deduplicate_and_cap_items(parsed, max_items))
}

fn parse_tmdb_list_entry(entry: &Value, collection_type: &str) -> Option<UpsertExternalListItem> {
    let obj = entry.as_object()?;
    let media_type = match obj.get("media_type").and_then(Value::as_str) {
        Some(raw) => normalize_media_type(raw)?,
        None => {
            if obj.contains_key("first_air_date")
                || (obj.contains_key("name") && !obj.contains_key("title"))
            {
                "Series"
            } else if obj.contains_key("title") {
                "Movie"
            } else {
                return None;
            }
        }
    };
    if !matches_collection_type(media_type, collection_type) {
        return None;
    }

    let title = non_empty_str(obj.get("title")).or_else(|| non_empty_str(obj.get("name")))?;
    let original_title = non_empty_str(obj.get("original_title"))
        .or_else(|| non_empty_str(obj.get("original_name")));
    let tmdb_id = parse_positive_numeric_id(obj.get("id"));
    let imdb_id = parse_imdb_id(obj.get("imdb_id"));
    let community_rating = value_as_f64(obj.get("vote_average"))
        .filter(|v| (0.0..=10.0).contains(v))
        .map(|v| v as f32);
    let poster_url = normalize_image_url(obj.get("poster_path"), TMDB_POSTER_BASE);
    let backdrop_url = normalize_image_url(obj.get("backdrop_path"), TMDB_BACKDROP_BASE);

    Some(UpsertExternalListItem {
        position: 0,
        media_type: media_type.to_owned(),
        title,
        original_title,
        production_year: parse_year_from_object(obj),
        overview: non_empty_str(obj.get("overview")),
        community_rating,
        tmdb_id,
        imdb_id,
        poster_url,
        backdrop_url,
        genres: parse_genres_from_object(obj),
    })
}

pub fn parse_tmdb_list_page(
    body: &str,
    collection_type: &str,
) -> Result<(Vec<UpsertExternalListItem>, i32), String> {
    let root: Value =
        serde_json::from_str(body).map_err(|err| format!("TMDB 榜单 JSON 解析失败: {err}"))?;
    let Some(obj) = root.as_object() else {
        return Err("TMDB 榜单响应不是有效的 JSON 对象".into());
    };
    let Some(raw_items) = obj
        .get("items")
        .or_else(|| obj.get("results"))
        .and_then(Value::as_array)
    else {
        if let Some(msg) = obj.get("status_message").and_then(Value::as_str) {
            return Err(format!("TMDB 返回错误: {msg}"));
        }
        return Err("TMDB 榜单响应缺少 items 数组".into());
    };

    let total_pages = if let Some(pages) = obj
        .get("total_pages")
        .and_then(Value::as_i64)
        .filter(|&p| p >= 1)
    {
        i32::try_from(pages).unwrap_or(i32::MAX)
    } else if let Some(item_count) = obj
        .get("item_count")
        .and_then(Value::as_i64)
        .filter(|&c| c > 0)
    {
        if (raw_items.len() as i64) >= item_count || raw_items.is_empty() {
            1
        } else {
            i32::try_from((item_count + 19) / 20).unwrap_or(1).max(1)
        }
    } else {
        1
    };

    let mut items = Vec::with_capacity(raw_items.len());
    for entry in raw_items {
        if let Some(mut parsed) = parse_tmdb_list_entry(entry, collection_type) {
            parsed.position = (items.len() + 1) as i32;
            items.push(parsed);
        }
    }

    Ok((items, total_pages))
}

fn resolve_tmdb_api_base(test_override: Option<&str>) -> String {
    test_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.trim_end_matches('/').to_owned())
        .unwrap_or_else(|| DEFAULT_TMDB_API_BASE.to_owned())
}

fn build_tmdb_endpoint(base: &str, path_after_v3: &str) -> String {
    let trimmed = base.trim_end_matches('/');
    if trimmed.ends_with("/3") {
        format!("{trimmed}/{path_after_v3}")
    } else {
        format!("{trimmed}/3/{path_after_v3}")
    }
}

fn apply_tmdb_auth(req: reqwest::RequestBuilder, api_key: Option<&str>) -> reqwest::RequestBuilder {
    let Some(key) = api_key.map(str::trim).filter(|k| !k.is_empty()) else {
        return req;
    };
    if key.starts_with("eyJ") {
        req.bearer_auth(key)
    } else {
        req.query(&[("api_key", key)])
    }
}

async fn http_client(state: &AppState) -> AppResult<reqwest::Client> {
    let client = EXTERNAL_LIST_HTTP_CLIENT
        .get_or_init(ProxyHttpClientCache::new)
        .get_or_build(state, |builder| {
            builder
                .timeout(Duration::from_secs(HTTP_TIMEOUT_SECS))
                .redirect(reqwest::redirect::Policy::none())
                .user_agent("Linlang/1.0")
        })
        .await?;
    Ok(client)
}

fn classify_http_error(context: &str, err: reqwest::Error) -> AppError {
    let is_timeout = err.is_timeout();
    let sanitized = redact_error_secrets(&err.without_url().to_string(), &[]);
    if is_timeout {
        AppError::GatewayTimeout(format!("{context}请求超时: {sanitized}"))
    } else {
        AppError::BadGateway(format!("{context}请求失败: {sanitized}"))
    }
}

/// Perform an SSRF-safe GET request with manual per-hop redirect validation
/// (`reqwest::redirect::Policy::none()`). When `pinned_tmdb_origin` is set,
/// EVERY hop is additionally pinned to the validated TMDB base origin
/// `(scheme, host, port)` before attaching `tmdb_api_key`, supporting custom
/// `tmdb_api_base_override` mirrors while preventing cross-origin credential leaks.
#[allow(clippy::too_many_arguments)]
async fn send_ssrf_safe_get(
    client: &reqwest::Client,
    initial_url: &str,
    query_params: &[(&str, &str)],
    has_proxy: bool,
    tmdb_api_key: Option<&str>,
    pinned_tmdb_origin: Option<&reqwest::Url>,
    context: &str,
) -> AppResult<reqwest::Response> {
    let mut current = reqwest::Url::parse(initial_url)
        .map_err(|_| AppError::ValidationError(format!("{context}请求地址格式无效")))?;
    if !query_params.is_empty() {
        let mut pairs = current.query_pairs_mut();
        for (k, v) in query_params {
            pairs.append_pair(k, v);
        }
    }

    for redirect_count in 0..=MAX_EXTERNAL_LIST_REDIRECTS {
        validate_outbound_url(&current, has_proxy).await?;
        if let Some(pinned) = pinned_tmdb_origin
            && !url_matches_pinned_origin(&current, pinned)
        {
            let expected_host = pinned.host_str().unwrap_or(OFFICIAL_TMDB_API_HOST);
            return Err(AppError::ValidationError(format!(
                "TMDB 请求仅允许访问已配置的目标源 ({expected_host})，已拒绝跨源请求或重定向"
            )));
        }

        let mut req = client.get(current.clone());
        if pinned_tmdb_origin.is_some() {
            req = apply_tmdb_auth(req, tmdb_api_key);
        }
        let response = req
            .send()
            .await
            .map_err(|err| classify_http_error(context, err))?;
        if !response.status().is_redirection() {
            return Ok(response);
        }
        if redirect_count == MAX_EXTERNAL_LIST_REDIRECTS {
            return Err(AppError::ValidationError(format!(
                "{context}重定向次数过多"
            )));
        }
        let location = response
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|value| value.to_str().ok())
            .ok_or_else(|| {
                AppError::ValidationError(format!("{context}重定向响应缺少有效的 Location 头"))
            })?;
        current = current
            .join(location)
            .map_err(|_| AppError::ValidationError(format!("{context}重定向目标地址无效")))?;
    }
    unreachable!("redirect loop has a bounded return path")
}

async fn read_response_text_limited(
    mut response: reqwest::Response,
    context: &str,
) -> AppResult<String> {
    if response
        .content_length()
        .is_some_and(|len| len > MAX_RESPONSE_BODY_BYTES as u64)
    {
        return Err(AppError::BadGateway(format!(
            "{context}响应体过大，超过限制"
        )));
    }
    let mut buf = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|err| classify_http_error(context, err))?
    {
        if buf.len().saturating_add(chunk.len()) > MAX_RESPONSE_BODY_BYTES {
            return Err(AppError::BadGateway(format!(
                "{context}响应体过大，超过限制"
            )));
        }
        buf.extend_from_slice(&chunk);
    }
    String::from_utf8(buf)
        .map_err(|_| AppError::BadGateway(format!("{context}响应不是有效的 UTF-8 文本")))
}

async fn fetch_mdblist_items(
    client: &reqwest::Client,
    list: &ExternalListRow,
    has_proxy: bool,
) -> AppResult<Vec<UpsertExternalListItem>> {
    let url = normalize_mdblist_url(&list.source_url).map_err(AppError::ValidationError)?;
    let response = send_ssrf_safe_get(client, &url, &[], has_proxy, None, None, "MDBList").await?;
    let status = response.status();
    if !status.is_success() {
        return Err(AppError::BadGateway(format!(
            "MDBList 返回异常状态码（HTTP {}）",
            status.as_u16()
        )));
    }
    let body = read_response_text_limited(response, "MDBList").await?;
    parse_mdblist_json(&body, &list.collection_type, list.max_items).map_err(AppError::BadGateway)
}

#[allow(clippy::too_many_arguments)]
async fn fetch_tmdb_list_items(
    state: &AppState,
    client: &reqwest::Client,
    list: &ExternalListRow,
    tmdb_api_key: Option<&str>,
    tmdb_api_base_override: Option<&str>,
    has_proxy: bool,
    language: &str,
    cancel_rx: Option<&watch::Receiver<bool>>,
) -> Result<Vec<UpsertExternalListItem>, SyncStepError> {
    let raw_id = if !list.source_list_id.trim().is_empty() {
        list.source_list_id.as_str()
    } else {
        list.source_url.as_str()
    };
    let list_id = normalize_tmdb_list_id(raw_id)
        .map_err(AppError::ValidationError)
        .map_err(SyncStepError::Failed)?;
    let Some(api_key) = tmdb_api_key else {
        return Err(SyncStepError::Failed(AppError::ValidationError(
            "同步 TMDB 榜单需要先在系统设置中配置 TMDB API Key".into(),
        )));
    };

    let pinned_base = resolve_pinned_tmdb_base_url(tmdb_api_base_override, has_proxy)
        .await
        .map_err(SyncStepError::Failed)?;
    let api_base = resolve_tmdb_api_base(tmdb_api_base_override);
    let endpoint = build_tmdb_endpoint(&api_base, &format!("list/{list_id}"));
    let cap = resolve_max_items(list.max_items);
    let mut collected = Vec::new();
    let mut page = 1_i32;
    let mut max_page = 1_i32;

    while page <= max_page && page <= MAX_TMDB_LIST_PAGES && collected.len() < cap {
        if is_cancelled(cancel_rx) {
            return Err(SyncStepError::Cancelled);
        }
        let _permit = if tmdb_api_base_override.is_none() {
            state.tmdb_rate_limiter.acquire(None).await
        } else {
            None
        };
        let page_str = page.to_string();
        let response = send_ssrf_safe_get(
            client,
            &endpoint,
            &[("language", language), ("page", page_str.as_str())],
            has_proxy,
            Some(api_key),
            Some(&pinned_base),
            "TMDB 榜单",
        )
        .await
        .map_err(SyncStepError::Failed)?;
        let status = response.status();
        if !status.is_success() {
            return Err(SyncStepError::Failed(AppError::BadGateway(format!(
                "TMDB 榜单返回异常状态码（HTTP {}）",
                status.as_u16()
            ))));
        }
        let body = read_response_text_limited(response, "TMDB 榜单")
            .await
            .map_err(SyncStepError::Failed)?;
        let (page_items, total_pages) = parse_tmdb_list_page(&body, &list.collection_type)
            .map_err(AppError::BadGateway)
            .map_err(SyncStepError::Failed)?;
        if page == 1 {
            max_page = total_pages.clamp(1, MAX_TMDB_LIST_PAGES);
        }
        if page_items.is_empty() && page > 1 {
            break;
        }
        collected.extend(page_items);
        page += 1;
    }

    Ok(deduplicate_and_cap_items(collected, list.max_items))
}

fn has_non_empty_text(value: Option<&str>) -> bool {
    value.map(str::trim).is_some_and(|s| !s.is_empty())
}

fn has_non_empty_genres(value: &Value) -> bool {
    value.as_array().is_some_and(|arr| !arr.is_empty())
}

fn merge_existing_enriched_metadata(
    items: &mut [UpsertExternalListItem],
    existing: &[ExternalListItemRow],
) {
    let mut by_tmdb: HashMap<(&str, &str), &ExternalListItemRow> =
        HashMap::with_capacity(existing.len());
    let mut by_imdb: HashMap<(&str, String), &ExternalListItemRow> =
        HashMap::with_capacity(existing.len());

    for row in existing {
        if let Some(tmdb) = row
            .tmdb_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            by_tmdb
                .entry((row.media_type.as_str(), tmdb))
                .or_insert(row);
        }
        if let Some(imdb) = row
            .imdb_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            by_imdb
                .entry((row.media_type.as_str(), imdb.to_ascii_lowercase()))
                .or_insert(row);
        }
    }

    for item in items {
        let matched = item
            .tmdb_id
            .as_deref()
            .and_then(|tmdb| by_tmdb.get(&(item.media_type.as_str(), tmdb)).copied())
            .or_else(|| {
                item.imdb_id.as_deref().and_then(|imdb| {
                    by_imdb
                        .get(&(item.media_type.as_str(), imdb.to_ascii_lowercase()))
                        .copied()
                })
            });
        let Some(prev) = matched else {
            continue;
        };

        let incoming_lacks_enrichment = !has_non_empty_text(item.poster_url.as_deref())
            && !has_non_empty_text(item.overview.as_deref());
        let prev_is_enriched = has_non_empty_text(prev.poster_url.as_deref())
            && has_non_empty_text(prev.overview.as_deref());

        if incoming_lacks_enrichment && prev_is_enriched && !prev.title.trim().is_empty() {
            if item.original_title.is_none() && item.title != prev.title {
                item.original_title = Some(item.title.clone());
            }
            item.title = prev.title.clone();
        }
        if !has_non_empty_text(item.original_title.as_deref()) {
            item.original_title = prev.original_title.clone();
        }
        if !has_non_empty_text(item.overview.as_deref()) {
            item.overview = prev.overview.clone();
        }
        if !has_non_empty_text(item.poster_url.as_deref()) {
            item.poster_url = prev.poster_url.clone();
        }
        if !has_non_empty_text(item.backdrop_url.as_deref()) {
            item.backdrop_url = prev.backdrop_url.clone();
        }
        if item.community_rating.is_none() {
            item.community_rating = prev.community_rating;
        }
        if !has_non_empty_genres(&item.genres) && has_non_empty_genres(&prev.genres) {
            item.genres = prev.genres.clone();
        }
    }
}

struct TmdbItemEnrichment {
    title: Option<String>,
    original_title: Option<String>,
    overview: Option<String>,
    poster_url: Option<String>,
    backdrop_url: Option<String>,
    community_rating: Option<f32>,
    genres: Value,
}

#[allow(clippy::too_many_arguments)]
async fn fetch_tmdb_item_enrichment(
    state: &AppState,
    client: &reqwest::Client,
    tmdb_api_key: &str,
    tmdb_api_base_override: Option<&str>,
    has_proxy: bool,
    media_type: &str,
    tmdb_id: &str,
    language: &str,
) -> Result<TmdbItemEnrichment, String> {
    let _permit = if tmdb_api_base_override.is_none() {
        state.tmdb_rate_limiter.acquire(None).await
    } else {
        None
    };
    let kind = if media_type == "Series" {
        "tv"
    } else {
        "movie"
    };
    let pinned_base = resolve_pinned_tmdb_base_url(tmdb_api_base_override, has_proxy)
        .await
        .map_err(|err| redact_error_secrets(&err.to_string(), &[tmdb_api_key]))?;
    let api_base = resolve_tmdb_api_base(tmdb_api_base_override);
    let endpoint = build_tmdb_endpoint(&api_base, &format!("{kind}/{tmdb_id}"));
    let response = send_ssrf_safe_get(
        client,
        &endpoint,
        &[("language", language)],
        has_proxy,
        Some(tmdb_api_key),
        Some(&pinned_base),
        "TMDB 详情",
    )
    .await
    .map_err(|err| redact_error_secrets(&err.to_string(), &[tmdb_api_key]))?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!("HTTP {}", status.as_u16()));
    }
    let body = read_response_text_limited(response, "TMDB 详情")
        .await
        .map_err(|err| redact_error_secrets(&err.to_string(), &[tmdb_api_key]))?;
    let root: Value = serde_json::from_str(&body).map_err(|err| err.to_string())?;
    let Some(obj) = root.as_object() else {
        return Err("TMDB 详情响应不是 JSON 对象".into());
    };
    let title = if media_type == "Series" {
        non_empty_str(obj.get("name")).or_else(|| non_empty_str(obj.get("title")))
    } else {
        non_empty_str(obj.get("title")).or_else(|| non_empty_str(obj.get("name")))
    };
    let original_title = if media_type == "Series" {
        non_empty_str(obj.get("original_name")).or_else(|| non_empty_str(obj.get("original_title")))
    } else {
        non_empty_str(obj.get("original_title")).or_else(|| non_empty_str(obj.get("original_name")))
    };
    let community_rating = value_as_f64(obj.get("vote_average"))
        .filter(|&v| v > 0.0 && v <= 10.0)
        .map(|v| v as f32);

    Ok(TmdbItemEnrichment {
        title,
        original_title,
        overview: non_empty_str(obj.get("overview")),
        poster_url: normalize_image_url(obj.get("poster_path"), TMDB_POSTER_BASE),
        backdrop_url: normalize_image_url(obj.get("backdrop_path"), TMDB_BACKDROP_BASE),
        community_rating,
        genres: parse_genres_from_object(obj),
    })
}

#[allow(clippy::too_many_arguments)]
async fn enrich_missing_mdblist_items(
    state: &AppState,
    client: &reqwest::Client,
    list_id: i64,
    effective_library_ids: &[i64],
    tmdb_api_key: &str,
    tmdb_api_base_override: Option<&str>,
    has_proxy: bool,
    language: &str,
    items: &mut [UpsertExternalListItem],
    cancel_rx: Option<&watch::Receiver<bool>>,
) -> Result<(), SyncStepError> {
    if is_cancelled(cancel_rx) {
        return Err(SyncStepError::Cancelled);
    }
    let tmdb_pairs: Vec<(String, String)> = items
        .iter()
        .filter_map(|item| {
            item.tmdb_id
                .as_ref()
                .map(|id| (item.media_type.clone(), id.clone()))
        })
        .collect();
    let imdb_pairs: Vec<(String, String)> = items
        .iter()
        .filter_map(|item| {
            item.imdb_id
                .as_ref()
                .map(|id| (item.media_type.clone(), id.to_ascii_lowercase()))
        })
        .collect();

    let (matched_tmdb, matched_imdb) = external_lists::find_matched_provider_keys(
        &state.db,
        effective_library_ids,
        &tmdb_pairs,
        &imdb_pairs,
    )
    .await
    .map_err(SyncStepError::Failed)?;

    let candidates: Vec<(usize, String, String)> = items
        .iter()
        .enumerate()
        .filter_map(|(idx, item)| {
            let locally_matched =
                item.tmdb_id.as_ref().is_some_and(|id| {
                    matched_tmdb.contains(&(item.media_type.clone(), id.clone()))
                }) || item.imdb_id.as_ref().is_some_and(|id| {
                    matched_imdb.contains(&(item.media_type.clone(), id.to_ascii_lowercase()))
                });
            if locally_matched {
                return None;
            }
            let already_enriched = has_non_empty_text(item.poster_url.as_deref())
                && has_non_empty_text(item.overview.as_deref());
            if already_enriched {
                return None;
            }
            let tmdb_id = item.tmdb_id.clone()?;
            Some((idx, item.media_type.clone(), tmdb_id))
        })
        .take(MAX_TMDB_ENRICH_PER_SYNC)
        .collect();

    if candidates.is_empty() {
        return Ok(());
    }

    let enrichments: Vec<(usize, Option<TmdbItemEnrichment>)> = stream::iter(candidates)
        .map(|(idx, media_type, tmdb_id)| async move {
            if is_cancelled(cancel_rx) {
                return (idx, None);
            }
            match fetch_tmdb_item_enrichment(
                state,
                client,
                tmdb_api_key,
                tmdb_api_base_override,
                has_proxy,
                &media_type,
                &tmdb_id,
                language,
            )
            .await
            {
                Ok(enrichment) => (idx, Some(enrichment)),
                Err(error) => {
                    debug!(
                        list_id,
                        %media_type,
                        %tmdb_id,
                        %error,
                        "Skipped TMDB enrichment for missing external list item"
                    );
                    (idx, None)
                }
            }
        })
        .buffer_unordered(TMDB_ENRICH_CONCURRENCY)
        .collect()
        .await;

    if is_cancelled(cancel_rx) {
        return Err(SyncStepError::Cancelled);
    }

    for (idx, maybe_enrichment) in enrichments {
        let Some(enrichment) = maybe_enrichment else {
            continue;
        };
        let Some(item) = items.get_mut(idx) else {
            continue;
        };
        if let Some(zh_title) = enrichment.title {
            if item.original_title.is_none() {
                item.original_title = enrichment
                    .original_title
                    .or_else(|| (item.title != zh_title).then(|| item.title.clone()));
            }
            item.title = zh_title;
        } else if item.original_title.is_none() {
            item.original_title = enrichment.original_title;
        }
        if let Some(overview) = enrichment.overview {
            item.overview = Some(overview);
        }
        if let Some(poster_url) = enrichment.poster_url {
            item.poster_url = Some(poster_url);
        }
        if let Some(backdrop_url) = enrichment.backdrop_url {
            item.backdrop_url = Some(backdrop_url);
        }
        if let Some(rating) = enrichment.community_rating {
            item.community_rating = Some(rating);
        }
        if has_non_empty_genres(&enrichment.genres) {
            item.genres = enrichment.genres;
        }
    }

    Ok(())
}

async fn resolve_effective_physical_library_ids(
    state: &AppState,
    source_library_ids: &[i64],
) -> AppResult<Vec<i64>> {
    let libraries = emby_db::repo::libraries::get_all(&state.db).await?;
    let physical_ids: Vec<i64> = libraries
        .into_iter()
        .filter(|lib| !lib.is_virtual())
        .map(|lib| lib.id)
        .collect();
    if source_library_ids.is_empty() {
        return Ok(physical_ids);
    }
    let allowed: HashSet<i64> = source_library_ids.iter().copied().collect();
    Ok(physical_ids
        .into_iter()
        .filter(|id| allowed.contains(id))
        .collect())
}

fn truncate_error_message(message: &str, max_chars: usize) -> String {
    let mut out: String = message.chars().take(max_chars).collect();
    if message.chars().count() > max_chars {
        out.push_str("...");
    }
    out
}

enum SyncStepError {
    Cancelled,
    Failed(AppError),
}

fn ordered_collection_version_ids(
    list: &ExternalListRow,
    persisted_items: &[ExternalListItemRow],
    matched_map: &HashMap<i64, i64>,
) -> Vec<i64> {
    let cap = resolve_max_items(list.max_items);
    let mut ordered_ids = Vec::with_capacity(list.pinned_item_ids.len() + matched_map.len());
    let mut seen = HashSet::with_capacity(list.pinned_item_ids.len() + matched_map.len());
    for &pinned_id in &list.pinned_item_ids {
        if ordered_ids.len() >= cap {
            break;
        }
        if pinned_id > 0 && seen.insert(pinned_id) {
            ordered_ids.push(pinned_id);
        }
    }
    for item in persisted_items {
        if ordered_ids.len() >= cap {
            break;
        }
        if !matches_collection_type(&item.media_type, &list.collection_type) {
            continue;
        }
        if let Some(&version_id) = matched_map.get(&item.id)
            && seen.insert(version_id)
        {
            ordered_ids.push(version_id);
        }
    }
    ordered_ids
}

async fn sync_collection_for_external_list(
    state: &AppState,
    list: &ExternalListRow,
    persisted_items: &[ExternalListItemRow],
    matched_map: &HashMap<i64, i64>,
) -> AppResult<Option<usize>> {
    if list.output_mode != "collection" {
        return Ok(None);
    }
    let Some(collection_id) = list.target_collection_id else {
        return Ok(None);
    };
    let ordered_ids = ordered_collection_version_ids(list, persisted_items, matched_map);
    let count =
        emby_db::repo::collections::replace_items_ordered(&state.db, collection_id, &ordered_ids)
            .await?;
    Ok(Some(count))
}

struct RuntimeSyncSnapshot {
    tmdb_api_key: Option<String>,
    tmdb_api_base_override: Option<String>,
    preferred_language: String,
    has_proxy: bool,
    http_proxy: Option<String>,
}

async fn load_runtime_sync_snapshot(state: &AppState) -> RuntimeSyncSnapshot {
    let rt = state.runtime_config.read().await;
    let http_proxy = non_empty_config_value(rt.http_proxy.clone());
    RuntimeSyncSnapshot {
        tmdb_api_key: non_empty_config_value(rt.tmdb_api_key.clone()),
        tmdb_api_base_override: non_empty_config_value(rt.tmdb_api_base_override.clone()),
        preferred_language: non_empty_config_value(rt.preferred_metadata_language.clone())
            .unwrap_or_else(|| "zh-CN".to_owned()),
        has_proxy: http_proxy.is_some(),
        http_proxy,
    }
}

async fn sync_external_list_inner(
    state: &AppState,
    list: &ExternalListRow,
    snap: &RuntimeSyncSnapshot,
    cancel_rx: Option<&watch::Receiver<bool>>,
) -> Result<SyncExternalListOutcome, SyncStepError> {
    if is_cancelled(cancel_rx) {
        return Err(SyncStepError::Cancelled);
    }
    let client = http_client(state).await.map_err(SyncStepError::Failed)?;

    let mut fetched_items = match list.provider.as_str() {
        "mdblist" => fetch_mdblist_items(&client, list, snap.has_proxy)
            .await
            .map_err(SyncStepError::Failed)?,
        "tmdb_list" => {
            fetch_tmdb_list_items(
                state,
                &client,
                list,
                snap.tmdb_api_key.as_deref(),
                snap.tmdb_api_base_override.as_deref(),
                snap.has_proxy,
                &snap.preferred_language,
                cancel_rx,
            )
            .await?
        }
        other => {
            return Err(SyncStepError::Failed(AppError::ValidationError(format!(
                "不支持的外部榜单来源: {other}"
            ))));
        }
    };

    if is_cancelled(cancel_rx) {
        return Err(SyncStepError::Cancelled);
    }

    let effective_library_ids =
        resolve_effective_physical_library_ids(state, &list.source_library_ids)
            .await
            .map_err(SyncStepError::Failed)?;

    if list.provider == "mdblist" {
        let existing_items = external_lists::list_items(&state.db, list.id)
            .await
            .map_err(SyncStepError::Failed)?;
        merge_existing_enriched_metadata(&mut fetched_items, &existing_items);

        if list.show_missing_items
            && let Some(api_key) = snap.tmdb_api_key.as_deref()
        {
            enrich_missing_mdblist_items(
                state,
                &client,
                list.id,
                &effective_library_ids,
                api_key,
                snap.tmdb_api_base_override.as_deref(),
                snap.has_proxy,
                &snap.preferred_language,
                &mut fetched_items,
                cancel_rx,
            )
            .await?;
        }
    }

    if is_cancelled(cancel_rx) {
        return Err(SyncStepError::Cancelled);
    }

    external_lists::replace_items(&state.db, list.id, &fetched_items)
        .await
        .map_err(SyncStepError::Failed)?;
    let persisted_items = external_lists::list_items(&state.db, list.id)
        .await
        .map_err(SyncStepError::Failed)?;
    let matched_map = external_lists::match_items_to_local_versions(
        &state.db,
        list.id,
        &effective_library_ids,
        VisibilityPolicy::default(),
    )
    .await
    .map_err(SyncStepError::Failed)?;

    let total_entries = persisted_items.len();
    let matched_entries = matched_map.len();
    let synced_collection_items =
        sync_collection_for_external_list(state, list, &persisted_items, &matched_map)
            .await
            .map_err(SyncStepError::Failed)?;

    external_lists::update_sync_status(
        &state.db,
        list.id,
        "ok",
        None,
        i32::try_from(total_entries).unwrap_or(i32::MAX),
        i32::try_from(matched_entries).unwrap_or(i32::MAX),
        Some(Utc::now()),
    )
    .await
    .map_err(SyncStepError::Failed)?;

    state.invalidate_media_read_cache().await;

    Ok(SyncExternalListOutcome {
        total_entries,
        matched_entries,
        synced_collection_items,
    })
}

/// Re-evaluate local library matches and synchronize the backing collection
/// using already-persisted external list items (without fetching upstream).
/// Serialized with `sync_external_list` via the per-`list_id` async lock.
pub async fn refresh_local_matches_and_collection(
    state: &AppState,
    list_id: i64,
) -> AppResult<SyncExternalListOutcome> {
    let guard = lock_external_list_sync(list_id).await;
    refresh_local_matches_and_collection_locked(state, list_id, &guard).await
}

/// Variant of [`refresh_local_matches_and_collection`] for callers (such as
/// `PUT /Linlang/ExternalLists/{id}`) that already hold [`lock_external_list_sync`].
pub async fn refresh_local_matches_and_collection_locked(
    state: &AppState,
    list_id: i64,
    _sync_guard: &tokio::sync::OwnedMutexGuard<()>,
) -> AppResult<SyncExternalListOutcome> {
    let list = external_lists::get_by_id(&state.db, list_id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("外部榜单 {list_id} 不存在")))?;
    let effective_library_ids =
        resolve_effective_physical_library_ids(state, &list.source_library_ids).await?;
    let persisted_items = external_lists::list_items(&state.db, list.id).await?;
    let matched_map = external_lists::match_items_to_local_versions(
        &state.db,
        list.id,
        &effective_library_ids,
        VisibilityPolicy::default(),
    )
    .await?;
    let cap = resolve_max_items(list.max_items);
    let eligible_items: Vec<ExternalListItemRow> = persisted_items
        .into_iter()
        .filter(|item| matches_collection_type(&item.media_type, &list.collection_type))
        .take(cap)
        .collect();
    let total_entries = eligible_items.len();
    let matched_entries = eligible_items
        .iter()
        .filter(|item| matched_map.contains_key(&item.id))
        .count();
    let synced_collection_items =
        sync_collection_for_external_list(state, &list, &eligible_items, &matched_map).await?;

    external_lists::update_sync_status(
        &state.db,
        list.id,
        &list.last_sync_status,
        list.last_error.as_deref(),
        i32::try_from(total_entries).unwrap_or(i32::MAX),
        i32::try_from(matched_entries).unwrap_or(i32::MAX),
        None,
    )
    .await?;
    state.invalidate_media_read_cache().await;

    Ok(SyncExternalListOutcome {
        total_entries,
        matched_entries,
        synced_collection_items,
    })
}

pub async fn sync_external_list(
    state: &AppState,
    list_id: i64,
) -> AppResult<SyncExternalListOutcome> {
    sync_external_list_cancelable(state, list_id, None)
        .await
        .map(|opt| {
            opt.unwrap_or(SyncExternalListOutcome {
                total_entries: 0,
                matched_entries: 0,
                synced_collection_items: None,
            })
        })
}

async fn sync_external_list_cancelable(
    state: &AppState,
    list_id: i64,
    cancel_rx: Option<&watch::Receiver<bool>>,
) -> AppResult<Option<SyncExternalListOutcome>> {
    let lock = sync_lock_for_list(list_id);
    let _guard = lock.lock().await;
    if is_cancelled(cancel_rx) {
        return Ok(None);
    }

    let list = external_lists::get_by_id(&state.db, list_id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("外部榜单 {list_id} 不存在")))?;
    let snap = load_runtime_sync_snapshot(state).await;

    match sync_external_list_inner(state, &list, &snap, cancel_rx).await {
        Ok(outcome) => Ok(Some(outcome)),
        Err(SyncStepError::Cancelled) => Ok(None),
        Err(SyncStepError::Failed(err)) => {
            let mut secrets: Vec<&str> = Vec::new();
            if let Some(key) = snap.tmdb_api_key.as_deref() {
                secrets.push(key);
            }
            if let Some(proxy) = snap.http_proxy.as_deref() {
                secrets.push(proxy);
            }
            let redacted = redact_error_secrets(&err.to_string(), &secrets);
            let err_msg = truncate_error_message(&redacted, MAX_ERROR_MESSAGE_CHARS);
            if let Err(status_err) = external_lists::update_sync_status(
                &state.db,
                list.id,
                "error",
                Some(&err_msg),
                list.total_entries,
                list.matched_entries,
                None,
            )
            .await
            {
                warn!(
                    list_id = list.id,
                    %status_err,
                    "Failed to record external list sync error status"
                );
            }
            Err(err)
        }
    }
}

pub async fn sync_due_external_lists(state: &AppState) -> AppResult<(usize, usize)> {
    sync_due_external_lists_cancelable(state, None).await
}

pub async fn sync_due_external_lists_cancelable(
    state: &AppState,
    cancel_rx: Option<&watch::Receiver<bool>>,
) -> AppResult<(usize, usize)> {
    let due_lists = external_lists::list_due_for_refresh(&state.db, Utc::now()).await?;
    let mut succeeded = 0usize;
    let mut failed = 0usize;

    for list in due_lists {
        if is_cancelled(cancel_rx) {
            info!(
                succeeded,
                failed, "Cancelled scheduled external list sync between lists"
            );
            break;
        }
        match sync_external_list_cancelable(state, list.id, cancel_rx).await {
            Ok(Some(outcome)) => {
                succeeded += 1;
                info!(
                    list_id = list.id,
                    name = %list.name,
                    total = outcome.total_entries,
                    matched = outcome.matched_entries,
                    "Synced due external list"
                );
            }
            Ok(None) => {
                info!(
                    list_id = list.id,
                    name = %list.name,
                    "Cancelled scheduled external list sync"
                );
                break;
            }
            Err(error) => {
                failed += 1;
                warn!(
                    list_id = list.id,
                    name = %list.name,
                    %error,
                    "Failed to sync due external list"
                );
            }
        }
    }

    Ok((succeeded, failed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn builtin_presets_are_valid_and_normalized() {
        let presets = builtin_presets();
        assert_eq!(presets.len(), 3);
        let ids: Vec<&str> = presets.iter().map(|p| p.id).collect();
        assert_eq!(ids, vec!["imdb_top_250", "mcu_movies", "dc_movies"]);
        for preset in presets {
            assert_eq!(preset.provider, "mdblist");
            assert_eq!(preset.collection_type, "movies");
            assert!(preset.show_missing_items);
            assert_eq!(
                normalize_mdblist_url(preset.source_url).unwrap(),
                preset.source_url
            );
        }
    }

    #[test]
    fn normalize_mdblist_url_handles_shortcuts_mdblist_paths_and_rejects_invalid() {
        assert_eq!(
            normalize_mdblist_url("seannaber/imdb-top-250").unwrap(),
            "https://mdblist.com/lists/seannaber/imdb-top-250/json"
        );
        assert_eq!(
            normalize_mdblist_url("https://mdblist.com/lists/seannaber/mcu").unwrap(),
            "https://mdblist.com/lists/seannaber/mcu/json"
        );
        assert_eq!(
            normalize_mdblist_url("https://www.mdblist.com/lists/seannaber/dc/").unwrap(),
            "https://www.mdblist.com/lists/seannaber/dc/json"
        );
        assert_eq!(
            normalize_mdblist_url("https://mdblist.com/lists/seannaber/dc/json/").unwrap(),
            "https://mdblist.com/lists/seannaber/dc/json"
        );
        assert_eq!(
            normalize_mdblist_url("https://lists.example.com/custom-list.json").unwrap(),
            "https://lists.example.com/custom-list.json"
        );

        assert!(normalize_mdblist_url("").is_err());
        assert!(normalize_mdblist_url("   ").is_err());
        assert!(normalize_mdblist_url("ftp://mdblist.com/lists/a/b/json").is_err());
        assert!(normalize_mdblist_url("https://user:pass@mdblist.com/lists/a/b/json").is_err());
        assert!(normalize_mdblist_url("https://mdblist.com/").is_err());
        assert!(normalize_mdblist_url("just-one-segment").is_err());
        // SSRF literal private / loopback / metadata / local hostnames rejected
        assert!(normalize_mdblist_url("http://127.0.0.1:9999/mock-list.json").is_err());
        assert!(normalize_mdblist_url("http://10.0.0.1/secret.json").is_err());
        assert!(normalize_mdblist_url("http://172.16.0.1/secret.json").is_err());
        assert!(normalize_mdblist_url("http://192.168.1.1/secret.json").is_err());
        assert!(normalize_mdblist_url("http://169.254.169.254/latest/meta-data/").is_err());
        assert!(normalize_mdblist_url("http://0.0.0.0/list.json").is_err());
        assert!(normalize_mdblist_url("http://[::1]:8080/list.json").is_err());
        assert!(normalize_mdblist_url("http://[fc00::1]/list.json").is_err());
        assert!(normalize_mdblist_url("http://[fe80::1]/list.json").is_err());
        assert!(normalize_mdblist_url("http://localhost:8096/list.json").is_err());
        assert!(normalize_mdblist_url("http://metadata.internal/list.json").is_err());
        assert!(normalize_mdblist_url("http://nas.local/list.json").is_err());
    }

    #[test]
    fn normalize_tmdb_list_id_handles_numeric_and_urls_and_rejects_invalid() {
        assert_eq!(normalize_tmdb_list_id("8268023").unwrap(), "8268023");
        assert_eq!(normalize_tmdb_list_id("  42 ").unwrap(), "42");
        assert_eq!(
            normalize_tmdb_list_id("https://www.themoviedb.org/list/8268023").unwrap(),
            "8268023"
        );
        assert_eq!(
            normalize_tmdb_list_id(
                "https://www.themoviedb.org/list/8268023-best-sci-fi?language=zh-CN"
            )
            .unwrap(),
            "8268023"
        );
        assert_eq!(
            normalize_tmdb_list_id("/list/1234-top-picks").unwrap(),
            "1234"
        );

        assert!(normalize_tmdb_list_id("").is_err());
        assert!(normalize_tmdb_list_id("0").is_err());
        assert!(normalize_tmdb_list_id("abc").is_err());
        assert!(normalize_tmdb_list_id("123abc").is_err());
        assert!(normalize_tmdb_list_id("https://www.themoviedb.org/movie/278").is_err());
        assert!(normalize_tmdb_list_id("https://www.themoviedb.org/list/not-numeric").is_err());
        assert!(normalize_tmdb_list_id("https://evil.example.com/list/8268023").is_err());
    }

    #[test]
    fn parse_mdblist_json_filters_dedups_scores_and_caps() {
        let payload = json!([
            {
                "id": 278,
                "title": "The Shawshank Redemption",
                "imdb_id": "TT0111161",
                "mediatype": "movie",
                "release_year": 1994,
                "score": 93,
                "poster_path": "/shawshank.jpg",
                "genres": ["Drama", "Crime"]
            },
            {
                "tmdb_id": "278",
                "title": "Duplicate By TMDB",
                "mediatype": "movie",
                "release_year": 1994
            },
            {
                "id": 1396,
                "title": "Breaking Bad",
                "imdb_id": "tt0903747",
                "mediatype": "show",
                "year": 2008,
                "score_average": 9.5,
                "backdrop_url": "https://cdn.example/bb.jpg"
            },
            {
                "title": "Duplicate By IMDb",
                "imdb_id": "tt0903747",
                "mediatype": "tv",
                "year": 2008
            },
            {
                "id": 155,
                "title": "The Dark Knight",
                "mediatype": "movie",
                "release_year": 2008,
                "rating": 9.0
            }
        ])
        .to_string();

        let mixed = parse_mdblist_json(&payload, "mixed", None).unwrap();
        assert_eq!(mixed.len(), 3);
        assert_eq!(mixed[0].position, 1);
        assert_eq!(mixed[0].media_type, "Movie");
        assert_eq!(mixed[0].tmdb_id.as_deref(), Some("278"));
        assert_eq!(mixed[0].imdb_id.as_deref(), Some("tt0111161"));
        assert_eq!(mixed[0].community_rating, Some(9.3));
        assert_eq!(
            mixed[0].poster_url.as_deref(),
            Some("https://image.tmdb.org/t/p/w500/shawshank.jpg")
        );
        assert_eq!(mixed[0].genres, json!(["Drama", "Crime"]));

        assert_eq!(mixed[1].position, 2);
        assert_eq!(mixed[1].media_type, "Series");
        assert_eq!(mixed[1].community_rating, Some(9.5));
        assert_eq!(
            mixed[1].backdrop_url.as_deref(),
            Some("https://cdn.example/bb.jpg")
        );

        assert_eq!(mixed[2].position, 3);
        assert_eq!(mixed[2].title, "The Dark Knight");
        assert_eq!(mixed[2].community_rating, Some(9.0));

        let movies_only = parse_mdblist_json(&payload, "movies", Some(1)).unwrap();
        assert_eq!(movies_only.len(), 1);
        assert_eq!(movies_only[0].title, "The Shawshank Redemption");

        let tv_only = parse_mdblist_json(&payload, "tvshows", None).unwrap();
        assert_eq!(tv_only.len(), 1);
        assert_eq!(tv_only[0].title, "Breaking Bad");
    }

    #[test]
    fn parse_mdblist_json_accepts_wrapped_objects_and_reports_errors() {
        let wrapped = json!({
            "items": [
                {"id": 603, "title": "The Matrix", "mediatype": "movie", "release_year": 1999}
            ]
        })
        .to_string();
        let items = parse_mdblist_json(&wrapped, "movies", None).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].tmdb_id.as_deref(), Some("603"));

        let err_json = json!({"error": "List not found"}).to_string();
        assert!(
            parse_mdblist_json(&err_json, "mixed", None)
                .unwrap_err()
                .contains("List not found")
        );
        assert!(parse_mdblist_json("not-json", "mixed", None).is_err());
    }

    #[test]
    fn parse_tmdb_list_page_parses_movies_tv_images_and_pagination() {
        let payload = json!({
            "id": "8268023",
            "item_count": 45,
            "total_pages": 3,
            "items": [
                {
                    "id": 278,
                    "media_type": "movie",
                    "title": "肖申克的救赎",
                    "original_title": "The Shawshank Redemption",
                    "overview": "希望让人自由。",
                    "release_date": "1994-09-23",
                    "vote_average": 8.7,
                    "poster_path": "/p278.jpg",
                    "backdrop_path": "/b278.jpg",
                    "genre_ids": [18, 80]
                },
                {
                    "id": 1396,
                    "media_type": "tv",
                    "name": "绝命毒师",
                    "original_name": "Breaking Bad",
                    "first_air_date": "2008-01-20",
                    "vote_average": 8.9,
                    "poster_path": "/p1396.jpg"
                }
            ]
        })
        .to_string();

        let (items, total_pages) = parse_tmdb_list_page(&payload, "mixed").unwrap();
        assert_eq!(total_pages, 3);
        assert_eq!(items.len(), 2);

        assert_eq!(items[0].position, 1);
        assert_eq!(items[0].media_type, "Movie");
        assert_eq!(items[0].title, "肖申克的救赎");
        assert_eq!(
            items[0].original_title.as_deref(),
            Some("The Shawshank Redemption")
        );
        assert_eq!(items[0].production_year, Some(1994));
        assert_eq!(items[0].tmdb_id.as_deref(), Some("278"));
        assert_eq!(
            items[0].poster_url.as_deref(),
            Some("https://image.tmdb.org/t/p/w500/p278.jpg")
        );
        assert_eq!(
            items[0].backdrop_url.as_deref(),
            Some("https://image.tmdb.org/t/p/w1280/b278.jpg")
        );
        assert_eq!(items[0].genres, json!(["剧情", "犯罪"]));

        assert_eq!(items[1].position, 2);
        assert_eq!(items[1].media_type, "Series");
        assert_eq!(items[1].title, "绝命毒师");
        assert_eq!(items[1].production_year, Some(2008));

        // Legacy v3 list returning all items without total_pages resolves to 1 page.
        let single_page = json!({
            "item_count": 1,
            "items": [
                {"id": 603, "media_type": "movie", "title": "黑客帝国", "release_date": "1999-03-31"}
            ]
        })
        .to_string();
        let (single_items, pages) = parse_tmdb_list_page(&single_page, "movies").unwrap();
        assert_eq!(pages, 1);
        assert_eq!(single_items.len(), 1);
    }

    #[test]
    fn tmdb_api_base_always_defaults_to_official_host_and_pins_auth_host() {
        assert_eq!(resolve_tmdb_api_base(None), DEFAULT_TMDB_API_BASE);
        assert_eq!(resolve_tmdb_api_base(Some("   ")), DEFAULT_TMDB_API_BASE);
        assert_eq!(
            build_tmdb_endpoint(DEFAULT_TMDB_API_BASE, "list/8268023"),
            "https://api.themoviedb.org/3/list/8268023"
        );
        assert!(is_official_tmdb_api_host(
            &reqwest::Url::parse("https://api.themoviedb.org/3/list/1").unwrap()
        ));
        assert!(!is_official_tmdb_api_host(
            &reqwest::Url::parse("https://evil.example.com/3/list/1").unwrap()
        ));
        assert!(!is_official_tmdb_api_host(
            &reqwest::Url::parse("https://api.themoviedb.org.evil.com/3/list/1").unwrap()
        ));
    }

    #[tokio::test]
    async fn validate_outbound_url_blocks_ssrf_targets_and_allows_public_hosts() {
        for blocked in [
            "http://127.0.0.1:8080/list.json",
            "http://10.1.2.3/list.json",
            "http://172.16.5.4/list.json",
            "http://192.168.0.10/list.json",
            "http://169.254.169.254/latest/meta-data/",
            "http://0.0.0.0/list.json",
            "http://[::1]/list.json",
            "http://[fd12:3456:789a::1]/list.json",
            "http://[fe80::1]/list.json",
            "http://[::ffff:127.0.0.1]/list.json",
            "http://[::ffff:169.254.169.254]/latest/meta-data/",
            "http://localhost/list.json",
            "http://sub.localhost/list.json",
            "http://service.internal/list.json",
            "http://printer.local/list.json",
            "file:///etc/passwd",
            "https://user:pass@mdblist.com/lists/a/b/json",
        ] {
            let url = reqwest::Url::parse(blocked).unwrap();
            assert!(
                validate_outbound_url(&url, false).await.is_err(),
                "expected SSRF rejection without proxy for {blocked}"
            );
            assert!(
                validate_outbound_url(&url, true).await.is_err(),
                "expected SSRF rejection even with proxy for {blocked}"
            );
        }
        let public_ip = reqwest::Url::parse("https://1.1.1.1/list.json").unwrap();
        assert!(validate_outbound_url(&public_ip, false).await.is_ok());
    }

    #[test]
    fn redact_error_secrets_strips_api_keys_and_tokens() {
        let secret = "tmdb_secret_key_abc123";
        let raw = format!(
            "error sending request for url (https://api.themoviedb.org/3/list/1?language=zh-CN&api_key={secret}&page=1)"
        );
        let redacted = redact_error_secrets(&raw, &[secret]);
        assert!(!redacted.contains(secret));
        assert!(redacted.contains("api_key=[REDACTED]"));

        let fallback =
            redact_error_secrets("upstream failed at ?API_KEY=leaked_value&other=1", &[]);
        assert!(!fallback.contains("leaked_value"));
        assert!(fallback.contains("API_KEY=[REDACTED]"));
    }

    #[tokio::test]
    async fn send_ssrf_safe_get_rejects_non_tmdb_host_before_sending_auth() {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let official_base = reqwest::Url::parse(DEFAULT_TMDB_API_BASE).unwrap();
        let err = send_ssrf_safe_get(
            &client,
            "https://1.1.1.1/3/list/8268023",
            &[("language", "zh-CN")],
            false,
            Some("never_leak_this_key"),
            Some(&official_base),
            "TMDB 榜单",
        )
        .await
        .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("api.themoviedb.org"),
            "unexpected error: {msg}"
        );
        assert!(!msg.contains("never_leak_this_key"));
    }

    #[tokio::test]
    async fn send_ssrf_safe_get_allows_validated_tmdb_base_override_and_blocks_cross_origin_redirect()
     {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        // 1. SSRF private/loopback overrides are rejected by resolve_pinned_tmdb_base_url.
        for bad_override in [
            "http://127.0.0.1:8080/3",
            "http://169.254.169.254/latest",
            "http://localhost:8096",
        ] {
            assert!(
                resolve_pinned_tmdb_base_url(Some(bad_override), false)
                    .await
                    .is_err(),
                "expected SSRF rejection for override {bad_override}"
            );
        }

        // 2. Valid custom TMDB mirror succeeds (including same-origin redirect) via HTTP proxy,
        //    while cross-origin redirect is blocked BEFORE sending hop 2 (never leaking api_key).
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = listener.local_addr().unwrap();
        let client = reqwest::Client::builder()
            .proxy(reqwest::Proxy::all(format!("http://{proxy_addr}")).unwrap())
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();

        let mirror_override = "http://tmdb-mirror.example.com:8088";
        let pinned = resolve_pinned_tmdb_base_url(Some(mirror_override), true)
            .await
            .expect("public mirror domain must validate");
        let endpoint = build_tmdb_endpoint(mirror_override, "list/42");

        let server = tokio::spawn(async move {
            let mut seen_requests = Vec::new();
            let responses = [
                // Hop 1: same-origin redirect
                (
                    302_u16,
                    Some("http://tmdb-mirror.example.com:8088/v3/list/42?language=zh-CN"),
                    "",
                ),
                // Hop 2: 200 OK
                (200_u16, None, r#"{"items":[]}"#),
                // Second call Hop 1: malicious cross-origin redirect that must be blocked
                (302_u16, Some("http://evil.example.org/collect"), ""),
            ];
            for (status, location, body) in responses {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut reader = BufReader::new(&mut stream);
                let mut headers = String::new();
                while !headers.ends_with("\r\n\r\n") {
                    if reader.read_line(&mut headers).await.unwrap() == 0 {
                        break;
                    }
                }
                let first_line = headers.lines().next().unwrap_or_default().to_owned();
                seen_requests.push(first_line);
                let loc_header = location
                    .map(|loc| format!("Location: {loc}\r\n"))
                    .unwrap_or_default();
                let resp = format!(
                    "HTTP/1.1 {status} Reply\r\n{loc_header}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(resp.as_bytes()).await.unwrap();
            }
            seen_requests
        });

        let ok_resp = send_ssrf_safe_get(
            &client,
            &endpoint,
            &[("language", "zh-CN")],
            true,
            Some("mirror_secret_key"),
            Some(&pinned),
            "TMDB 榜单",
        )
        .await
        .expect("custom TMDB mirror with same-origin redirect must succeed");
        assert_eq!(ok_resp.status().as_u16(), 200);

        let cross_origin_err = send_ssrf_safe_get(
            &client,
            &endpoint,
            &[("language", "zh-CN")],
            true,
            Some("mirror_secret_key"),
            Some(&pinned),
            "TMDB 榜单",
        )
        .await
        .expect_err("cross-origin redirect from custom TMDB mirror must be rejected");
        let err_text = cross_origin_err.to_string();
        assert!(err_text.contains("tmdb-mirror.example.com"), "{err_text}");
        assert!(!err_text.contains("mirror_secret_key"));

        let seen = server.await.unwrap();
        assert_eq!(seen.len(), 3);
        assert!(
            seen.iter().all(|line| !line.contains("evil.example.org")),
            "cross-origin redirect target must never be contacted: {seen:?}"
        );
    }

    #[test]
    fn capped_eligible_items_truncate_backing_collection_to_top_max_items_window() {
        let now = Utc::now();
        let make_item = |id: i64, pos: i32| ExternalListItemRow {
            id,
            list_id: 1,
            position: pos,
            media_type: "Movie".to_owned(),
            title: format!("Movie {pos}"),
            original_title: None,
            production_year: Some(2024),
            overview: None,
            community_rating: None,
            tmdb_id: Some(pos.to_string()),
            imdb_id: None,
            poster_url: None,
            backdrop_url: None,
            genres: json!([]),
            updated_at: now,
        };
        let persisted = vec![
            make_item(10, 1),
            make_item(20, 2),
            make_item(30, 3),
            make_item(40, 4),
        ];
        // Item 2 is missing locally; items 1, 3, and 4 exist locally.
        let matched = HashMap::from([(10_i64, 1001_i64), (30, 1003), (40, 1004)]);
        let list = ExternalListRow {
            id: 1,
            name: "Top Movies".to_owned(),
            provider: "tmdb_list".to_owned(),
            source_url: String::new(),
            source_list_id: "1".to_owned(),
            output_mode: "collection".to_owned(),
            target_library_id: None,
            target_collection_id: Some(99),
            show_missing_items: false,
            collection_type: "movies".to_owned(),
            source_library_ids: vec![],
            pinned_item_ids: vec![],
            max_items: Some(2),
            auto_refresh_hours: 24,
            enabled: true,
            last_synced_at: None,
            last_sync_status: "ok".to_owned(),
            last_error: None,
            total_entries: 4,
            matched_entries: 3,
            created_at: now,
            updated_at: now,
        };

        let cap = resolve_max_items(list.max_items);
        let eligible: Vec<ExternalListItemRow> = persisted
            .into_iter()
            .filter(|item| matches_collection_type(&item.media_type, &list.collection_type))
            .take(cap)
            .collect();
        let ordered = ordered_collection_version_ids(&list, &eligible, &matched);
        // Lowering max_items to 2 must only include local matches from the top-2 window ([1001]),
        // never backfilling from rank 3 or 4 ([1003, 1004]).
        assert_eq!(ordered, vec![1001]);
    }
}
