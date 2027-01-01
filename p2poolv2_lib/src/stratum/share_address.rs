// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Which share chain address owns a miner's shares, from the node's
//! configuration and the miner's `p2p=` option. Stratum V2 channels resolve
//! it from the options of their `user_identity`.

use crate::address::{Address as P2PoolAddress, AddressError};
use crate::config::PoolMode;
use crate::stratum::parse_password::extract_string_value;
use p2poolv2_wallet::bch_share::{self, BchShareNetwork};
use p2poolv2_wallet::share_owner::ShareOwner;

/// Resolve which share chain address owns this miner's shares.
///
/// The node's configured address wins: when set, it owns every share on the
/// pool and a miner naming a different owner from the node is a conflict.
/// Two rules drive the table -- never derive an address, and never silently
/// substitute one for another, because a miner who set a miner address must
/// be told rather than have shares assigned elsewhere.
///
/// Hydrapool builds no share commitment, so no address is needed there.
/// Stratum V2 channels apply the same rules to the `p2p=` option of their
/// `user_identity`.
pub(crate) fn resolve_share_address(
    configured: Option<P2PoolAddress>,
    supplied: Option<&Result<P2PoolAddress, AddressError>>,
    network: bitcoin::Network,
    mode: PoolMode,
) -> Result<Option<P2PoolAddress>, String> {
    if mode == PoolMode::Hydrapool {
        return Ok(None);
    }

    match (configured, supplied) {
        (Some(configured), Some(Ok(supplied))) if *supplied != configured => Err(format!(
            "Share address {supplied} conflicts with the pool's configured {configured}. Remove p2p= from the password, or set it to the node address."
        )),
        (Some(configured), Some(Err(error))) => Err(format!(
            "Could not read the p2p= share address ({error}). Remove it to use the node's address {configured}, or correct it. Note p2p=<address> is 71 characters and some miner firmware truncates the password field."
        )),
        // Double check the configured miner address has correct network
        (Some(configured), _) => configured.require_network(network).map(Some).map_err(|error| {
            format!("Configured share address is not usable on this pool: {error}")
        }),
        (None, Some(Ok(supplied))) => supplied
            .require_network(network)
            .map(Some)
            .map_err(|error| format!("Share address is not usable on this pool: {error}")),
        (None, Some(Err(error))) => Err(format!(
            "Could not read the p2p= share address ({error}). Note p2p=<address> is 71 characters and some miner firmware truncates the password field."
        )),
        (None, None) => Err(
            "This pool needs a share chain address. Set the stratum password to p2p=<address>. See docs/architecture/address-format.md for how to get one from your wallet."
                .to_string(),
        ),
    }
}

/// The share address in a `p2p=` value, without a worker suffix.
///
/// Stratum V2 proxies append `.<worker>` to the whole `user_identity`: the
/// reference translator sends `<identity>.<downstream worker>`, or
/// `<account>.translator-proxy` when it aggregates channels. Both land after
/// the options. A share address is CashAddr, which never contains a dot, so
/// the address ends at the first one.
fn share_address_text(value: &str) -> &str {
    value.split('.').next().unwrap_or(value)
}

/// Resolve a Bitcoin Cash share owner from configuration and `p2p=`.
///
/// Same conflict rules as [`resolve_share_address`]: a configured hash owns
/// every share, and a miner who names a different hash is told so.
/// `password` is the SV1 login options (those after the username, then the
/// password) or the options of an SV2 `user_identity`.
pub(crate) fn resolve_cash_share(
    configured: Option<[u8; 20]>,
    password: Option<&str>,
    network: BchShareNetwork,
    mode: PoolMode,
) -> Result<Option<ShareOwner>, String> {
    if mode == PoolMode::Hydrapool {
        return Ok(None);
    }
    let supplied = password
        .and_then(|password| extract_string_value(password, "p2p="))
        .map(share_address_text);
    let supplied_hash = supplied.map(|address| {
        bch_share::parse(address, network)
            .map(|decoded| decoded.hash)
            .map_err(|error| error.to_string())
    });
    match (configured, supplied_hash) {
        (Some(configured_hash), Some(Ok(supplied_hash))) if supplied_hash != configured_hash => {
            Err(
                "Share address conflicts with the pool's configured address. Remove p2p= from the user identity, or set it to the node address."
                    .to_string(),
            )
        }
        (Some(_), Some(Err(error))) => Err(format!(
            "Could not read the p2p= share address ({error}). Remove it to use the node's address, or correct it."
        )),
        (Some(configured_hash), _) => Ok(Some(ShareOwner::CashP2pkh(configured_hash))),
        (None, Some(Ok(supplied_hash))) => Ok(Some(ShareOwner::CashP2pkh(supplied_hash))),
        (None, Some(Err(error))) => Err(format!(
            "Could not read the p2p= share address ({error})."
        )),
        (None, None) => Err(
            "This pool needs a Bitcoin Cash share address. Add ,p2p=<address> to the user identity."
                .to_string(),
        ),
    }
}

/// Direct coverage of the share address resolution table.
///
/// These drive the pure function rather than `handle_authorize`, so every arm
/// is reachable without a StratumContext, a store and a mock rpc server.
#[cfg(test)]
mod resolve_share_address_tests {
    use super::*;
    use crate::test_utils::make_test_share_address;
    use bitcoin::Network;

    fn configured() -> P2PoolAddress {
        make_test_share_address(1, Network::Signet)
    }

    fn different() -> P2PoolAddress {
        make_test_share_address(2, Network::Signet)
    }

    fn unparseable() -> Result<P2PoolAddress, AddressError> {
        Err("not-a-share-address".parse::<P2PoolAddress>().unwrap_err())
    }

    #[test]
    fn hydrapool_needs_no_address_at_all() {
        let resolved =
            resolve_share_address(None, None, Network::Signet, PoolMode::Hydrapool).unwrap();
        assert!(resolved.is_none());
    }

    /// Hydrapool builds no share commitment, so a supplied address is not an
    /// error there, it is simply unused.
    #[test]
    fn hydrapool_ignores_a_supplied_address() {
        let supplied = Ok(configured());
        let resolved =
            resolve_share_address(None, Some(&supplied), Network::Signet, PoolMode::Hydrapool)
                .unwrap();
        assert!(resolved.is_none());
    }

    #[test]
    fn hydrapool_ignores_a_conflict_that_would_fail_in_p2poolv2() {
        let supplied = Ok(different());
        let resolved = resolve_share_address(
            Some(configured()),
            Some(&supplied),
            Network::Signet,
            PoolMode::Hydrapool,
        )
        .unwrap();
        assert!(resolved.is_none());
    }

    #[test]
    fn configured_address_is_used_when_the_password_has_none() {
        let resolved = resolve_share_address(
            Some(configured()),
            None,
            Network::Signet,
            PoolMode::P2poolv2,
        )
        .unwrap();
        assert_eq!(resolved, Some(configured()));
    }

    #[test]
    fn supplied_address_matching_the_configured_one_is_accepted() {
        let supplied = Ok(configured());
        let resolved = resolve_share_address(
            Some(configured()),
            Some(&supplied),
            Network::Signet,
            PoolMode::P2poolv2,
        )
        .unwrap();
        assert_eq!(resolved, Some(configured()));
    }

    /// The error has to name both addresses: the fix could belong to either the
    /// miner or the operator, and neither can act on "mismatch" alone.
    #[test]
    fn supplied_address_conflicting_with_the_configured_one_is_rejected() {
        let supplied = Ok(different());
        let reason = resolve_share_address(
            Some(configured()),
            Some(&supplied),
            Network::Signet,
            PoolMode::P2poolv2,
        )
        .unwrap_err();

        assert!(reason.contains(&configured().to_string()), "{reason}");
        assert!(reason.contains(&different().to_string()), "{reason}");
    }

    /// Unparseable while the pool has one configured is a conflict, not a
    /// fallback: the miner named an owner we cannot check against the pool's,
    /// and silently using the pool address would assign their shares elsewhere.
    #[test]
    fn unparseable_supplied_address_is_rejected_even_with_a_configured_one() {
        let supplied = unparseable();
        let reason = resolve_share_address(
            Some(configured()),
            Some(&supplied),
            Network::Signet,
            PoolMode::P2poolv2,
        )
        .unwrap_err();

        assert!(reason.contains("p2p="), "{reason}");
        assert!(reason.contains(&configured().to_string()), "{reason}");
    }

    #[test]
    fn supplied_address_is_used_when_the_node_configured_none() {
        let supplied = Ok(configured());
        let resolved =
            resolve_share_address(None, Some(&supplied), Network::Signet, PoolMode::P2poolv2)
                .unwrap();
        assert_eq!(resolved, Some(configured()));
    }

    /// Both a supplied and a configured address are network checked here.
    #[test]
    fn supplied_address_for_another_network_is_rejected() {
        let supplied = Ok(make_test_share_address(1, Network::Testnet4));
        let reason =
            resolve_share_address(None, Some(&supplied), Network::Signet, PoolMode::P2poolv2)
                .unwrap_err();

        assert!(reason.contains("not usable on this pool"), "{reason}");
    }

    /// A configured address is held to the same rule. Config parse checks it
    /// too, but `StratumServerBuilder::miner_address` takes any address, so a
    /// path that skips config parsing would otherwise commit every share on
    /// the pool to an address written for another chain without complaint.
    #[test]
    fn configured_address_for_another_network_is_rejected() {
        let configured = make_test_share_address(1, Network::Testnet4);
        let reason =
            resolve_share_address(Some(configured), None, Network::Signet, PoolMode::P2poolv2)
                .unwrap_err();

        assert!(reason.contains("Configured share address"), "{reason}");
    }

    /// The same rule applies when the miner names the very same address: the
    /// pair agreeing does not make either of them usable here.
    #[test]
    fn configured_address_for_another_network_is_rejected_even_when_supplied_matches() {
        let configured = make_test_share_address(1, Network::Testnet4);
        let supplied = Ok(make_test_share_address(1, Network::Testnet4));
        let reason = resolve_share_address(
            Some(configured),
            Some(&supplied),
            Network::Signet,
            PoolMode::P2poolv2,
        )
        .unwrap_err();

        assert!(reason.contains("Configured share address"), "{reason}");
    }

    #[test]
    fn configured_address_on_its_own_network_is_accepted() {
        let configured = make_test_share_address(1, Network::Signet);
        let resolved =
            resolve_share_address(Some(configured), None, Network::Signet, PoolMode::P2poolv2)
                .unwrap();

        assert_eq!(resolved, Some(configured));
    }

    #[test]
    fn unparseable_supplied_address_without_a_configured_one_is_rejected() {
        let supplied = unparseable();
        let reason =
            resolve_share_address(None, Some(&supplied), Network::Signet, PoolMode::P2poolv2)
                .unwrap_err();

        assert!(reason.contains("p2p="), "{reason}");
    }

    /// The message has to tell a miner what to do, not merely that something is
    /// missing, since this is the first thing a new miner hits.
    #[test]
    fn no_address_from_either_source_is_rejected() {
        let reason =
            resolve_share_address(None, None, Network::Signet, PoolMode::P2poolv2).unwrap_err();

        assert!(reason.contains("p2p="), "{reason}");
        assert!(reason.contains("address-format.md"), "{reason}");
    }
}

#[cfg(test)]
mod resolve_cash_share_tests {
    use super::resolve_cash_share;
    use crate::config::PoolMode;
    use p2poolv2_wallet::bch_share::{BchShareAddress, BchShareNetwork};
    use p2poolv2_wallet::share_owner::ShareOwner;

    #[test]
    fn password_hash_owns_the_share() {
        let text = BchShareAddress::new(BchShareNetwork::Chipnet, [0x22; 20]).encode();
        let owner = resolve_cash_share(
            None,
            Some(&format!("p2p={text}")),
            BchShareNetwork::Chipnet,
            PoolMode::P2poolv2,
        )
        .unwrap();
        assert_eq!(owner, Some(ShareOwner::CashP2pkh([0x22; 20])));
    }

    /// The Stratum V2 reference translator appends `.<worker>` to the whole
    /// identity, so the suffix lands on the share address.
    #[test]
    fn a_proxy_worker_suffix_after_the_share_address_is_ignored() {
        let text = BchShareAddress::new(BchShareNetwork::Chipnet, [0x22; 20]).encode();
        for options in [
            format!("p2p={text}.miner1"),
            format!("p2p={text}.translator-proxy"),
        ] {
            let owner = resolve_cash_share(
                None,
                Some(&options),
                BchShareNetwork::Chipnet,
                PoolMode::P2poolv2,
            )
            .unwrap();
            assert_eq!(owner, Some(ShareOwner::CashP2pkh([0x22; 20])), "{options}");
        }
    }

    #[test]
    fn payout_cashaddr_is_rejected() {
        let reason = resolve_cash_share(
            None,
            Some("p2p=bitcoincash:qpm2qsznhks23z7629mms6s4cwef74vcwvy22gdx6a"),
            BchShareNetwork::Mainnet,
            PoolMode::P2poolv2,
        )
        .unwrap_err();
        assert!(reason.contains("p2p="), "{reason}");
    }

    #[test]
    fn configured_hash_rejects_a_different_password() {
        let text = BchShareAddress::new(BchShareNetwork::Regtest, [0x33; 20]).encode();
        let reason = resolve_cash_share(
            Some([0x22; 20]),
            Some(&format!("p2p={text}")),
            BchShareNetwork::Regtest,
            PoolMode::P2poolv2,
        )
        .unwrap_err();
        assert!(reason.contains("conflicts"), "{reason}");
    }
}
