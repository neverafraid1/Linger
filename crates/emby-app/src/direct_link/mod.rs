//! External direct-link resolution for verified playback and download requests.

mod cache;
mod client;
mod config;

use reqwest::header::{HeaderMap, HeaderValue};
use std::collections::HashMap;
use std::fmt;
use std::net::IpAddr;
use std::sync::Arc;

pub use client::DirectLinkService;
pub use config::{DIRECT_LINK_SETTING_KEY, DirectLinkConfig};

pub const CONFIG_UNAVAILABLE: &str =
    "Direct-link configuration is unavailable; check server settings";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirectLinkLoadFailure {
    DatabaseUnavailable,
    MalformedJson,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DirectLinkRequestType {
    Stream,
    Download,
    Test,
}

impl DirectLinkRequestType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stream => "stream",
            Self::Download => "download",
            Self::Test => "test",
        }
    }
}

/// The effective playback path can differ from the stored path of a STRM item.
#[derive(Clone)]
pub struct DirectLinkContext {
    pub request_type: DirectLinkRequestType,
    pub item_id: Option<i64>,
    pub item_name: Option<String>,
    pub library_id: Option<i64>,
    pub user_id: uuid::Uuid,
    pub username: String,
    pub path: String,
    pub raw_path: Option<String>,
    pub size: Option<i64>,
    pub container: Option<String>,
    pub etag: Option<String>,
    pub client_ip: Option<IpAddr>,
    pub is_lan: bool,
    pub user_agent: Option<String>,
    pub device_id: String,
    pub play_session_id: Option<String>,
    pub range: Option<String>,
}

#[derive(Clone, PartialEq, Eq)]
pub struct ResolvedDirectLink {
    location: HeaderValue,
    headers: HeaderMap,
}

impl ResolvedDirectLink {
    pub fn new(url: &str, headers: &HashMap<String, String>) -> Result<Self, String> {
        let parsed = config::http_url(url).map_err(|_| "Invalid redirect URL")?;
        Self::from_url(url, &parsed, headers)
    }

    fn from_url(
        url: &str,
        parsed: &reqwest::Url,
        headers: &HashMap<String, String>,
    ) -> Result<Self, String> {
        let encoded = if url.is_ascii() { url } else { parsed.as_str() };
        if encoded.len() > 8192 || url.len() > 8192 {
            return Err("Redirect URL exceeds 8192 bytes".into());
        }
        let mut location = HeaderValue::from_str(encoded).map_err(|_| "Invalid redirect URL")?;
        location.set_sensitive(true);
        Ok(Self {
            location,
            headers: config::checked_headers(headers, true)?,
        })
    }

    pub fn into_headers(self) -> (HeaderValue, HeaderMap) {
        (self.location, self.headers)
    }
}

impl fmt::Debug for ResolvedDirectLink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResolvedDirectLink").finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DirectLinkResolution {
    Disabled,
    Skipped,
    Redirect(ResolvedDirectLink),
    Fallback,
    Rejected { status: u16, message: String },
}

struct Redirect {
    link: ResolvedDirectLink,
    target_host: String,
    ttl_seconds: u64,
}

// None is an explicit fallback. Only validated redirects may enter the LRU.
type ResolverResult = Result<Option<Arc<Redirect>>, String>;
