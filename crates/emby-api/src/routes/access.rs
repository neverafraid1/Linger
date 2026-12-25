//! Emby user ID parsing, shared access checks and client network classification.

use std::{collections::HashMap, net::IpAddr};

use axum::http::{HeaderMap, StatusCode};
use emby_core::error::{AppError, AppResult};
use uuid::Uuid;

use crate::middleware::auth::AuthenticatedUser;
use crate::state::ApiState;

pub use emby_app::access::*;

pub fn require_admin(auth: &AuthenticatedUser) -> AppResult<()> {
    if !auth.is_admin {
        return Err(AppError::Forbidden("Admin access required".into()));
    }
    Ok(())
}

fn parse_forwarded_ip_list<'a>(
    candidates: impl IntoIterator<Item = &'a str>,
    local_networks: &[String],
) -> Option<IpAddr> {
    let parsed: Vec<IpAddr> = candidates
        .into_iter()
        .filter_map(parse_forwarded_ip_token)
        .collect();
    select_client_ip_from_chain(&parsed, local_networks)
}

fn parse_forwarded_ip_token(value: &str) -> Option<IpAddr> {
    let unquoted = value.trim().trim_matches('"').trim();
    let host = if let Some(rest) = unquoted.strip_prefix('[') {
        // RFC 7239 bracketed IPv6, with optional `:port` after `]`.
        rest.split_once(']')?.0
    } else if let Some((addr, port)) = unquoted.rsplit_once(':')
        && !addr.contains(':')
        && !port.is_empty()
        && port.chars().all(|c| c.is_ascii_digit())
    {
        addr
    } else {
        unquoted
    };
    host.parse::<IpAddr>().ok()
}

fn select_client_ip_from_chain(chain: &[IpAddr], local_networks: &[String]) -> Option<IpAddr> {
    // Standard reverse proxies (Nginx `$proxy_add_x_forwarded_for`, Caddy,
    // Traefik, HAProxy) append each peer IP on the right. Walk right-to-left
    // skipping local/private/CGNAT and configured `local_networks` proxy hops
    // so a client-spoofed leftmost address (e.g. `127.0.0.1, 203.0.113.55`)
    // cannot masquerade as LAN. When every hop is local (a LAN client behind
    // local proxies), preserve the leftmost client address.
    chain
        .iter()
        .rev()
        .copied()
        .find(|ip| !is_in_local_network(Some(*ip), local_networks))
        .or_else(|| chain.first().copied())
}

/// Preserve the address family for Emby's /System/Endpoint response.
pub(crate) fn resolve_client_ip(
    headers: &HeaderMap,
    peer_ip: Option<IpAddr>,
    is_behind_proxy: bool,
) -> Option<IpAddr> {
    resolve_client_ip_with_networks(headers, peer_ip, is_behind_proxy, &[])
}

/// Resolves the client IP while refusing forwarded headers from untrusted WAN
/// peers (`peer_ip` must be `None` for in-process callers or match built-in
/// loopback/LAN/CGNAT or configured `local_networks`).
pub(crate) fn resolve_client_ip_with_networks(
    headers: &HeaderMap,
    peer_ip: Option<IpAddr>,
    is_behind_proxy: bool,
    local_networks: &[String],
) -> Option<IpAddr> {
    if is_behind_proxy {
        let peer_is_trusted_proxy = match peer_ip {
            None => true,
            Some(peer) => is_in_local_network(Some(peer), local_networks),
        };
        if !peer_is_trusted_proxy {
            return peer_ip;
        }
        for header_name in ["X-Forwarded-For", "X-Real-IP", "X-Client-IP"] {
            let candidates = headers
                .get_all(header_name)
                .iter()
                .filter_map(|value| value.to_str().ok())
                .flat_map(|value| value.split(','));
            if let Some(ip) = parse_forwarded_ip_list(candidates, local_networks) {
                return Some(ip);
            }
        }
        let forwarded_ips: Vec<IpAddr> = headers
            .get_all("Forwarded")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|forwarded| forwarded.split(','))
            .flat_map(|element| element.split(';'))
            .filter_map(|part| {
                let (key, value) = part.trim().split_once('=')?;
                key.eq_ignore_ascii_case("for")
                    .then(|| parse_forwarded_ip_token(value))?
            })
            .collect();
        if let Some(ip) = select_client_ip_from_chain(&forwarded_ips, local_networks) {
            return Some(ip);
        }
    }
    peer_ip
}

pub(crate) fn configured_local_networks(settings: &HashMap<String, String>) -> Vec<String> {
    ["local_network_addresses", "local_network_subnets"]
        .into_iter()
        .filter_map(|key| settings.get(key))
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .collect()
}

pub(crate) async fn client_network_settings_for_app_state(
    state: &emby_core::state::AppState,
) -> AppResult<(bool, Vec<String>)> {
    if let Some(cached) = state.runtime_config.read().await.client_network.clone() {
        return Ok((cached.is_behind_proxy, cached.local_networks));
    }
    let settings = emby_db::repo::settings::get_all(&state.db).await?;
    let is_behind_proxy = settings
        .get("is_behind_proxy")
        .is_some_and(|value| value == "true");
    let local_networks = configured_local_networks(&settings);
    state.runtime_config.write().await.client_network =
        Some(emby_core::state::ClientNetworkConfig {
            is_behind_proxy,
            local_networks: local_networks.clone(),
        });
    Ok((is_behind_proxy, local_networks))
}

pub(super) async fn client_network_settings(state: &ApiState) -> AppResult<(bool, Vec<String>)> {
    client_network_settings_for_app_state(state).await
}

pub(crate) async fn resolve_request_ip_string(
    state: &emby_core::state::AppState,
    headers: &HeaderMap,
    peer_ip: Option<IpAddr>,
) -> Option<String> {
    let (is_behind_proxy, local_networks) = client_network_settings_for_app_state(state)
        .await
        .unwrap_or((false, Vec::new()));
    resolve_client_ip_with_networks(headers, peer_ip, is_behind_proxy, &local_networks)
        .map(|ip| ip.to_canonical().to_string())
}

pub(crate) async fn resolve_client_network(
    state: &ApiState,
    headers: &HeaderMap,
    peer_ip: Option<IpAddr>,
) -> (Option<IpAddr>, bool) {
    resolve_client_network_checked(state, headers, peer_ip)
        .await
        .unwrap_or_else(|_| {
            // Without settings, trust only the socket peer and the built-in LAN ranges.
            let ip = resolve_client_ip(headers, peer_ip, false).map(|ip| ip.to_canonical());
            (ip, is_in_local_network(ip, &[]))
        })
}

pub(crate) async fn resolve_client_network_checked(
    state: &ApiState,
    headers: &HeaderMap,
    peer_ip: Option<IpAddr>,
) -> AppResult<(Option<IpAddr>, bool)> {
    let (is_behind_proxy, local_networks) = client_network_settings(state).await?;
    let client_ip =
        resolve_client_ip_with_networks(headers, peer_ip, is_behind_proxy, &local_networks)
            .map(|ip| ip.to_canonical());
    Ok((client_ip, is_in_local_network(client_ip, &local_networks)))
}

/// Emby treats IPv4-mapped addresses as IPv6 for both built-in and configured ranges.
pub(super) fn is_in_endpoint_network(client_ip: Option<IpAddr>, local_networks: &[String]) -> bool {
    matches_local_networks(client_ip, local_networks, NetworkMatch::SameFamily)
}

/// Direct links use IPv4 LAN rules for mapped clients on dual-stack sockets.
pub(crate) fn is_in_local_network(client_ip: Option<IpAddr>, local_networks: &[String]) -> bool {
    matches_local_networks(
        client_ip.map(|ip| ip.to_canonical()),
        local_networks,
        NetworkMatch::AllowMappedIpv4,
    )
}

#[derive(Clone, Copy)]
enum NetworkMatch {
    SameFamily,
    AllowMappedIpv4,
}

fn matches_local_networks(
    client_ip: Option<IpAddr>,
    local_networks: &[String],
    mode: NetworkMatch,
) -> bool {
    client_ip.is_some_and(|ip| {
        is_local_network_address(ip)
            || local_networks
                .iter()
                .any(|network| ip_matches_network(ip, network, mode))
    })
}

fn is_cgnat_ipv4(ip: std::net::Ipv4Addr) -> bool {
    let octets = ip.octets();
    octets[0] == 100 && (octets[1] & 0b1100_0000) == 64
}

fn is_local_network_address(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            ip.is_private() || ip.is_loopback() || ip.is_link_local() || is_cgnat_ipv4(ip)
        }
        IpAddr::V6(ip) => ip.is_loopback() || ip.is_unique_local() || ip.is_unicast_link_local(),
    }
}

fn ip_matches_network(ip: IpAddr, configured: &str, mode: NetworkMatch) -> bool {
    let (network, prefix) = configured.split_once('/').unwrap_or((configured, ""));
    let Ok(network) = network.trim().parse::<IpAddr>() else {
        return false;
    };
    // Only direct links compare canonical IPv4 clients with explicitly mapped
    // IPv6 networks. Keep the network's original 128-bit prefix length.
    let ip = match (mode, ip, network) {
        (NetworkMatch::AllowMappedIpv4, IpAddr::V4(ip), IpAddr::V6(net))
            if net.to_ipv4_mapped().is_some() =>
        {
            IpAddr::V6(ip.to_ipv6_mapped())
        }
        _ => ip,
    };
    if prefix.is_empty() {
        return ip == network;
    }
    let Ok(prefix) = prefix.parse::<u32>() else {
        return false;
    };

    // The common prefix can never exceed the address width.
    let common_bits = match (ip, network) {
        (IpAddr::V4(ip), IpAddr::V4(network)) => (ip.to_bits() ^ network.to_bits()).leading_zeros(),
        (IpAddr::V6(ip), IpAddr::V6(network)) => (ip.to_bits() ^ network.to_bits()).leading_zeros(),
        _ => return false,
    };
    prefix <= common_bits
}

pub fn emby_guid_format_error() -> AppError {
    AppError::PlainText {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: "Unrecognized Guid format.".into(),
    }
}

pub fn emby_object_ref_error() -> AppError {
    AppError::PlainText {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: "Object reference not set to an instance of an object.".into(),
    }
}

/// Parses an optional `UserId` query value with the observable Emby rules.
///
/// An explicit empty value is treated exactly like an omitted one. A nonempty
/// value that is not a GUID reaches Emby's GUID parser and produces its plain
/// text 500 rather than the API validation envelope.
pub fn parse_emby_query_user_id(requested: Option<&str>) -> AppResult<Option<Uuid>> {
    requested
        .filter(|value| !value.is_empty())
        .map(parse_emby_path_user_id)
        .transpose()
}

/// Parses a required user identifier from an Emby URL path.
pub fn parse_emby_path_user_id(value: &str) -> AppResult<Uuid> {
    Uuid::parse_str(value).map_err(|_| emby_guid_format_error())
}

pub fn authorized_item_path_user_id(
    auth: &AuthenticatedUser,
    raw_user_id: &str,
) -> AppResult<Uuid> {
    let user_id = parse_emby_path_user_id(raw_user_id)?;
    if !auth.is_admin && auth.user_id != user_id {
        return Err(AppError::Forbidden(
            "Cannot access another user's items".into(),
        ));
    }
    Ok(user_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;
    use std::{error::Error, net::AddrParseError};

    #[test]
    fn forwarding_headers_require_proxy_mode_and_use_the_first_client() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-forwarded-for",
            HeaderValue::from_static("203.0.113.9, 10.0.0.1"),
        );
        headers.insert("x-real-ip", HeaderValue::from_static("198.51.100.7"));
        let peer = Some(IpAddr::from([192, 168, 1, 50]));
        assert_eq!(resolve_client_ip(&headers, peer, false), peer);
        assert_eq!(resolve_client_ip(&headers, None, false), None);
        assert_eq!(
            resolve_client_ip(&headers, peer, true),
            Some(IpAddr::from([203, 0, 113, 9]))
        );
    }

    #[test]
    fn forwarded_headers_resist_leftmost_spoofing_and_parse_bracketed_ipv6_ports()
    -> Result<(), AddrParseError> {
        let peer = Some(IpAddr::from([127, 0, 0, 1]));

        // Nginx appends the real remote peer to the right of any client-supplied
        // X-Forwarded-For value. A spoofed loopback/LAN leftmost entry must not
        // override the rightmost public hop.
        let mut spoofed = HeaderMap::new();
        spoofed.insert(
            "x-forwarded-for",
            HeaderValue::from_static("127.0.0.1, 203.0.113.55"),
        );
        assert_eq!(
            resolve_client_ip(&spoofed, peer, true),
            Some(IpAddr::from([203, 0, 113, 55]))
        );

        // Multi-hop local proxies after a spoofed prefix still resolve the real public client.
        let mut multi_hop = HeaderMap::new();
        multi_hop.insert(
            "x-forwarded-for",
            HeaderValue::from_static("192.168.1.9, 203.0.113.55, 10.0.0.1"),
        );
        assert_eq!(
            resolve_client_ip(&multi_hop, peer, true),
            Some(IpAddr::from([203, 0, 113, 55]))
        );

        // Unparseable leftmost token must not fall back to the local proxy peer.
        let mut garbage_prefix = HeaderMap::new();
        garbage_prefix.insert(
            "x-forwarded-for",
            HeaderValue::from_static("unknown, 203.0.113.77"),
        );
        assert_eq!(
            resolve_client_ip(&garbage_prefix, peer, true),
            Some(IpAddr::from([203, 0, 113, 77]))
        );

        // All-LAN chains preserve the leftmost LAN client instead of the inner proxy.
        let mut all_lan = HeaderMap::new();
        all_lan.insert(
            "x-forwarded-for",
            HeaderValue::from_static("192.168.1.25, 10.0.0.1"),
        );
        assert_eq!(
            resolve_client_ip(&all_lan, peer, true),
            Some(IpAddr::from([192, 168, 1, 25]))
        );

        // RFC 7239 Forwarded with bracketed IPv6 + port and leftmost spoofed hop.
        let mut forwarded_v6 = HeaderMap::new();
        forwarded_v6.insert(
            "forwarded",
            HeaderValue::from_static(
                r#"for=127.0.0.1, for="[2001:db8:cafe::17]:4711";proto=https, for=10.0.0.2"#,
            ),
        );
        assert_eq!(
            resolve_client_ip(&forwarded_v6, peer, true),
            Some("2001:db8:cafe::17".parse()?)
        );
        Ok(())
    }

    #[test]
    fn proxy_fallbacks_preserve_header_order_and_address_family() -> Result<(), AddrParseError> {
        let mut headers = HeaderMap::new();
        let peer = Some(IpAddr::from([10, 0, 0, 1]));
        headers.insert("x-forwarded-for", HeaderValue::from_static("unknown"));
        assert_eq!(resolve_client_ip(&headers, peer, true), peer);
        headers.insert("x-client-ip", HeaderValue::from_static("198.51.100.7"));
        assert_eq!(
            resolve_client_ip(&headers, peer, true),
            Some(IpAddr::from([198, 51, 100, 7]))
        );
        headers.insert("x-real-ip", HeaderValue::from_static("::ffff:192.168.1.50"));
        assert_eq!(
            resolve_client_ip(&headers, peer, true),
            Some("::ffff:192.168.1.50".parse()?)
        );
        Ok(())
    }

    #[test]
    fn mapped_ipv4_peers_use_ipv4_lan_and_cidr_rules() -> Result<(), AddrParseError> {
        let headers = HeaderMap::new();
        let lan = Some("::ffff:192.168.1.50".parse()?);
        let wan = Some("::ffff:203.0.113.9".parse()?);
        assert_eq!(resolve_client_ip(&headers, lan, false), lan);
        assert!(is_in_local_network(lan, &[]));
        assert!(!is_in_local_network(wan, &[]));
        assert!(!is_in_local_network(wan, &["::/0".into()]));
        assert!(!is_in_local_network(None, &[]));

        let settings = HashMap::from([
            ("local_network_addresses".into(), " 198.51.100.7, ".into()),
            ("local_network_subnets".into(), "203.0.113.0/24, ::1".into()),
        ]);
        let networks = configured_local_networks(&settings);
        assert_eq!(networks, ["198.51.100.7", "203.0.113.0/24", "::1"]);
        assert!(is_in_local_network(wan, &networks));
        assert!(is_in_local_network(wan, &["::ffff:203.0.113.0/120".into()]));
        assert!(is_in_local_network(wan, &["::ffff:203.0.113.9".into()]));
        Ok(())
    }

    #[tokio::test]
    async fn resolve_client_network_canonicalizes_peers() -> Result<(), Box<dyn Error>> {
        use emby_core::{config::AppConfig, state::AppState};
        use emby_media::transcode::TranscodeManager;
        use std::sync::Arc;

        let config = AppConfig {
            database_url: "postgres://localhost/unused".into(),
            database_max_connections: 1,
            redis_url: None,
            redis_key_prefix: "test".into(),
            server_host: "127.0.0.1".into(),
            server_port: 0,
            ffmpeg_path: "ffmpeg".into(),
            ffprobe_path: "ffprobe".into(),
            transcode_dir: std::env::temp_dir(),
            cache_dir: std::env::temp_dir(),
            config_dir: std::env::temp_dir(),
            data_dir: std::env::temp_dir(),
            server_id: "client-network-test".into(),
            web_dir: None,
        };
        let pool = emby_db::PgPool::connect_lazy(&config.database_url)?;
        pool.close().await;
        let transcode =
            TranscodeManager::new(config.ffmpeg_path.clone(), config.transcode_dir.clone());
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let (app, _, _) = AppState::new(pool, config, tx, None);
        let state = ApiState::new(app, Arc::new(transcode));
        let headers = HeaderMap::new();
        for (peer, canonical, is_lan) in [
            ("::ffff:192.168.1.50", "192.168.1.50", true),
            ("::ffff:203.0.113.9", "203.0.113.9", false),
        ] {
            assert_eq!(
                resolve_client_network(&state, &headers, Some(peer.parse()?)).await,
                (Some(canonical.parse()?), is_lan)
            );
        }
        Ok(())
    }

    #[test]
    fn configured_networks_support_exact_and_cidr_addresses() -> Result<(), AddrParseError> {
        let v4 = "192.168.50.10".parse()?;
        let other_subnet = "192.168.51.10".parse()?;
        let v6 = "2001:db8::1".parse()?;
        let matches = |ip, network| ip_matches_network(ip, network, NetworkMatch::SameFamily);
        assert!(matches(v4, "192.168.50.10"));
        assert!(matches(v4, "192.168.50.0/24"));
        assert!(!matches(other_subnet, "192.168.50.0/24"));
        assert!(matches(v6, "2001:db8::/64"));
        assert!(matches(v4, "0.0.0.0/0"));
        assert!(matches(v6, "::/0"));
        assert!(!matches(v4, "::/0"));
        assert!(!matches(v4, "192.168.50.10/33"));
        assert!(!matches(v6, "2001:db8::1/129"));
        Ok(())
    }

    #[test]
    fn query_user_id_matches_emby_empty_and_invalid_value_rules() {
        assert_eq!(parse_emby_query_user_id(None).unwrap(), None);
        assert_eq!(parse_emby_query_user_id(Some("")).unwrap(), None);
        assert_eq!(
            parse_emby_query_user_id(Some("0e2a5770617b4ba2ae981f2462c14076")).unwrap(),
            Some(Uuid::parse_str("0e2a5770-617b-4ba2-ae98-1f2462c14076").unwrap())
        );

        match parse_emby_query_user_id(Some("not-an-id")).unwrap_err() {
            AppError::PlainText { status, message } => {
                assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
                assert_eq!(message, "Unrecognized Guid format.");
            }
            error => panic!("expected Emby GUID error, got {error:?}"),
        }
    }

    #[test]
    fn path_user_id_matches_emby_invalid_value_rule() {
        match parse_emby_path_user_id("not-an-id").unwrap_err() {
            AppError::PlainText { status, message } => {
                assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
                assert_eq!(message, "Unrecognized Guid format.");
            }
            error => panic!("expected Emby GUID error, got {error:?}"),
        }
    }

    #[test]
    fn item_paths_allow_the_owner_or_an_admin_after_parsing() -> AppResult<()> {
        let mut auth = AuthenticatedUser {
            user_id: Uuid::new_v4(),
            user_name: None,
            is_admin: false,
            is_api_key: false,
            device_id: String::new(),
            client_name: None,
            token: String::new(),
            session_id: String::new(),
        };
        let own = auth.user_id.simple().to_string();
        let other = Uuid::new_v4();
        let path = other.to_string();
        assert_eq!(authorized_item_path_user_id(&auth, &own)?, auth.user_id);
        assert!(matches!(
            authorized_item_path_user_id(&auth, "invalid"),
            Err(AppError::PlainText { .. })
        ));
        assert!(matches!(
            authorized_item_path_user_id(&auth, &path),
            Err(AppError::Forbidden(message)) if message == "Cannot access another user's items"
        ));
        assert!(matches!(
            require_admin(&auth),
            Err(AppError::Forbidden(message)) if message == "Admin access required"
        ));
        auth.is_admin = true;
        require_admin(&auth)?;
        assert_eq!(authorized_item_path_user_id(&auth, &path)?, other);
        Ok(())
    }

    #[test]
    fn cgnat_and_trusted_proxy_networks_control_forwarded_header_trust()
    -> Result<(), AddrParseError> {
        // RFC 6598 CGNAT (100.64.0.0/10, e.g. Tailscale / Carrier NAT) is local.
        assert!(is_in_local_network(Some("100.64.0.1".parse()?), &[]));
        assert!(is_in_local_network(Some("100.127.255.254".parse()?), &[]));
        assert!(is_in_local_network(
            Some("::ffff:100.100.42.9".parse()?),
            &[]
        ));
        assert!(!is_in_local_network(Some("100.63.255.255".parse()?), &[]));
        assert!(!is_in_local_network(Some("100.128.0.0".parse()?), &[]));

        let mut headers = HeaderMap::new();
        headers.insert(
            "x-forwarded-for",
            HeaderValue::from_static("127.0.0.1, 198.51.100.44, 203.0.113.5"),
        );

        // Untrusted WAN socket peer must NOT spoof X-Forwarded-For even when IsBehindProxy=true.
        let untrusted_wan_peer = Some("198.51.100.99".parse()?);
        assert_eq!(
            resolve_client_ip_with_networks(&headers, untrusted_wan_peer, true, &[]),
            untrusted_wan_peer
        );

        // In-process callers (`peer_ip == None`) and Tailscale/CGNAT peers remain trusted proxies.
        assert_eq!(
            resolve_client_ip_with_networks(&headers, None, true, &[]),
            Some("203.0.113.5".parse()?)
        );
        assert_eq!(
            resolve_client_ip_with_networks(&headers, Some("100.64.0.2".parse()?), true, &[]),
            Some("203.0.113.5".parse()?)
        );

        // Configured `local_networks` both authorize proxy peers and skip right-hand proxy hops.
        let trusted_proxy_nets = vec!["203.0.113.0/24".to_string()];
        assert_eq!(
            resolve_client_ip_with_networks(
                &headers,
                Some("203.0.113.10".parse()?),
                true,
                &trusted_proxy_nets,
            ),
            Some("198.51.100.44".parse()?)
        );
        Ok(())
    }
}
