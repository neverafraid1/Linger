use base64::Engine;
use emby_core::error::{AppError, AppResult};
use flate2::read::GzDecoder;
use futures_util::StreamExt;
use quick_xml::Reader;
use quick_xml::events::Event;
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderValue, USER_AGENT};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::Read;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

const OPENSUBTITLES_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const OPENSUBTITLES_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

fn shared_opensubtitles_http_client(proxy: Option<&str>) -> AppResult<reqwest::Client> {
    static CLIENTS: OnceLock<Mutex<HashMap<Option<String>, reqwest::Client>>> = OnceLock::new();
    let cache_key = proxy
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let clients = CLIENTS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = clients
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(client) = guard.get(&cache_key) {
        return Ok(client.clone());
    }
    let mut builder = reqwest::Client::builder()
        .connect_timeout(OPENSUBTITLES_CONNECT_TIMEOUT)
        .timeout(OPENSUBTITLES_REQUEST_TIMEOUT);
    if let Some(proxy_url) = cache_key.as_deref() {
        builder = builder.proxy(reqwest::Proxy::all(proxy_url).map_err(|e| {
            AppError::ValidationError(format!("OpenSubtitles HTTP 代理地址无效: {e}"))
        })?);
    }
    let client = builder.build().map_err(|e| {
        AppError::InternalError(format!("Cannot create OpenSubtitles HTTP client: {e}"))
    })?;
    if guard.len() >= 8 {
        guard.clear();
    }
    guard.insert(cache_key, client.clone());
    Ok(client)
}

const API_BASE: &str = "https://api.opensubtitles.com/api/v1";
const XMLRPC_API: &str = "https://api.opensubtitles.org/xml-rpc";
const MAX_XMLRPC_SUBTITLE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_PROVIDER_RESPONSE_BYTES: usize = 32 * 1024 * 1024;
const MAX_ERROR_RESPONSE_BYTES: usize = 64 * 1024;

fn opensubtitles_error(message: impl Into<String>) -> AppError {
    AppError::BadGateway(message.into())
}

pub(crate) fn classify_opensubtitles_http_status(
    operation: &str,
    status: reqwest::StatusCode,
) -> AppError {
    if matches!(
        status,
        reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN
    ) {
        return AppError::ValidationError(format!(
            "OpenSubtitles {operation} 认证失败（HTTP {}），请检查 API Key 或账号密码",
            status.as_u16()
        ));
    }
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        return AppError::ServiceUnavailable(
            "OpenSubtitles 触发限流（HTTP 429），请稍后重试".into(),
        );
    }
    AppError::BadGateway(format!(
        "OpenSubtitles {operation} 返回异常状态（HTTP {status}）"
    ))
}

fn classify_opensubtitles_request_error(operation: &str, error: reqwest::Error) -> AppError {
    let is_timeout = error.is_timeout();
    tracing::warn!(
        operation,
        error = %error.without_url(),
        "OpenSubtitles request failed"
    );
    if is_timeout {
        AppError::GatewayTimeout(format!(
            "请求 OpenSubtitles {operation} 超时，请检查网络或代理设置"
        ))
    } else {
        AppError::BadGateway(format!(
            "连接 OpenSubtitles {operation} 失败，请检查网络或代理设置"
        ))
    }
}

fn opensubtitles_user_agent() -> String {
    format!("Linlang {}", emby_core::linlang_version())
}

async fn response_bytes_limited(
    response: reqwest::Response,
    limit: usize,
) -> AppResult<bytes::Bytes> {
    if response
        .content_length()
        .is_some_and(|length| length > limit as u64)
    {
        return Err(opensubtitles_error(format!(
            "OpenSubtitles response exceeds the {limit}-byte limit"
        )));
    }
    let mut body = bytes::BytesMut::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk =
            chunk.map_err(|error| classify_opensubtitles_request_error("response read", error))?;
        if body.len().saturating_add(chunk.len()) > limit {
            return Err(opensubtitles_error(format!(
                "OpenSubtitles response exceeds the {limit}-byte limit"
            )));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body.freeze())
}

async fn response_text_limited(response: reqwest::Response, limit: usize) -> AppResult<String> {
    let body = response_bytes_limited(response, limit).await?;
    Ok(String::from_utf8_lossy(&body).into_owned())
}

#[derive(Debug, Clone)]
pub struct OpenSubtitlesConfig {
    pub api_key: String,
    pub username: Option<String>,
    pub password: Option<String>,
    pub http_proxy: Option<String>,
}

#[derive(Debug, Clone)]
pub struct OpenSubtitlesSearch {
    pub query: Option<String>,
    pub languages: Option<String>,
    pub imdb_id: Option<String>,
    pub tmdb_id: Option<String>,
    pub season_number: Option<i32>,
    pub episode_number: Option<i32>,
}

#[derive(Debug, Clone)]
pub struct DownloadedSubtitle {
    pub data: bytes::Bytes,
    pub file_name: String,
    pub format: String,
}

pub struct OpenSubtitlesClient {
    http: reqwest::Client,
    config: OpenSubtitlesConfig,
}

#[derive(Debug, Deserialize)]
struct LoginResponse {
    token: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SearchResponse {
    data: Vec<SubtitleData>,
}

#[derive(Debug, Deserialize)]
struct SubtitleData {
    id: String,
    attributes: SubtitleAttributes,
}

#[derive(Debug, Deserialize)]
struct SubtitleAttributes {
    #[serde(default)]
    language: Option<String>,
    #[serde(default)]
    download_count: Option<i64>,
    #[serde(default)]
    hearing_impaired: Option<bool>,
    #[serde(default)]
    hd: Option<bool>,
    #[serde(default)]
    fps: Option<f64>,
    #[serde(default)]
    ratings: Option<f64>,
    #[serde(default)]
    release: Option<String>,
    #[serde(default)]
    uploader: Option<Value>,
    #[serde(default)]
    files: Vec<SubtitleFile>,
}

#[derive(Debug, Deserialize)]
struct SubtitleFile {
    file_id: i64,
    #[serde(default)]
    file_name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct DownloadResponse {
    link: String,
    #[serde(default)]
    file_name: Option<String>,
}

impl OpenSubtitlesClient {
    pub fn new(config: OpenSubtitlesConfig) -> AppResult<Self> {
        let http = shared_opensubtitles_http_client(config.http_proxy.as_deref())?;
        Ok(Self { http, config })
    }

    pub async fn search(&self, search: OpenSubtitlesSearch) -> AppResult<Vec<Value>> {
        if self.config.api_key.is_empty() {
            return self.search_xmlrpc(search).await;
        }

        let mut req = self
            .http
            .get(format!("{API_BASE}/subtitles"))
            .headers(self.base_headers(None)?);

        let mut params: Vec<(&str, String)> = Vec::new();
        if let Some(v) = search.episode_number {
            params.push(("episode_number", v.to_string()));
        }
        if let Some(v) = search.imdb_id.filter(|v| !v.is_empty()) {
            params.push(("imdb_id", normalize_imdb_id(&v)));
        }
        if let Some(v) = search.languages.filter(|v| !v.is_empty()) {
            params.push(("languages", v));
        }
        if let Some(v) = search.query.filter(|v| !v.is_empty()) {
            params.push(("query", v));
        }
        if let Some(v) = search.season_number {
            params.push(("season_number", v.to_string()));
        }
        if let Some(v) = search.tmdb_id.filter(|v| !v.is_empty()) {
            params.push(("tmdb_id", v));
        }
        req = req.query(&params);

        let resp = req
            .send()
            .await
            .map_err(|e| classify_opensubtitles_request_error("search", e))?;
        if !resp.status().is_success() {
            let status = resp.status();
            let text = response_text_limited(resp, MAX_ERROR_RESPONSE_BYTES)
                .await
                .unwrap_or_else(|_| "<response body omitted>".into());
            tracing::warn!(%status, body = %text, "OpenSubtitles search returned error");
            return Err(classify_opensubtitles_http_status("search", status));
        }

        let bytes = response_bytes_limited(resp, MAX_PROVIDER_RESPONSE_BYTES).await?;
        let parsed: SearchResponse = serde_json::from_slice(&bytes).map_err(|e| {
            opensubtitles_error(format!("OpenSubtitles search response invalid: {e}"))
        })?;

        Ok(parsed
            .data
            .into_iter()
            .flat_map(remote_subtitle_infos)
            .collect())
    }

    pub async fn download(&self, subtitle_id: &str) -> AppResult<DownloadedSubtitle> {
        if self.config.api_key.is_empty() {
            return self.download_xmlrpc(subtitle_id).await;
        }

        let file_id: i64 = subtitle_id
            .strip_prefix("opensubtitles:")
            .unwrap_or(subtitle_id)
            .parse()
            .map_err(|_| AppError::ValidationError("Invalid OpenSubtitles subtitle id".into()))?;

        let token = self.login_token().await?;
        let resp = self
            .http
            .post(format!("{API_BASE}/download"))
            .headers(self.base_headers(token.as_deref())?)
            .json(&json!({ "file_id": file_id }))
            .send()
            .await
            .map_err(|e| classify_opensubtitles_request_error("download", e))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let text = response_text_limited(resp, MAX_ERROR_RESPONSE_BYTES)
                .await
                .unwrap_or_else(|_| "<response body omitted>".into());
            tracing::warn!(%status, body = %text, "OpenSubtitles download returned error");
            return Err(classify_opensubtitles_http_status("download", status));
        }

        let bytes = response_bytes_limited(resp, MAX_PROVIDER_RESPONSE_BYTES).await?;
        let dl: DownloadResponse = serde_json::from_slice(&bytes).map_err(|e| {
            opensubtitles_error(format!("OpenSubtitles download response invalid: {e}"))
        })?;
        let response = self
            .http
            .get(&dl.link)
            .send()
            .await
            .map_err(|e| classify_opensubtitles_request_error("subtitle file fetch", e))?;
        if !response.status().is_success() {
            return Err(classify_opensubtitles_http_status(
                "subtitle file fetch",
                response.status(),
            ));
        }
        let data = response_bytes_limited(response, MAX_PROVIDER_RESPONSE_BYTES).await?;

        let file_name = dl
            .file_name
            .unwrap_or_else(|| format!("opensubtitles-{file_id}.srt"));
        let format = file_name.rsplit('.').next().unwrap_or("srt").to_lowercase();
        Ok(DownloadedSubtitle {
            data,
            file_name,
            format,
        })
    }

    async fn xmlrpc_login(&self) -> AppResult<String> {
        let Some(username) = self.config.username.as_deref().filter(|v| !v.is_empty()) else {
            return Err(AppError::ValidationError(
                "OpenSubtitles username is not configured".into(),
            ));
        };
        let Some(password) = self.config.password.as_deref().filter(|v| !v.is_empty()) else {
            return Err(AppError::ValidationError(
                "OpenSubtitles password is not configured".into(),
            ));
        };

        let login_body = xmlrpc_call(
            "LogIn",
            &[
                username.to_string(),
                password.to_string(),
                "eng".to_string(),
                opensubtitles_user_agent(),
            ],
        );
        let login_resp = self
            .http
            .post(XMLRPC_API)
            .header(reqwest::header::CONTENT_TYPE, "text/xml")
            .body(login_body)
            .send()
            .await
            .map_err(|e| classify_opensubtitles_request_error("XML-RPC login", e))?;
        let login_text = response_text_limited(login_resp, MAX_PROVIDER_RESPONSE_BYTES).await?;
        let login_values = parse_xmlrpc_fields(login_text, &["token", "status"]).await?;
        let status = login_values.get("status").cloned().unwrap_or_default();
        if status.starts_with("401") || status.starts_with("403") {
            return Err(AppError::ValidationError(format!(
                "OpenSubtitles XML-RPC 登录认证失败（{status}），请检查账号密码"
            )));
        }
        let token = login_values.get("token").cloned().ok_or_else(|| {
            opensubtitles_error(format!(
                "OpenSubtitles XML-RPC login response invalid: {}",
                if status.is_empty() {
                    "missing token"
                } else {
                    &status
                }
            ))
        })?;
        if !status.starts_with("200") {
            return Err(opensubtitles_error(format!(
                "OpenSubtitles XML-RPC login returned {status}"
            )));
        }
        Ok(token)
    }

    async fn download_xmlrpc(&self, subtitle_id: &str) -> AppResult<DownloadedSubtitle> {
        let file_id = subtitle_id
            .strip_prefix("opensubtitles-xmlrpc:")
            .unwrap_or(subtitle_id);
        let token = self.xmlrpc_login().await?;

        let download_body = xmlrpc_download_call(&token, file_id);
        let download_resp = self
            .http
            .post(XMLRPC_API)
            .header(reqwest::header::CONTENT_TYPE, "text/xml")
            .body(download_body)
            .send()
            .await
            .map_err(|e| classify_opensubtitles_request_error("XML-RPC download", e))?;
        let download_text =
            response_text_limited(download_resp, MAX_PROVIDER_RESPONSE_BYTES).await?;
        let download_values = parse_xmlrpc_fields(download_text, &["status", "data"]).await?;
        let status = download_values.get("status").cloned().unwrap_or_default();
        if !status.starts_with("200") {
            return Err(opensubtitles_error(format!(
                "OpenSubtitles XML-RPC download returned {status}"
            )));
        }
        let encoded = download_values.get("data").cloned().ok_or_else(|| {
            opensubtitles_error("OpenSubtitles XML-RPC download response missing subtitle data")
        })?;
        let decoded = decode_xmlrpc_subtitle(encoded).await?;
        let file_name = format!("opensubtitles-{file_id}.srt");
        Ok(DownloadedSubtitle {
            data: bytes::Bytes::from(decoded),
            file_name,
            format: "srt".into(),
        })
    }

    async fn search_xmlrpc(&self, search: OpenSubtitlesSearch) -> AppResult<Vec<Value>> {
        let token = self.xmlrpc_login().await?;

        let mut criteria = Vec::new();
        if let Some(language) = search.languages.filter(|v| !v.is_empty()) {
            criteria.push(("sublanguageid", opensubtitles_xmlrpc_language(&language)));
        }
        if let Some(imdb_id) = search.imdb_id.filter(|v| !v.is_empty()) {
            criteria.push(("imdbid", normalize_imdb_id(&imdb_id)));
        }
        if let Some(query) = search.query.filter(|v| !v.is_empty()) {
            criteria.push(("query", query));
        }
        if let Some(season) = search.season_number {
            criteria.push(("season", season.to_string()));
        }
        if let Some(episode) = search.episode_number {
            criteria.push(("episode", episode.to_string()));
        }
        let search_body = xmlrpc_search_call(&token, &criteria);
        let search_resp = self
            .http
            .post(XMLRPC_API)
            .header(reqwest::header::CONTENT_TYPE, "text/xml")
            .body(search_body)
            .send()
            .await
            .map_err(|e| classify_opensubtitles_request_error("XML-RPC search", e))?;
        let search_text = response_text_limited(search_resp, MAX_PROVIDER_RESPONSE_BYTES).await?;
        let (status, subtitles) = parse_xmlrpc_search(search_text).await?;
        if !status.starts_with("200") {
            return Err(opensubtitles_error(format!(
                "OpenSubtitles XML-RPC search returned {status}"
            )));
        }

        Ok(subtitles)
    }

    async fn login_token(&self) -> AppResult<Option<String>> {
        let Some(username) = self.config.username.as_deref().filter(|v| !v.is_empty()) else {
            return Ok(None);
        };
        let Some(password) = self.config.password.as_deref().filter(|v| !v.is_empty()) else {
            return Ok(None);
        };

        let resp = self
            .http
            .post(format!("{API_BASE}/login"))
            .headers(self.base_headers(None)?)
            .json(&json!({ "username": username, "password": password }))
            .send()
            .await
            .map_err(|e| classify_opensubtitles_request_error("login", e))?;
        if !resp.status().is_success() {
            let status = resp.status();
            let text = response_text_limited(resp, MAX_ERROR_RESPONSE_BYTES)
                .await
                .unwrap_or_else(|_| "<response body omitted>".into());
            tracing::warn!(%status, body = %text, "OpenSubtitles login returned error");
            return Err(classify_opensubtitles_http_status("login", status));
        }
        let bytes = response_bytes_limited(resp, MAX_PROVIDER_RESPONSE_BYTES).await?;
        let parsed: LoginResponse = serde_json::from_slice(&bytes).map_err(|e| {
            opensubtitles_error(format!("OpenSubtitles login response invalid: {e}"))
        })?;
        Ok(parsed.token)
    }

    fn base_headers(&self, bearer: Option<&str>) -> AppResult<HeaderMap> {
        let mut headers = HeaderMap::new();
        headers.insert(
            "Api-Key",
            HeaderValue::from_str(&self.config.api_key)
                .map_err(|_| AppError::ValidationError("Invalid OpenSubtitles API key".into()))?,
        );
        headers.insert(
            USER_AGENT,
            HeaderValue::from_str(&opensubtitles_user_agent()).map_err(|_| {
                AppError::ValidationError("Invalid Linlang version for User-Agent".into())
            })?,
        );
        if let Some(token) = bearer {
            let value = format!("Bearer {token}");
            headers.insert(
                AUTHORIZATION,
                HeaderValue::from_str(&value).map_err(|_| {
                    AppError::ValidationError("Invalid OpenSubtitles auth token".into())
                })?,
            );
        }
        Ok(headers)
    }
}

fn remote_subtitle_infos(data: SubtitleData) -> Vec<Value> {
    data.attributes.files.into_iter().map(|file| {
        let file_name = file.file_name.unwrap_or_else(|| format!("opensubtitles-{}.srt", file.file_id));
        json!({
            "Id": format!("opensubtitles:{}", file.file_id),
            "ProviderName": "Open Subtitles",
            "Name": file_name,
            "Format": file_name.rsplit('.').next().unwrap_or("srt").to_lowercase(),
            "Language": data.attributes.language,
            "Author": data.attributes.uploader.as_ref().and_then(|u| u.get("name")).and_then(|v| v.as_str()),
            "Comment": data.attributes.release,
            "CommunityRating": data.attributes.ratings,
            "DownloadCount": data.attributes.download_count,
            "IsHashMatch": false,
            "IsPerfectMatch": false,
            "IsForced": false,
            "IsHearingImpaired": data.attributes.hearing_impaired.unwrap_or(false),
            "IsHD": data.attributes.hd.unwrap_or(false),
            "MatchedBy": "OpenSubtitles",
            "ProviderIds": {
                "OpenSubtitles": data.id
            },
            "ThreeLetterISOLanguageName": data.attributes.language,
            "Fps": data.attributes.fps,
        })
    }).collect()
}

fn normalize_imdb_id(value: &str) -> String {
    value.strip_prefix("tt").unwrap_or(value).to_string()
}

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn xmlrpc_call(method: &str, params: &[String]) -> String {
    let params_xml = params
        .iter()
        .map(|value| {
            format!(
                "<param><value><string>{}</string></value></param>",
                xml_escape(value)
            )
        })
        .collect::<String>();
    format!(
        r#"<?xml version="1.0"?><methodCall><methodName>{}</methodName><params>{}</params></methodCall>"#,
        method, params_xml
    )
}

fn xmlrpc_search_call(token: &str, criteria: &[(&str, String)]) -> String {
    let criteria_xml = criteria
        .iter()
        .map(|(name, value)| {
            format!(
                "<member><name>{}</name><value><string>{}</string></value></member>",
                name,
                xml_escape(value)
            )
        })
        .collect::<String>();
    format!(
        r#"<?xml version="1.0"?><methodCall><methodName>SearchSubtitles</methodName><params><param><value><string>{}</string></value></param><param><value><array><data><value><struct>{}</struct></value></data></array></value></param></params></methodCall>"#,
        xml_escape(token),
        criteria_xml
    )
}

fn xmlrpc_download_call(token: &str, file_id: &str) -> String {
    format!(
        r#"<?xml version="1.0"?><methodCall><methodName>DownloadSubtitles</methodName><params><param><value><string>{}</string></value></param><param><value><array><data><value><string>{}</string></value></data></array></value></param></params></methodCall>"#,
        xml_escape(token),
        xml_escape(file_id)
    )
}

async fn parse_xmlrpc_fields(xml: String, fields: &[&str]) -> AppResult<HashMap<String, String>> {
    let fields: Vec<String> = fields.iter().map(|field| (*field).to_string()).collect();
    tokio::task::spawn_blocking(move || {
        fields
            .into_iter()
            .filter_map(|field| xmlrpc_struct_value(&xml, &field).map(|value| (field, value)))
            .collect()
    })
    .await
    .map_err(|error| opensubtitles_error(format!("OpenSubtitles XML-RPC parse failed: {error}")))
}

async fn parse_xmlrpc_search(xml: String) -> AppResult<(String, Vec<Value>)> {
    tokio::task::spawn_blocking(move || {
        (
            xmlrpc_struct_value(&xml, "status").unwrap_or_default(),
            xmlrpc_subtitles(&xml),
        )
    })
    .await
    .map_err(|error| opensubtitles_error(format!("OpenSubtitles XML-RPC parse failed: {error}")))
}

async fn decode_xmlrpc_subtitle(encoded: String) -> AppResult<Vec<u8>> {
    tokio::task::spawn_blocking(move || {
        let compressed = base64::engine::general_purpose::STANDARD
            .decode(encoded.as_bytes())
            .map_err(|error| {
                opensubtitles_error(format!(
                    "OpenSubtitles subtitle base64 decode failed: {error}"
                ))
            })?;
        let mut decoder = GzDecoder::new(compressed.as_slice()).take(MAX_XMLRPC_SUBTITLE_BYTES + 1);
        let mut decoded = Vec::new();
        decoder.read_to_end(&mut decoded).map_err(|error| {
            opensubtitles_error(format!(
                "OpenSubtitles subtitle gzip decode failed: {error}"
            ))
        })?;
        if decoded.len() as u64 > MAX_XMLRPC_SUBTITLE_BYTES {
            return Err(opensubtitles_error(
                "OpenSubtitles subtitle exceeds 16 MiB limit",
            ));
        }
        Ok(decoded)
    })
    .await
    .map_err(|error| {
        opensubtitles_error(format!("OpenSubtitles subtitle decode failed: {error}"))
    })?
}

fn append_xml_general_ref(target: &mut String, reference: &quick_xml::events::BytesRef<'_>) {
    if let Ok(Some(ch)) = reference.resolve_char_ref() {
        target.push(ch);
        return;
    }
    if let Ok(name) = reference.decode() {
        if let Some(resolved) = quick_xml::escape::resolve_xml_entity(name.as_ref()) {
            target.push_str(resolved);
        } else {
            target.push('&');
            target.push_str(name.as_ref());
            target.push(';');
        }
    }
}

fn is_xmlrpc_scalar_tag(name: &[u8]) -> bool {
    matches!(name, b"string" | b"int" | b"i4" | b"double" | b"boolean")
}

fn xmlrpc_struct_value(xml: &str, target: &str) -> Option<String> {
    let mut reader = Reader::from_str(xml);
    let mut current_name: Option<String> = None;
    let mut capture_name = false;
    let mut capture_value = false;
    let mut text_buf = String::new();

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) if e.name().as_ref() == b"name" => {
                capture_name = true;
                text_buf.clear();
            }
            Ok(Event::Start(e)) if is_xmlrpc_scalar_tag(e.name().as_ref()) => {
                capture_value = current_name.as_deref() == Some(target);
                if capture_value {
                    text_buf.clear();
                }
            }
            Ok(Event::Text(e)) if capture_name || capture_value => {
                if let Ok(text) = e.xml10_content() {
                    text_buf.push_str(&text);
                }
            }
            Ok(Event::CData(e)) if capture_name || capture_value => {
                text_buf.push_str(&String::from_utf8_lossy(e.as_ref()));
            }
            Ok(Event::GeneralRef(e)) if capture_name || capture_value => {
                append_xml_general_ref(&mut text_buf, &e);
            }
            Ok(Event::End(e)) if e.name().as_ref() == b"name" && capture_name => {
                current_name = Some(text_buf.trim().to_string());
                text_buf.clear();
                capture_name = false;
            }
            Ok(Event::End(e)) if is_xmlrpc_scalar_tag(e.name().as_ref()) && capture_value => {
                return Some(text_buf.trim().to_string());
            }
            Ok(Event::End(e)) if e.name().as_ref() == b"member" => {
                current_name = None;
                capture_name = false;
                capture_value = false;
                text_buf.clear();
            }
            Ok(Event::Eof) => break,
            Err(error) => {
                tracing::warn!(target, %error, "Failed to parse OpenSubtitles XML-RPC member");
                return None;
            }
            _ => {}
        }
    }
    None
}

fn xmlrpc_subtitles(xml: &str) -> Vec<Value> {
    let mut reader = Reader::from_str(xml);
    let mut in_result_data = false;
    let mut in_subtitle = false;
    let mut capture_name = false;
    let mut capture_value = false;
    let mut current_name: Option<String> = None;
    let mut text_buf = String::new();
    let mut current = serde_json::Map::new();
    let mut results = Vec::new();

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) if e.name().as_ref() == b"name" => {
                capture_name = true;
                text_buf.clear();
            }
            Ok(Event::Start(e)) if is_xmlrpc_scalar_tag(e.name().as_ref()) => {
                capture_value = in_subtitle && current_name.is_some();
                if capture_value {
                    text_buf.clear();
                }
            }
            Ok(Event::Start(e)) if e.name().as_ref() == b"struct" && in_result_data => {
                in_subtitle = true;
                current = serde_json::Map::new();
            }
            Ok(Event::Text(e)) if capture_name || capture_value => {
                if let Ok(text) = e.xml10_content() {
                    text_buf.push_str(&text);
                }
            }
            Ok(Event::CData(e)) if capture_name || capture_value => {
                text_buf.push_str(&String::from_utf8_lossy(e.as_ref()));
            }
            Ok(Event::GeneralRef(e)) if capture_name || capture_value => {
                append_xml_general_ref(&mut text_buf, &e);
            }
            Ok(Event::End(e)) if e.name().as_ref() == b"name" && capture_name => {
                let name = text_buf.trim().to_string();
                if name == "data" {
                    in_result_data = true;
                }
                current_name = Some(name);
                text_buf.clear();
                capture_name = false;
            }
            Ok(Event::End(e)) if is_xmlrpc_scalar_tag(e.name().as_ref()) && capture_value => {
                if let Some(name) = current_name.as_deref() {
                    current.insert(name.to_string(), Value::String(text_buf.trim().to_string()));
                }
                text_buf.clear();
                capture_value = false;
            }
            Ok(Event::End(e)) if e.name().as_ref() == b"member" => {
                current_name = None;
                capture_name = false;
                capture_value = false;
                text_buf.clear();
            }
            Ok(Event::End(e)) if e.name().as_ref() == b"struct" && in_subtitle => {
                if let Some(value) = xmlrpc_subtitle_info(&current) {
                    results.push(value);
                }
                in_subtitle = false;
            }
            Ok(Event::Eof) => break,
            Err(error) => {
                tracing::warn!(
                    parsed_results = results.len(),
                    %error,
                    "Failed to parse OpenSubtitles XML-RPC subtitle response"
                );
                break;
            }
            _ => {}
        }
    }
    results
}

fn xmlrpc_subtitle_info(raw: &serde_json::Map<String, Value>) -> Option<Value> {
    let subtitle_id = raw
        .get("IDSubtitleFile")
        .and_then(Value::as_str)
        .or_else(|| raw.get("IDSubtitle").and_then(Value::as_str))?;
    let file_name = raw
        .get("SubFileName")
        .and_then(Value::as_str)
        .unwrap_or("subtitle.srt");
    let language = raw.get("SubLanguageID").and_then(Value::as_str);
    Some(json!({
        "Id": format!("opensubtitles-xmlrpc:{subtitle_id}"),
        "ProviderName": "Open Subtitles",
        "Name": file_name,
        "Format": file_name.rsplit('.').next().unwrap_or("srt").to_lowercase(),
        "Language": language,
        "Author": raw.get("UserNickName").and_then(Value::as_str),
        "Comment": raw.get("MovieReleaseName").and_then(Value::as_str),
        "CommunityRating": raw.get("SubRating").and_then(Value::as_str).and_then(|v| v.parse::<f64>().ok()),
        "DownloadCount": raw.get("SubDownloadsCnt").and_then(Value::as_str).and_then(|v| v.parse::<i64>().ok()),
        "IsHashMatch": raw.get("MatchedBy").and_then(Value::as_str) == Some("moviehash"),
        "IsPerfectMatch": raw.get("MatchedBy").and_then(Value::as_str) == Some("moviehash"),
        "IsForced": false,
        "IsHearingImpaired": raw.get("SubHearingImpaired").and_then(Value::as_str) == Some("1"),
        "MatchedBy": raw.get("MatchedBy").and_then(Value::as_str).unwrap_or("OpenSubtitles"),
        "ProviderIds": {
            "OpenSubtitles": subtitle_id
        },
        "ThreeLetterISOLanguageName": language,
        "Fps": raw.get("MovieFPS").and_then(Value::as_str).and_then(|v| v.parse::<f64>().ok()),
    }))
}

fn opensubtitles_xmlrpc_language(language: &str) -> String {
    match language.to_lowercase().as_str() {
        "zh-cn" | "chi" | "zho" | "chs" => "chi".into(),
        "zh-tw" | "zht" | "cht" => "zht".into(),
        "en" | "eng" => "eng".into(),
        "ja" | "jpn" => "jpn".into(),
        "ko" | "kor" => "kor".into(),
        "fr" | "fre" | "fra" => "fre".into(),
        "de" | "ger" | "deu" => "ger".into(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::{decode_xmlrpc_subtitle, parse_xmlrpc_fields, parse_xmlrpc_search};
    use base64::Engine;
    use flate2::{Compression, write::GzEncoder};
    use std::io::Write;

    #[tokio::test]
    async fn xmlrpc_helpers_parse_and_decode_off_the_request_task() {
        let fields = parse_xmlrpc_fields(
            "<member><name>status</name><value><string>200 OK</string></value></member>".into(),
            &["status", "token"],
        )
        .await
        .expect("XML-RPC fields should parse");
        assert_eq!(fields.get("status").map(String::as_str), Some("200 OK"));
        assert!(!fields.contains_key("token"));

        let (status, subtitles) = parse_xmlrpc_search(
            "<member><name>status</name><value><string>200 OK</string></value></member>".into(),
        )
        .await
        .expect("XML-RPC response should parse");
        assert_eq!(status, "200 OK");
        assert!(subtitles.is_empty());

        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(b"subtitle payload").unwrap();
        let encoded = base64::engine::general_purpose::STANDARD.encode(encoder.finish().unwrap());
        assert_eq!(
            decode_xmlrpc_subtitle(encoded).await.unwrap(),
            b"subtitle payload"
        );
    }

    #[tokio::test]
    async fn xmlrpc_parsers_preserve_xml_entity_references() {
        let search_xml = r#"<?xml version="1.0"?>
<methodResponse><params><param><value><struct>
  <member><name>status</name><value><string>200 OK</string></value></member>
  <member><name>data</name><value><array><data><value><struct>
    <member><name>IDSubtitleFile</name><value><string>42</string></value></member>
    <member><name>SubFileName</name><value><string>Tom &amp; Jerry&#39;s Adventure.srt</string></value></member>
    <member><name>SubLanguageID</name><value><string>eng</string></value></member>
    <member><name>MovieReleaseName</name><value><string>BluRay &lt;1080p&gt;</string></value></member>
  </struct></value></data></array></value></member>
</struct></value></param></params></methodResponse>"#;
        let (status, subtitles) = parse_xmlrpc_search(search_xml.into()).await.unwrap();
        assert_eq!(status, "200 OK");
        assert_eq!(subtitles.len(), 1);
        assert_eq!(subtitles[0]["Name"], "Tom & Jerry's Adventure.srt");
        assert_eq!(subtitles[0]["Comment"], "BluRay <1080p>");
    }

    #[test]
    fn opensubtitles_upstream_errors_never_return_500_or_401() {
        use axum::response::IntoResponse;

        let bad_proxy = super::OpenSubtitlesClient::new(super::OpenSubtitlesConfig {
            api_key: String::new(),
            username: None,
            password: None,
            http_proxy: Some("://not-a-valid-proxy".into()),
        })
        .err()
        .expect("invalid proxy must fail");
        assert_eq!(
            bad_proxy.into_response().status(),
            axum::http::StatusCode::BAD_REQUEST
        );

        let unauth =
            super::classify_opensubtitles_http_status("login", reqwest::StatusCode::UNAUTHORIZED);
        assert_eq!(
            unauth.into_response().status(),
            axum::http::StatusCode::BAD_REQUEST
        );

        let limited = super::classify_opensubtitles_http_status(
            "search",
            reqwest::StatusCode::TOO_MANY_REQUESTS,
        );
        assert_eq!(
            limited.into_response().status(),
            axum::http::StatusCode::SERVICE_UNAVAILABLE
        );

        let bad_gw = super::classify_opensubtitles_http_status(
            "download",
            reqwest::StatusCode::INTERNAL_SERVER_ERROR,
        );
        assert_eq!(
            bad_gw.into_response().status(),
            axum::http::StatusCode::BAD_GATEWAY
        );
    }
}
