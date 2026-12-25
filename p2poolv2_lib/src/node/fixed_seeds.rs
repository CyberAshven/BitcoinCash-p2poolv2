// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Seed nodes by address, as Bitcoin Core's fixed seeds: dialed only while
//! the node has no peer, once its saved peers, the DNS seeds and Nostr have
//! had time to bring one.
//!
//! The built-in addresses are those of the public seed node the DNS seeds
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

/// How long the other ways to find a peer get before the seed nodes are
/// dialed by address.
pub(crate) const FIXED_SEED_DELAY: Duration = Duration::from_secs(60);

/// Most seed addresses dialed at a time.
const MAX_FIXED_SEED_DIALS: usize = 8;

/// The seed nodes of Bitcoin Cash mainnet.
const BITCOIN_CASH_MAINNET_FIXED_SEEDS: &[&str] = &["/ip4/104.164.55.69/tcp/6884"];

/// The seed nodes of Bitcoin Cash chipnet.
const BITCOIN_CASH_CHIPNET_FIXED_SEEDS: &[&str] = &["/ip4/104.164.55.69/tcp/6886"];

/// The seed nodes of one network, by address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FixedSeeds {
    addresses: Vec<Multiaddr>,
}

impl FixedSeeds {
    /// The seed nodes of a node on `chain`: those in `configured`
    /// (`network.fixed_seed_addresses`), or when it is empty the built-in
    /// ones of its Bitcoin Cash network. None when there are none.
    pub(crate) fn for_chain(
        chain: Chain,
        bitcoin_cash_network: Option<BitcoinCashNetwork>,
        configured: &[String],
    ) -> Option<Self> {
        let built_in = match (chain, bitcoin_cash_network) {
            (Chain::BitcoinCash, Some(BitcoinCashNetwork::Mainnet)) => {
                BITCOIN_CASH_MAINNET_FIXED_SEEDS
            }
            (Chain::BitcoinCash, Some(BitcoinCashNetwork::Chipnet)) => {
                BITCOIN_CASH_CHIPNET_FIXED_SEEDS
            }
            _ => &[],
        };
        let entries: Vec<&str> = if configured.is_empty() {
            built_in.to_vec()
        } else {
            configured.iter().map(String::as_str).collect()
        };
        let addresses: Vec<Multiaddr> = entries
            .into_iter()
            .filter_map(|entry| {
                entry
                    .parse()
                    .inspect_err(|error| {
                        warn!("Ignoring invalid fixed_seed_addresses entry '{entry}': {error}");
                    })
                    .ok()
            })
            .filter(|address| {
                let is_name = dial_filter::has_dns_component(address);
                if is_name {
                    warn!(
                        "Ignoring fixed_seed_addresses entry '{address}', a host name: list names in dns_seed_hosts or dial_peers"
                    );
                }
                !is_name
            })
            .collect();
        (!addresses.is_empty()).then_some(Self { addresses })
    }

    /// The addresses to dial, in order, without repeats and at most
    /// [`MAX_FIXED_SEED_DIALS`]: those on a network the node dials
    /// (`reachable`) that are not blocked.
    pub(crate) fn dial_addresses(
        &self,
        reachable: Reachable,
        blocked_ips: &BlockedIps,
    ) -> Vec<Multiaddr> {
        let mut seen = HashSet::with_capacity(self.addresses.len());
        self.addresses
            .iter()
            .filter(|address| {
                reachable.allows(address) && dial_filter::is_not_blocked(address, blocked_ips)
            })
            .filter(|address| seen.insert(*address))
            .take(MAX_FIXED_SEED_DIALS)
            .cloned()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{NetworkConfig, PeerNetwork};

    fn built_in(chain: Chain, network: Option<BitcoinCashNetwork>) -> Option<Vec<String>> {
        let seeds = FixedSeeds::for_chain(chain, network, &[])?;
        Some(seeds.addresses.iter().map(ToString::to_string).collect())
    }

    #[test]
    fn mainnet_and_chipnet_have_a_built_in_address_on_their_own_port() {
        assert_eq!(
            built_in(Chain::BitcoinCash, Some(BitcoinCashNetwork::Mainnet)),
            Some(vec!["/ip4/104.164.55.69/tcp/6884".to_string()])
        );
        assert_eq!(
            built_in(Chain::BitcoinCash, Some(BitcoinCashNetwork::Chipnet)),
            Some(vec!["/ip4/104.164.55.69/tcp/6886".to_string()])
        );
    }

    #[test]
    fn no_other_network_has_built_in_addresses() {
        for network in [BitcoinCashNetwork::Regtest, BitcoinCashNetwork::Scalenet] {
            assert_eq!(built_in(Chain::BitcoinCash, Some(network)), None);
        }
        assert_eq!(built_in(Chain::Bitcoin, None), None);
    }

    #[test]
    fn configured_addresses_replace_the_built_in_ones_without_invalid_entries() {
        let configured = vec![
            "not-a-multiaddr".to_string(),
            "/ip4/203.0.113.10/tcp/6886".to_string(),
        ];
        let seeds = FixedSeeds::for_chain(
            Chain::BitcoinCash,
            Some(BitcoinCashNetwork::Chipnet),
            &configured,
        )
        .unwrap();
        assert_eq!(
            seeds.addresses,
            vec!["/ip4/203.0.113.10/tcp/6886".parse().unwrap()]
        );
    }

    /// The transport resolves only the names in `dial_peers`.
    #[test]
    fn a_host_name_is_no_seed_address() {
        let configured = ["/dns4/seed.example.org/tcp/6886".to_string()];
        let chipnet = Some(BitcoinCashNetwork::Chipnet);
        assert_eq!(
            FixedSeeds::for_chain(Chain::BitcoinCash, chipnet, &configured),
            None
        );
    }

    #[test]
    fn dials_each_allowed_address_once_and_no_more_than_the_limit() {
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
