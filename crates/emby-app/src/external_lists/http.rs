use super::*;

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

pub(super) fn validate_outbound_url_syntax(
    url: &reqwest::Url,
) -> Result<(String, u16, bool), String> {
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
pub(super) fn is_official_tmdb_api_host(url: &reqwest::Url) -> bool {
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

pub(super) async fn resolve_pinned_tmdb_base_url(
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

pub(super) async fn http_client(state: &AppState) -> AppResult<reqwest::Client> {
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
pub(super) async fn send_ssrf_safe_get(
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

pub(super) async fn read_response_text_limited(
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
