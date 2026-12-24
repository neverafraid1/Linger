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

pub(crate) fn resolve_client_ip(
    headers: &HeaderMap,
    peer_ip: Option<IpAddr>,
    is_behind_proxy: bool,
) -> Option<IpAddr> {
    if is_behind_proxy {
        for header_name in ["X-Forwarded-For", "X-Real-IP", "X-Client-IP"] {
            if let Some(ip) = headers
                .get(header_name)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.split(',').next())
                .and_then(|value| value.trim().parse::<IpAddr>().ok())
            {
                return Some(ip.to_canonical());
            }
        }
    }
    peer_ip.map(|ip| ip.to_canonical())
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

pub(super) async fn client_network_settings(state: &ApiState) -> AppResult<(bool, Vec<String>)> {
    let settings = emby_db::repo::settings::get_all(&state.db).await?;
    let is_behind_proxy = settings
        .get("is_behind_proxy")
        .is_some_and(|value| value == "true");
    Ok((is_behind_proxy, configured_local_networks(&settings)))
}

pub(crate) async fn resolve_client_network(
    state: &ApiState,
    headers: &HeaderMap,
    peer_ip: Option<IpAddr>,
) -> (Option<IpAddr>, bool) {
    // Without settings, trust only the socket peer and the built-in LAN ranges.
    let (is_behind_proxy, local_networks) =
        client_network_settings(state).await.unwrap_or_default();
    let client_ip = resolve_client_ip(headers, peer_ip, is_behind_proxy);
    (client_ip, is_in_local_network(client_ip, &local_networks))
}

pub(crate) fn is_in_local_network(client_ip: Option<IpAddr>, local_networks: &[String]) -> bool {
    client_ip.is_some_and(|ip| {
        let ip = ip.to_canonical();
        is_local_network_address(ip)
            || local_networks
                .iter()
                .any(|network| ip_matches_network(ip, network))
    })
}

fn is_local_network_address(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => ip.is_private() || ip.is_loopback() || ip.is_link_local(),
        IpAddr::V6(ip) => ip.is_loopback() || ip.is_unique_local() || ip.is_unicast_link_local(),
    }
}

fn ip_matches_network(ip: IpAddr, configured: &str) -> bool {
    let (network, prefix) = configured.split_once('/').unwrap_or((configured, ""));
    let Ok(network) = network.trim().parse::<IpAddr>() else {
        return false;
    };
    if prefix.is_empty() {
        return ip == network.to_canonical();
    }
    let Ok(prefix) = prefix.parse::<u32>() else {
        return false;
    };

    // The common prefix can never exceed the address width. A mapped IPv6
    // subnet still uses its original 128-bit prefix length.
    let common_bits = match (ip, network) {
        (IpAddr::V4(ip), IpAddr::V4(network)) => (ip.to_bits() ^ network.to_bits()).leading_zeros(),
        (IpAddr::V6(ip), IpAddr::V6(network)) => (ip.to_bits() ^ network.to_bits()).leading_zeros(),
        (IpAddr::V4(ip), IpAddr::V6(network)) if network.to_ipv4_mapped().is_some() => {
            (ip.to_ipv6_mapped().to_bits() ^ network.to_bits()).leading_zeros()
        }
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
    use std::net::AddrParseError;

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
    fn proxy_fallbacks_preserve_header_order_and_canonicalize_the_ip() {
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
            Some(IpAddr::from([192, 168, 1, 50]))
        );
    }

    #[test]
    fn mapped_ipv4_peers_use_ipv4_lan_and_cidr_rules() -> Result<(), AddrParseError> {
        let headers = HeaderMap::new();
        let lan = Some("::ffff:192.168.1.50".parse()?);
        let wan = Some("::ffff:203.0.113.9".parse()?);
        assert_eq!(
            resolve_client_ip(&headers, lan, false),
            Some(IpAddr::from([192, 168, 1, 50]))
        );
        assert!(is_in_local_network(lan, &[]));
        assert!(!is_in_local_network(wan, &[]));
        assert!(!is_in_local_network(None, &[]));

        let settings = HashMap::from([
            ("local_network_addresses".into(), " 198.51.100.7, ".into()),
            ("local_network_subnets".into(), "203.0.113.0/24, ::1".into()),
        ]);
        let networks = configured_local_networks(&settings);
        assert_eq!(networks, ["198.51.100.7", "203.0.113.0/24", "::1"]);
        assert!(is_in_local_network(wan, &networks));
        assert!(is_in_local_network(wan, &["::ffff:203.0.113.0/120".into()]));
        Ok(())
    }

    #[test]
    fn configured_networks_support_exact_and_cidr_addresses() -> Result<(), AddrParseError> {
        let v4 = "192.168.50.10".parse()?;
        let other_subnet = "192.168.51.10".parse()?;
        let v6 = "2001:db8::1".parse()?;
        assert!(ip_matches_network(v4, "192.168.50.10"));
        assert!(ip_matches_network(v4, "192.168.50.0/24"));
        assert!(!ip_matches_network(other_subnet, "192.168.50.0/24"));
        assert!(ip_matches_network(v6, "2001:db8::/64"));
        assert!(ip_matches_network(v4, "0.0.0.0/0"));
        assert!(ip_matches_network(v6, "::/0"));
        assert!(!ip_matches_network(v4, "::/0"));
        assert!(!ip_matches_network(v4, "192.168.50.10/33"));
        assert!(!ip_matches_network(v6, "2001:db8::1/129"));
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
}
