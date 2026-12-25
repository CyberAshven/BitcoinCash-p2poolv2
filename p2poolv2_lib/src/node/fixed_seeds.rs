// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Hardcoded fallback seed addresses used only when no peer is connected
//! after other discovery methods have had time to run, mirroring Bitcoin
//! Core's fixed seeds.
//!
//! The built-in addresses are the public seed node the DNS seeds already
//! name (`p2poolv2.realbitcoin.cash`, `p2poolv2-chipnet.realbitcoin.cash`),
//! so a node whose resolver fails or is blocked still reaches it.

use super::address_filter::Reachable;
use super::connection_tracker::BlockedIps;
use super::dial_filter;
use crate::config::{BitcoinCashNetwork, Chain};
use libp2p::Multiaddr;
use std::collections::HashSet;
use std::time::Duration;
use tracing::warn;

/// Time a node waits before dialing fixed seeds when still isolated.
pub(crate) const FIXED_SEED_FALLBACK_DELAY_SECS: u64 = 60;

/// Maximum number of fixed seed addresses dialed in one fallback pass.
pub(crate) const MAX_FIXED_SEED_DIALS: usize = 8;

/// Built-in public fixed seeds for Bitcoin Cash mainnet.
const BITCOIN_CASH_MAINNET_FIXED_SEEDS: &[&str] = &["/ip4/104.164.55.69/tcp/6884"];

/// Built-in public fixed seeds for Bitcoin Cash chipnet.
const BITCOIN_CASH_CHIPNET_FIXED_SEEDS: &[&str] = &["/ip4/104.164.55.69/tcp/6886"];

/// Fixed seed multiaddrs compiled in for a network or overridden in config.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FixedSeeds {
    addresses: Vec<Multiaddr>,
}

impl FixedSeeds {
    /// Returns the fixed seeds for `(chain, network, bitcoin_cash_network)`,
    /// replacing built-in addresses when `configured` is non-empty. Returns
    /// `None` when the resulting list is empty.
    pub(crate) fn for_chain(
        chain: Chain,
        _network: bitcoin::Network,
        bitcoin_cash_network: Option<BitcoinCashNetwork>,
        configured: &[String],
    ) -> Option<Self> {
        let addresses = if !configured.is_empty() {
            let mut parsed = Vec::with_capacity(configured.len());
            for entry in configured {
                match entry.parse::<Multiaddr>() {
                    Ok(address) => parsed.push(address),
                    Err(error) => {
                        warn!("Ignoring invalid fixed_seed_addresses entry '{entry}': {error}");
                    }
                }
            }
            parsed
        } else {
            let built_in: &[&str] = match (chain, bitcoin_cash_network) {
                (Chain::BitcoinCash, Some(BitcoinCashNetwork::Mainnet)) => {
                    BITCOIN_CASH_MAINNET_FIXED_SEEDS
                }
                (Chain::BitcoinCash, Some(BitcoinCashNetwork::Chipnet)) => {
                    BITCOIN_CASH_CHIPNET_FIXED_SEEDS
                }
                _ => &[],
            };
            built_in
                .iter()
                .filter_map(|entry| entry.parse::<Multiaddr>().ok())
                .collect()
        };
        (!addresses.is_empty()).then_some(Self { addresses })
    }

    /// Delay before falling back to fixed seeds when isolated.
    pub(crate) fn delay() -> Duration {
        Duration::from_secs(FIXED_SEED_FALLBACK_DELAY_SECS)
    }

    /// Unique addresses allowed by `reachable` and not on `blocked_ips`,
    /// preserving order and capped at [`MAX_FIXED_SEED_DIALS`].
    pub(crate) fn dial_addresses(
        &self,
        reachable: Reachable,
        blocked_ips: &BlockedIps,
    ) -> Vec<Multiaddr> {
        let mut seen = HashSet::with_capacity(self.addresses.len().min(MAX_FIXED_SEED_DIALS));
        let mut selected = Vec::with_capacity(self.addresses.len().min(MAX_FIXED_SEED_DIALS));
        for address in &self.addresses {
            if !reachable.allows(address) || !dial_filter::is_not_blocked(address, blocked_ips) {
                continue;
            }
            if seen.insert(address.clone()) {
                selected.push(address.clone());
                if selected.len() >= MAX_FIXED_SEED_DIALS {
                    break;
                }
            }
        }
        selected
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{NetworkConfig, PeerNetwork};

    #[test]
    fn built_in_lists_cover_bch_mainnet_and_chipnet_only() {
        let mainnet = FixedSeeds::for_chain(
            Chain::BitcoinCash,
            bitcoin::Network::Bitcoin,
            Some(BitcoinCashNetwork::Mainnet),
            &[],
        )
        .unwrap();
        assert_eq!(
            mainnet.addresses,
            vec!["/ip4/104.164.55.69/tcp/6884".parse().unwrap()]
        );

        let chipnet = FixedSeeds::for_chain(
            Chain::BitcoinCash,
            bitcoin::Network::Testnet,
            Some(BitcoinCashNetwork::Chipnet),
            &[],
        )
        .unwrap();
        assert_eq!(
            chipnet.addresses,
            vec!["/ip4/104.164.55.69/tcp/6886".parse().unwrap()]
        );

        assert!(
            FixedSeeds::for_chain(
                Chain::BitcoinCash,
                bitcoin::Network::Regtest,
                Some(BitcoinCashNetwork::Regtest),
                &[],
            )
            .is_none()
        );
        assert!(
            FixedSeeds::for_chain(
                Chain::BitcoinCash,
                bitcoin::Network::Testnet,
                Some(BitcoinCashNetwork::Scalenet),
                &[],
            )
            .is_none()
        );
        assert!(
            FixedSeeds::for_chain(Chain::Bitcoin, bitcoin::Network::Testnet4, None, &[]).is_none()
        );
        assert!(
            FixedSeeds::for_chain(Chain::Bitcoin, bitcoin::Network::Bitcoin, None, &[]).is_none()
        );
    }

    #[test]
    fn configured_list_replaces_built_in_and_skips_invalid_entries() {
        let configured = vec![
            "not-a-multiaddr".to_string(),
            "/ip4/203.0.113.10/tcp/6886".to_string(),
        ];
        let seeds = FixedSeeds::for_chain(
            Chain::BitcoinCash,
            bitcoin::Network::Testnet,
            Some(BitcoinCashNetwork::Chipnet),
            &configured,
        )
        .unwrap();
        assert_eq!(
            seeds.addresses,
            vec!["/ip4/203.0.113.10/tcp/6886".parse().unwrap()]
        );
    }

    #[test]
    fn dial_addresses_filters_by_onlynet_blocked_ips_deduplicates_and_caps() {
        let configured: Vec<String> = vec![
            "/ip4/198.51.100.1/tcp/6886".to_string(),
            "/ip4/198.51.100.1/tcp/6886".to_string(),
            "/ip4/198.51.100.2/tcp/6886".to_string(),
            "/ip4/198.51.100.3/tcp/6886".to_string(),
            "/ip4/198.51.100.4/tcp/6886".to_string(),
            "/ip4/198.51.100.5/tcp/6886".to_string(),
            "/ip4/198.51.100.6/tcp/6886".to_string(),
            "/ip4/198.51.100.7/tcp/6886".to_string(),
            "/ip4/198.51.100.8/tcp/6886".to_string(),
            "/ip4/198.51.100.9/tcp/6886".to_string(),
            "/ip4/198.51.100.10/tcp/6886".to_string(),
            "/ip6/2001:4860:4860::8888/tcp/6886".to_string(),
        ];
        let seeds = FixedSeeds::for_chain(
            Chain::BitcoinCash,
            bitcoin::Network::Regtest,
            Some(BitcoinCashNetwork::Regtest),
            &configured,
        )
        .unwrap();
        let blocked = BlockedIps::default();
        blocked.insert("198.51.100.2".parse().unwrap());
        let ipv4_only = Reachable::from_config(&NetworkConfig {
            onlynet: Some(vec![PeerNetwork::Ipv4]),
            ..NetworkConfig::default()
        });
        let dials = seeds.dial_addresses(ipv4_only, &blocked);
        assert_eq!(dials.len(), MAX_FIXED_SEED_DIALS);
        assert_eq!(dials[0], "/ip4/198.51.100.1/tcp/6886".parse().unwrap());
        assert_eq!(dials[1], "/ip4/198.51.100.3/tcp/6886".parse().unwrap());
        assert_eq!(dials[7], "/ip4/198.51.100.9/tcp/6886".parse().unwrap());
        assert!(!dials.contains(&"/ip4/198.51.100.2/tcp/6886".parse().unwrap()));
        assert!(!dials.contains(&"/ip6/2001:4860:4860::8888/tcp/6886".parse().unwrap()));
    }
}
