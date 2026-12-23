//! Emby-compatible LAN UDP auto-discovery responder (default UDP port 7359).
//!
//! Emby clients broadcast `who is EmbyServer?` on UDP 7359 and expect a JSON
//! payload containing `Address`, `Id`, `Name`, and `EndpointAddress`.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use emby_core::{
    config::{DEFAULT_DISCOVERY_BIND_ADDR, DEFAULT_SERVER_NAME},
    state::AppState,
};
use serde_json::json;
use tokio::net::UdpSocket;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

use crate::workers::wait_for_shutdown;

const EMBY_DISCOVERY_REQUEST: &str = "who is embyserver?";
const MAX_DISCOVERY_DATAGRAM_BYTES: usize = 512;

/// Spawn the UDP LAN discovery listener on UDP port 7359.
///
/// Whether incoming probes are answered (and with which advertise URL) is read
/// dynamically from `RuntimeConfig`, so admin UI changes take effect immediately
/// without restarting the server. Binding failure (for example `EADDRINUSE` when
/// coexisting with another Emby server on host networking) logs a warning and
/// leaves the HTTP server running.
pub(crate) async fn start_lan_discovery(
    state: AppState,
    shutdown_rx: watch::Receiver<bool>,
) -> Option<JoinHandle<()>> {
    let bind_addr = DEFAULT_DISCOVERY_BIND_ADDR;

    let socket = match UdpSocket::bind(bind_addr).await {
        Ok(socket) => socket,
        Err(error) => {
            warn!(
                bind_addr,
                %error,
                "Cannot bind LAN UDP discovery socket; continuing without UDP auto-discovery"
            );
            return None;
        }
    };

    if let Err(error) = socket.set_broadcast(true) {
        debug!(%error, "Could not enable SO_BROADCAST on LAN discovery socket");
    }

    let local_addr = socket.local_addr().ok();
    info!(
        bind_addr = %local_addr.map(|a| a.to_string()).unwrap_or_else(|| bind_addr.to_string()),
        "LAN UDP auto-discovery started"
    );

    Some(tokio::spawn(run_discovery_loop(socket, state, shutdown_rx)))
}

async fn run_discovery_loop(
    socket: UdpSocket,
    state: AppState,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let mut buf = [0u8; MAX_DISCOVERY_DATAGRAM_BYTES];
    loop {
        let received = tokio::select! {
            _ = wait_for_shutdown(&mut shutdown_rx) => break,
            result = socket.recv_from(&mut buf) => result,
        };
        let (len, peer) = match received {
            Ok(pair) => pair,
            Err(error) => {
                warn!(%error, "LAN UDP discovery recv_from failed");
                continue;
            }
        };
        let Ok(message) = std::str::from_utf8(&buf[..len]) else {
            continue;
        };
        if !is_emby_discovery_probe(message) {
            continue;
        }

        let (enabled, server_name, advertise_url) = {
            let rt = state.runtime_config.read().await;
            (
                rt.discovery_enabled,
                rt.server_name
                    .clone()
                    .filter(|name| !name.trim().is_empty())
                    .unwrap_or_else(|| DEFAULT_SERVER_NAME.to_string()),
                rt.discovery_advertise_url.clone(),
            )
        };
        if !enabled {
            continue;
        }
        let address =
            resolve_advertise_address(advertise_url.as_deref(), peer, state.config.server_port)
                .await;
        let payload = build_discovery_payload(&address, &state.config.server_id, &server_name);
        if let Err(error) = socket.send_to(payload.as_bytes(), peer).await {
            debug!(%peer, %error, "Failed to send LAN UDP discovery reply");
        }
    }
}

fn is_emby_discovery_probe(message: &str) -> bool {
    message.trim().eq_ignore_ascii_case(EMBY_DISCOVERY_REQUEST)
}

fn build_discovery_payload(address: &str, server_id: &str, server_name: &str) -> String {
    json!({
        "Address": address,
        "Id": server_id,
        "Name": server_name,
        "EndpointAddress": serde_json::Value::Null,
    })
    .to_string()
}

async fn resolve_advertise_address(
    explicit_url: Option<&str>,
    peer: SocketAddr,
    port: u16,
) -> String {
    if let Some(url) = explicit_url.map(str::trim).filter(|u| !u.is_empty()) {
        return url.trim_end_matches('/').to_string();
    }
    let ip = local_ip_for_peer(peer)
        .await
        .unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST));
    format_http_address(ip, port)
}

fn format_http_address(ip: IpAddr, port: u16) -> String {
    match ip {
        IpAddr::V4(v4) => format!("http://{v4}:{port}"),
        IpAddr::V6(v6) => format!("http://[{v6}]:{port}"),
    }
}

/// Ask the OS routing table which local interface IP reaches `peer` without
/// sending any network packets.
async fn local_ip_for_peer(peer: SocketAddr) -> Option<IpAddr> {
    let unspecified = match peer {
        SocketAddr::V4(_) => SocketAddr::from(([0, 0, 0, 0], 0)),
        SocketAddr::V6(_) => SocketAddr::from(([0u16; 8], 0)),
    };
    let probe = UdpSocket::bind(unspecified).await.ok()?;
    probe.connect(peer).await.ok()?;
    let local_ip = probe.local_addr().ok()?.ip();
    (!local_ip.is_unspecified()).then_some(local_ip)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn recognizes_emby_discovery_probe_case_insensitively() {
        assert!(is_emby_discovery_probe("who is EmbyServer?"));
        assert!(is_emby_discovery_probe("  WHO IS EMBYSERVER?\r\n"));
        assert!(!is_emby_discovery_probe("hello world"));
    }

    #[tokio::test]
    async fn format_advertise_address_handles_explicit_url_ipv4_and_ipv6() {
        let peer: SocketAddr = "192.168.1.50:54321".parse().unwrap();
        assert_eq!(
            resolve_advertise_address(Some("https://media.example.com/"), peer, 8096).await,
            "https://media.example.com"
        );
        assert_eq!(
            format_http_address(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10)), 8096),
            "http://192.168.1.10:8096"
        );
        assert_eq!(
            format_http_address(IpAddr::V6("::1".parse().unwrap()), 8096),
            "http://[::1]:8096"
        );
    }

    #[tokio::test]
    async fn udp_discovery_responds_to_emby_probe_and_exits_on_shutdown() {
        let server_socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let server_addr = server_socket.local_addr().unwrap();

        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let loop_handle = tokio::spawn(async move {
            let mut buf = [0u8; MAX_DISCOVERY_DATAGRAM_BYTES];
            loop {
                let received = tokio::select! {
                    _ = wait_for_shutdown(&mut shutdown_rx) => break,
                    result = server_socket.recv_from(&mut buf) => result,
                };
                let Ok((len, peer)) = received else { continue };
                let Ok(message) = std::str::from_utf8(&buf[..len]) else {
                    continue;
                };
                if !is_emby_discovery_probe(message) {
                    continue;
                }
                let address = resolve_advertise_address(None, peer, 18096).await;
                let payload = build_discovery_payload(&address, "server123", "Linlang NAS");
                server_socket
                    .send_to(payload.as_bytes(), peer)
                    .await
                    .unwrap();
            }
        });

        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        client
            .send_to(b"unrelated packet", server_addr)
            .await
            .unwrap();
        client
            .send_to(b"who is EmbyServer?", server_addr)
            .await
            .unwrap();

        let mut reply_buf = [0u8; 512];
        let (len, _) =
            tokio::time::timeout(Duration::from_secs(2), client.recv_from(&mut reply_buf))
                .await
                .expect("discovery should reply promptly")
                .unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&reply_buf[..len]).unwrap();
        assert_eq!(parsed["Id"], json!("server123"));
        assert_eq!(parsed["Name"], json!("Linlang NAS"));
        assert_eq!(parsed["Address"], json!("http://127.0.0.1:18096"));
        assert!(parsed["EndpointAddress"].is_null());

        shutdown_tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(2), loop_handle)
            .await
            .expect("discovery loop should stop cleanly on shutdown")
            .unwrap();
    }
}
