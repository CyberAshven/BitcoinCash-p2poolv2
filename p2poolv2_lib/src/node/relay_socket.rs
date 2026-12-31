// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! WebSocket connections to relays: those nodes announce themselves on
//! (`nostr_seeds`), and those a miner's wallet and this node meet on, for the
//! wallet connections of the dashboard.
//!
//! A relay sees the IP address of whoever connects to it. A wallet's relay
//! also sees the key this node listens under, and the page showed that key to
//! a visitor. So a node that keeps its IP address to itself goes there through
//! Tor ([`wallet_relay_proxy`]).

use super::tor_control::DEFAULT_SOCKS_PROXY;
use crate::config::NetworkConfig;
use crate::stratum::sv2::socks5;
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::Uri;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

/// Largest message a relay may send.
const MAX_RELAY_MESSAGE_BYTES: usize = 256 * 1024;

/// A relay's WebSocket connection.
pub type RelaySocket = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// The Tor SOCKS5 proxy, `HOST:PORT`, through which this node reaches a relay
/// that wallets use, or `None` to connect directly. A node that opens no
/// clearnet connection of its own, or announces no clearnet address, never
/// connects directly: without a `tor_proxy` it tries Tor's default port.
pub fn wallet_relay_proxy(network: &NetworkConfig) -> Option<String> {
    let shows_its_ip = network.dials_clearnet_directly() && !network.announces_no_clearnet();
    (!shows_its_ip).then(|| {
        network
            .tor_proxy
            .clone()
            .unwrap_or_else(|| DEFAULT_SOCKS_PROXY.to_string())
    })
}

/// Connect to `relay`, a `ws://` or `wss://` URL, with a cap on what it may
/// send. With a `proxy`, the connection goes through that SOCKS5 proxy, the
/// relay's name unresolved, and TLS and the WebSocket handshake run over it.
/// The caller bounds the whole dial with a timeout.
pub async fn connect(relay: &str, proxy: Option<&str>) -> Result<RelaySocket, String> {
    let config = WebSocketConfig::default()
        .max_message_size(Some(MAX_RELAY_MESSAGE_BYTES))
        .max_frame_size(Some(MAX_RELAY_MESSAGE_BYTES));
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let (socket, _) = match proxy {
        None => tokio_tungstenite::connect_async_with_config(relay, Some(config), true).await,
        Some(proxy) => {
            let request = relay
                .into_client_request()
                .map_err(|error| error.to_string())?;
            let stream = socks5::connect(proxy, &relay_host_port(request.uri())?).await?;
            let _ = stream.set_nodelay(true);
            tokio_tungstenite::client_async_tls_with_config(request, stream, Some(config), None)
                .await
        }
    }
    .map_err(|error| error.to_string())?;
    Ok(socket)
}

/// The `HOST:PORT` a relay's URL names, for the SOCKS5 proxy: its port, or
/// 443 for `wss` and 80 for `ws`. An IPv6 host keeps its brackets.
fn relay_host_port(uri: &Uri) -> Result<String, String> {
    let host = uri.host().ok_or_else(|| "no host name".to_string())?;
    let port = uri
        .port_u16()
        .or_else(|| match uri.scheme_str() {
            Some("wss") => Some(443),
            Some("ws") => Some(80),
            _ => None,
        })
        .ok_or_else(|| "not a ws:// or wss:// URL".to_string())?;
    Ok(format!("{host}:{port}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::PeerNetwork;

    #[test]
    fn a_node_that_shows_its_ip_reaches_wallet_relays_directly() {
        let mut network = NetworkConfig::default();
        assert_eq!(wallet_relay_proxy(&network), None);
        network.tor_proxy = Some("127.0.0.1:9150".to_string());
        assert_eq!(
            wallet_relay_proxy(&network),
            None,
            "the proxy is there for onion peers alone"
        );
    }

    #[test]
    fn a_node_that_hides_its_ip_reaches_wallet_relays_through_tor() {
        let through_its_proxy = Some("127.0.0.1:9150".to_string());
        let hidden = NetworkConfig {
            onion_only: true,
            tor_proxy: through_its_proxy.clone(),
            ..NetworkConfig::default()
        };
        assert!(hidden.dials_clearnet_directly());
        assert_eq!(wallet_relay_proxy(&hidden), through_its_proxy);

        let proxied = NetworkConfig {
            proxy_clearnet: true,
            tor_proxy: through_its_proxy.clone(),
            ..NetworkConfig::default()
        };
        assert_eq!(wallet_relay_proxy(&proxied), through_its_proxy);
    }

    #[test]
    fn a_hidden_node_without_a_proxy_tries_the_default_port_of_tor() {
        let default_port = Some(DEFAULT_SOCKS_PROXY.to_string());
        let hidden = NetworkConfig {
            onion_only: true,
            ..NetworkConfig::default()
        };
        assert_eq!(wallet_relay_proxy(&hidden), default_port);

        let overlay_only = NetworkConfig {
            onlynet: Some(vec![PeerNetwork::I2p, PeerNetwork::Yggdrasil]),
            ..NetworkConfig::default()
        };
        assert_eq!(wallet_relay_proxy(&overlay_only), default_port);
    }

    #[test]
    fn a_relay_without_a_port_gets_the_one_of_its_scheme() {
        let host_port = |url: &str| relay_host_port(&url.parse::<Uri>().unwrap());
        assert_eq!(
            host_port("wss://relay.example/").as_deref(),
            Ok("relay.example:443")
        );
        assert_eq!(
            host_port("ws://relay.example").as_deref(),
            Ok("relay.example:80")
        );
        assert_eq!(
            host_port("wss://[2001:db8::1]:7447").as_deref(),
            Ok("[2001:db8::1]:7447")
        );
        assert!(host_port("https://relay.example").is_err());
        assert!(host_port("/only/a/path").is_err());
    }
}
